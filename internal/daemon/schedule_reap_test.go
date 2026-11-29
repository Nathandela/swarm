package daemon

import (
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/Nathandela/swarm/internal/status"
)

func TestReapScheduledWorkerFencesActivityAndKeepsHistory(t *testing.T) {
	d := openDaemon(t, daemonConfig(t))
	spec := announceSpec(t, filepath.Join(t.TempDir(), "agent.pid"))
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
		if err := d.ReapScheduledWorker(m.ID, attempt); !errors.Is(err, ErrScheduledWorkerNotIdle) {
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
	if err := d.ReapScheduledWorker(m.ID, m.ScheduleAttempt); err != nil {
		t.Fatal(err)
	}
	deadline := time.Now().Add(pollTimeout)
	for !d.ScheduledExit(m.ID, m.ScheduleAttempt) && time.Now().Before(deadline) {
		time.Sleep(pollStep)
	}
	if !d.ScheduledExit(m.ID, m.ScheduleAttempt) || d.ScheduledExit(m.ID, "different-attempt") {
		t.Fatal("exact exit was not proved")
	}
	if err := d.ReapScheduledWorker(m.ID, m.ScheduleAttempt); !errors.Is(err, ErrScheduledWorkerNotIdle) {
		t.Fatalf("replayed stop was not a no-op: %v", err)
	}
	retained, ok := d.Get(m.ID)
	if raw, err := os.ReadFile(marker); err != nil || string(raw) != "retained review" || !ok || !retained.ScheduleProjected || retained.ScheduleAttempt != m.ScheduleAttempt {
		t.Fatalf("stop changed saved work or its session binding: %v", err)
	}
}
