package skeleton

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/Nathandela/swarm/internal/daemon"
	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/protocol"
	"github.com/Nathandela/swarm/internal/schedule"
	"github.com/Nathandela/swarm/internal/scheduledexec"
	"github.com/Nathandela/swarm/internal/status"
)

func TestScheduleReapRedrivesOnlyItsOwnUnconfirmedStop(t *testing.T) {
	d := &Daemon{}
	const local = "worker"
	lost := d.withSessionStopFence(local, false, scheduleReapReason, func() error {
		return errors.Join(errAuthRecycleObligationRetained, errScheduleStopUnconfirmed)
	})
	if !errors.Is(lost, errScheduleStopUnconfirmed) || d.composerRecycleRefusal(local) != scheduleReapReason {
		t.Fatalf("unconfirmed signal lost its input embargo: %v", lost)
	}
	if d.scheduledReapRedrive(local, false) || !d.scheduledReapRedrive(local, true) {
		t.Fatal("retry did not require the durable scheduled stop intent")
	}
	recovered := &Daemon{}
	recovered.restoreSessionStop(local, scheduleReapReason)
	if !recovered.scheduledReapRedrive(local, true) {
		t.Fatal("daemon recovery failed to restore the scheduled claim")
	}
	if err := recovered.withSessionStopFence(local, true, scheduleReapReason, func() error { return nil }); err != nil {
		t.Fatal(err)
	}
	if recovered.scheduledReapRedrive(local, true) {
		t.Fatal("verified stop allowed another signal")
	}
	other := &Daemon{}
	other.restoreSessionStop(local, managerRetireReason)
	if other.scheduledReapRedrive(local, true) {
		t.Fatal("scheduled stop acquired another lifecycle's claim")
	}
}

func TestScheduleReapRetiresTheLaneOnEitherSideOfStopConfirmation(t *testing.T) {
	for _, during := range []bool{true, false} {
		d := &Daemon{}
		const local = "worker"
		lane := d.composerLaneFor(local)
		if err := d.withSessionStopFence(local, false, scheduleReapReason, func() error {
			if during {
				d.retireComposerLane(local)
			}
			return nil
		}); err != nil {
			t.Fatal(err)
		}
		if !during {
			d.retireComposerLane(local)
		}
		if _, retained := d.composerLanes.Load(local); retained || !lane.recyclingNow() {
			t.Fatal("retirement retained a lane or dropped its in-flight embargo")
		}
		if err := d.withOwnerSessionEnd(local, func() error { return nil }); err != nil {
			t.Fatalf("ended worker still embargoes owner lifecycle: %v", err)
		}
	}
}

