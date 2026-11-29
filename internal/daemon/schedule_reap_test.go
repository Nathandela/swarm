package daemon

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/shim"
	"github.com/Nathandela/swarm/internal/status"
)

func TestScheduledExitWaitsForRegistryTerminality(t *testing.T) {
	d := openDaemon(t, daemonConfig(t))
	m := persist.Meta{ID: "abcdefghijklmnop", ScheduleAttempt: "attempt", ShimPID: 1 << 30,
		CreatedAt: time.Now().Add(-time.Minute), Status: status.Status{Process: status.ProcessRunning}}
	if err := d.saveMeta(m); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(d.sessionDir(m.ID), shim.ExitFile)
	writeExit := func(finished time.Time) {
		t.Helper()
		raw, err := json.Marshal(shim.ExitInfo{FinishedAt: finished})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, raw, 0600); err != nil {
			t.Fatal(err)
		}
	}
	writeExit(time.Now())
	if d.ScheduledExit(m.ID, m.ScheduleAttempt) {
		t.Fatal("exit was published while launch still sees the workspace as occupied")
	}
	m.Status.Process = status.ProcessExited
	if err := d.saveMeta(m); err != nil {
		t.Fatal(err)
	}
	if !d.ScheduledExit(m.ID, m.ScheduleAttempt) {
		t.Fatal("registry terminality did not publish the verified exit")
	}
	writeExit(m.CreatedAt.Add(-time.Second))
	if d.ScheduledExit(m.ID, m.ScheduleAttempt) {
		t.Fatal("stale exit report released a newer session")
	}
}

func TestReapScheduledWorkerFencesActivityAndKeepsHistory(t *testing.T) {
	d := openDaemon(t, daemonConfig(t))
	spec := announceSpec(t, filepath.Join(t.TempDir(), "agent.pid"))
	spec.OperationID, spec.OwnerLaunchHash = "scheduled-launch", "exact-scheduled-attempt"
	spec.Scheduled = &ScheduledLaunch{AttemptID: "exact-scheduled-attempt"}
	m, err := d.Launch(spec)
	if err != nil {
		t.Fatal(err)
	}
	marker := filepath.Join(spec.Cwd, "saved-result.md")
	if err := os.WriteFile(marker, []byte("retained review"), 0600); err != nil {
		t.Fatal(err)
	}
	refuse := func(attempt string) {
		t.Helper()
		if claimed, err := d.ReapScheduledWorker(m, attempt); claimed || !errors.Is(err, ErrScheduledWorkerNotIdle) {
			t.Fatalf("ineligible stop: %v", err)
		}
		if d.ScheduledExit(m.ID, m.ScheduleAttempt) || !d.shimIdentityMatches(m) {
			t.Fatal("ineligible stop changed the running worker")
		}
	}
	idle := status.Status{Process: status.ProcessRunning, Turn: status.TurnIdle, Interaction: status.InteractionNone}
	if err := d.SetStatus(m.ID, idle); err != nil {
		t.Fatal(err)
	}
	refuse(m.ScheduleAttempt) // Missing completion projection.
	if err := d.ProjectScheduledCompletion(m.ID, m.ScheduleAttempt); err != nil {
		t.Fatal(err)
	}
	refuse("different-attempt")
	replaced := m
	replaced.ShimStartTime++
	if claimed, err := d.ReapScheduledWorker(replaced, m.ScheduleAttempt); claimed || !errors.Is(err, ErrScheduledWorkerNotIdle) {
		t.Fatalf("changed shim identity acquired a stop claim: %v, %v", claimed, err)
	}
	active := idle
	active.Turn = status.TurnActive
	if err := d.SetStatus(m.ID, active); err != nil {
		t.Fatal(err)
	}
	refuse(m.ScheduleAttempt)
	if err := d.SetStatus(m.ID, idle); err != nil {
		t.Fatal(err)
	}
	const op = "synthetic-scheduled-input"
	if _, _, err := d.ClaimComposerOperation(op, "semantic_send", m.ID, "", "fixture-hash"); err != nil {
		t.Fatal(err)
	}
	if err := d.BeginComposerOperation(op); err != nil {
		t.Fatal(err)
	}
	refuse(m.ScheduleAttempt)
	if err := d.CommitComposerOperation(op, []byte(`{"ok":true}`), true); err != nil {
		t.Fatal(err)
	}
	if claimed, err := d.ReapScheduledWorker(m, m.ScheduleAttempt); !claimed || err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(pollTimeout)
	for !d.ScheduledExit(m.ID, m.ScheduleAttempt) && time.Now().Before(deadline) {
		time.Sleep(pollStep)
	}
	if !d.ScheduledExit(m.ID, m.ScheduleAttempt) || d.ScheduledExit(m.ID, "different-attempt") {
		t.Fatal("exact exit was not proved")
	}
	if claimed, err := d.ReapScheduledWorker(m, m.ScheduleAttempt); claimed || !errors.Is(err, ErrScheduledWorkerNotIdle) {
		t.Fatalf("replayed stop was not a no-op: %v", err)
	}
	retained, ok := d.Get(m.ID)
	if raw, err := os.ReadFile(marker); err != nil || string(raw) != "retained review" || !ok || !retained.ScheduleProjected || !retained.ScheduleReapRequested || retained.ScheduleAttempt != m.ScheduleAttempt {
		t.Fatalf("stop changed saved work or its session binding: %v", err)
	}
}