func TestScheduleReapPreservesExitEvidenceUntilRelease(t *testing.T) {
	api := &coreAPI{endpointID: "fixture", scheduleStateDir: t.TempDir()}
	store, err := schedule.Open(api.scheduleStateDir)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	job, err := store.CreateJob(schedule.JobSpec{
		Name: "Review", Prompt: "Review the fixture", Directory: t.TempDir(), Workspace: schedule.WorkspaceDirectory,
		Authority: schedule.AuthorityAgentDefault, Agents: []string{schedule.RouteCodex},
		Calendar: schedule.Calendar{Kind: schedule.CalendarDaily, Time: "00:00", TimeZone: "UTC"},
	}, now)
	if err != nil {
		t.Fatal(err)
	}
	run, err := store.ClaimManualWithID(job.ID, schedule.NewID(now), now)
	if err != nil {
		t.Fatal(err)
	}
	m := persist.Meta{ID: "worker", ScheduleAttempt: schedule.NewID(now)}
	if _, err := store.UpdateOccurrence(run.ID, func(occurrence *schedule.Occurrence) error {
		occurrence.State = schedule.OccurrenceWorking
		occurrence.Attempts = []schedule.Attempt{{ID: m.ScheduleAttempt}}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if err := api.requireScheduledRelease(m); err == nil {
		t.Fatal("deletion could race launch binding and the first completion receipt")
	}
	if _, err := store.UpdateOccurrence(run.ID, func(occurrence *schedule.Occurrence) error {
		occurrence.State = schedule.OccurrenceReady
		occurrence.Attempts[0].SessionID = protocol.NamespacedID(api.endpointID, m.ID)
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	for _, claimed := range []bool{false, true} {
		m.ScheduleReapRequested = claimed
		if err := api.requireScheduledRelease(m); err == nil {
			t.Fatalf("deletion could erase the exit proof before release (reap requested: %v)", claimed)
		}
	}
	if _, err := store.UpdateOccurrence(run.ID, func(occurrence *schedule.Occurrence) error {
		occurrence.ReleasedAt = now
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if err := api.requireScheduledRelease(m); err != nil {
		t.Fatalf("durably released worker embargoes deletion: %v", err)
	}
}

type scheduledShimFixture struct {
	scheduledexec.Backend
	api      *coreAPI
	script   string
	thread   string
	attempts []scheduledexec.Launch
}

func (f *scheduledShimFixture) Launch(request scheduledexec.Launch) (string, error) {
	f.attempts = append(f.attempts, request)
	// The script stands in for the provider process while a real Swarm shim
	// provides custody and joined-stop evidence for both worker attempts.
	m, err := f.api.core.Launch(daemon.LaunchSpec{
		AgentType: schedule.RouteClaude, Argv: []string{fakeAgentBin, f.script}, Cwd: request.Workspace,
		ConversationID: f.thread, Cols: 80, Rows: 24,
		OperationID: request.OperationID, OwnerLaunchHash: request.AttemptID,
		Scheduled: &daemon.ScheduledLaunch{AttemptID: request.AttemptID},
	})
	if err != nil {
		return "", err
	}
	return protocol.NamespacedID(f.api.endpointID, m.ID), nil
}

func (f *scheduledShimFixture) ClosingMessage(sessionID, attemptID, summary string) bool {
	return (scheduleBackend{api: f.api}).ClosingMessage(sessionID, attemptID, summary)
}

func (f *scheduledShimFixture) ReapCompleted(sessionID, attemptID string) error {
	return (scheduleBackend{api: f.api}).ReapCompleted(sessionID, attemptID)
}

func TestScheduleNativeQuotaFallbackAfterVerifiedShimStop(t *testing.T) {
	buildBinaries(t)
	state, err := os.MkdirTemp("/tmp", "ss-quota-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(state) })
	cfg := daemon.Config{StateDir: state, SocketPath: filepath.Join(state, "d.sock"), LockPath: filepath.Join(state, "d.lock"),
		LogPath: filepath.Join(state, "d.log"), ShimBinary: swarmBin, MaxSessions: 3}
	core, err := daemon.Open(cfg)
	if err != nil {
		t.Fatal(err)
	}
	api := &coreAPI{core: core, endpointID: "fixture"}
	t.Cleanup(func() {
		for _, m := range api.core.List() {
			_ = api.core.Kill(m.ID)
		}
		_ = api.core.Close()
	})
	store, err := schedule.Open(state)
	if err != nil {
		t.Fatal(err)
	}
	workspace := t.TempDir()
	now := time.Now()
	job, err := store.CreateJob(schedule.JobSpec{
		Name: "Review", Prompt: "Review the fixture", Directory: workspace, Workspace: schedule.WorkspaceDirectory,
		Authority: schedule.AuthorityAgentDefault, Agents: []string{schedule.RouteCodex, schedule.RouteClaude},
		Calendar: schedule.Calendar{Kind: schedule.CalendarDaily, Time: "00:00", TimeZone: "UTC"},
	}, now)
	if err != nil {
		t.Fatal(err)
	}
	script := filepath.Join(state, "worker.txt")
	if err := os.WriteFile(script, []byte("idle 120s\n"), 0600); err != nil {
		t.Fatal(err)
	}
	f := &scheduledShimFixture{Backend: scheduleBackend{api: api}, api: api, script: script,
		thread: "01910000-0000-7000-8000-000000000001"}
	engine := scheduledexec.New(store, state, f)
	id, err := engine.Run(job.ID, schedule.NewID(now), now)
	if err != nil {
		t.Fatal(err)
	}
	run, err := store.Occurrence(id)
	if err != nil || len(run.Attempts) != 1 || run.Attempts[0].SessionID == "" {
		t.Fatalf("first run did not launch: %+v (%v)", run, err)
	}
	attempt := run.Attempts[0]
	_, local, _ := protocol.ParseID(attempt.SessionID)
	m, _ := core.Get(local)
	// Replay the synthetic Codex event through the normal observer against
	// the first shim's authentic persisted process and attempt identities.
	if err := core.Close(); err != nil {
		t.Fatal(err)
	}
	m.AgentType = schedule.RouteCodex
	metadata, err := persist.NewStore(state)
	if err != nil {
		t.Fatal(err)
	}
	if err := metadata.Save(m); err != nil {
		t.Fatal(err)
	}
	reopened, err := daemon.Open(cfg)
	if err != nil {
		t.Fatal(err)
	}
	api.core = reopened
	d := &Daemon{core: reopened}
	frame := func(thread string) []byte {
		return []byte(fmt.Sprintf(`{"method":"turn/completed","params":{"threadId":%q,"turn":{"status":"failed","error":{"codexErrorInfo":"usageLimitExceeded"}}}}`, thread))
	}
	d.observeScheduledCodexFailure(local, "turn/completed", frame("foreign-thread"))
	if got, _ := reopened.Get(local); got.ScheduleExhausted {
		t.Fatal("foreign native thread changed scheduling state")
	}
	d.observeScheduledCodexFailure(local, "turn/completed", frame(f.thread))
	if got, _ := reopened.Get(local); !got.ScheduleExhausted {
		t.Fatal("terminal usage limit did not persist")
	}
	deadline := time.Now().Add(10 * time.Second)
	for len(f.attempts) < 2 && time.Now().Before(deadline) {
		if err := engine.Tick(time.Now()); err != nil {
			t.Fatal(err)
		}
		time.Sleep(20 * time.Millisecond)
	}
	if len(f.attempts) != 2 || f.attempts[1].Agent != schedule.RouteClaude ||
		f.attempts[1].Workspace != f.attempts[0].Workspace || !reopened.ScheduledExit(local, attempt.ID) {
		t.Fatalf("successor did not start after verified stop in the saved workspace: attempts=%d", len(f.attempts))
	}
	run, err = store.Occurrence(id)
	if err != nil || len(run.Attempts) != 2 {
		t.Fatalf("missing fallback attempt: %v", err)
	}
	finished := run.Attempts[1]
	_, finishedLocal, _ := protocol.ParseID(finished.SessionID)
	if err := reopened.SetStatus(finishedLocal, status.Status{Turn: status.TurnIdle, Interaction: status.InteractionNone}); err != nil {
		t.Fatal(err)
	}
	api.history = func(string, string, int) ([]protocol.JournalRecord, bool, protocol.ErrorCode, error) {
		return []protocol.JournalRecord{{Type: "interaction", Item: json.RawMessage(`{"kind":"agent_message","item_id":"final","status":"completed","text":"Fixture reviewed"}`)}}, false, "", nil
	}
	if err := engine.Complete(id, finished.ID, finished.SessionID, f.attempts[1].Token, schedule.Completion{Summary: "Fixture reviewed"}, time.Now()); err != nil {
		t.Fatal(err)
	}
	if err := reopened.Close(); err != nil {
		t.Fatal(err)
	}
	api.core, err = daemon.Open(cfg)
	if err != nil {
		t.Fatal(err)
	}
	api.history = nil // Live interaction evidence was lost with the daemon.
	recovered := &Daemon{api: api, core: api.core}
	api.scheduleReap = recovered.reapScheduledWorker
	engine = scheduledexec.New(store, state, f)
	next := now.UTC().Truncate(24 * time.Hour).Add(24 * time.Hour)
	if err := engine.Tick(next); err != nil {
		t.Fatal(err)
	}
	run, err = store.Occurrence(id)
	if err != nil || run.ReleasedAt.IsZero() || !api.core.ScheduledExit(finishedLocal, finished.ID) || len(f.attempts) != 3 {
		t.Fatalf("recovered Ready worker did not free the next slot: attempts=%d run=%+v (%v)", len(f.attempts), run, err)
	}
}

func TestScheduleClosingMessageOnlyMatchesLatestCompletedAssistant(t *testing.T) {
	row := func(id, kind, state, message string) protocol.JournalRecord {
		return protocol.JournalRecord{Type: "interaction", Item: json.RawMessage(fmt.Sprintf(
			`{"item_id":%q,"kind":%q,"status":%q,"text":%q}`, id, kind, state, message))}
	}
	history := []protocol.JournalRecord{
		row("first", "agent_message", "in_progress", "Build "),
		row("first", "agent_message", "completed", "passed."),
		row("second", "agent_message", "in_progress", "Correction: "),
		row("second", "agent_message", "completed", "Build failed."),
		row("tool", "tool_run", "completed", "Build passed."),
	}
	if closingMessageInHistory(history, "Build passed.") {
		t.Fatal("an earlier assistant message or later tool result satisfied completion")
	}
	if !closingMessageInHistory(history, "Correction: Build failed.") {
		t.Fatal("latest assistant message lost its streamed prefix")
	}
	history = append(history, row("new-user", "user_message", "completed", "Follow-up work"), history[3])
	if closingMessageInHistory(history, "Correction: Build failed.") {
		t.Fatal("a replayed final satisfied a later user turn")
	}
	history = append(history, row("new-final", "agent_message", "in_progress", "Correction: Build failed."))
	if closingMessageInHistory(history, "Correction: Build failed.") {
		t.Fatal("a partial final satisfied completion")
	}
	for _, boundary := range []protocol.JournalRecord{
		row("newer-user", "user_message", "completed", "Follow-up"),
		{Type: "structured_gap"},
	} {
		late := []protocol.JournalRecord{row("old", "agent_message", "in_progress", "Build "), boundary, row("old", "agent_message", "completed", "passed.")}
		if closingMessageInHistory(late, "Build passed.") {
			t.Fatal("an unfinished item completed across the history boundary")
		}
	}
}
