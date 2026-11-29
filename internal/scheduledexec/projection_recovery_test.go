package scheduledexec

import (
	"errors"
	"reflect"
	"sync"
	"testing"
	"time"

	"github.com/Nathandela/swarm/internal/schedule"
)

type recurringWorkerFixture struct {
	*lifecycleBackend
	closed, stopped bool
	stopErr         error
	reaps           []string
}

func (b *recurringWorkerFixture) ClosingMessage(_, _, _ string) bool { return b.closed }

func (b *recurringWorkerFixture) ReapCompleted(session, attempt string) error {
	if session != attempt {
		return errors.New("worker identity changed")
	}
	b.reaps = append(b.reaps, attempt)
	if b.stopped {
		b.sessions[session] = Session{Stopped: true}
	}
	return b.stopErr
}

func TestRecurringCompletionUnblocksTheNextClaimAfterRecovery(t *testing.T) {
	e, store, worker, job, now := lifecycleFixture(t)
	backend := &recurringWorkerFixture{lifecycleBackend: worker, closed: true}
	e.backend = backend
	due := now.Truncate(24 * time.Hour).Add(32 * time.Hour)
	if err := e.Tick(due); err != nil || len(backend.launches) != 1 {
		t.Fatalf("initial slot: launches=%d err=%v", len(backend.launches), err)
	}
	a := backend.launches[0]
	completedAt := due.Add(time.Minute)
	report := schedule.Completion{Summary: "Synthetic completion", Links: []string{"review.md"}}
	if err := e.Complete(a.RunID, a.AttemptID, a.AttemptID, a.Token, report, completedAt); err != nil {
		t.Fatal(err)
	}
	before, err := store.Occurrence(a.RunID)
	if err != nil || before.State != schedule.OccurrenceReady || before.ProjectedAt.IsZero() || !before.ReleasedAt.IsZero() || len(backend.reaps) != 0 {
		t.Fatalf("completion must project without stopping its caller: %+v (%v)", before, err)
	}
	// Recovery sees the durable Ready row. An attempted signal is still not exit proof.
	e = New(store, e.stateDir, backend)
	backend.closed = false // The live transcript cache is gone after restart.
	backend.stopErr = errors.New("synthetic lost stop reply")
	if err := e.Tick(completedAt.Add(time.Minute)); !errors.Is(err, backend.stopErr) {
		t.Fatalf("missing stop failure: %v", err)
	}
	unreleased, err := store.Occurrence(a.RunID)
	if err != nil || !reflect.DeepEqual(before, unreleased) {
		t.Fatalf("failed stop changed durable completion: %+v (%v)", unreleased, err)
	}
	backend.stopErr = nil
	if err := e.Tick(completedAt.Add(2 * time.Minute)); err != nil {
		t.Fatal(err)
	}
	unreleased, err = store.Occurrence(a.RunID)
	if err != nil || !reflect.DeepEqual(before, unreleased) {
		t.Fatalf("an unconfirmed signal changed durable completion: %+v (%v)", unreleased, err)
	}
	backend.stopped = true
	next := due.Add(24 * time.Hour)
	var group sync.WaitGroup
	for range 2 {
		group.Go(func() {
			if err := e.Tick(next); err != nil {
				t.Error(err)
			}
		})
	}
	group.Wait()
	if len(backend.launches) != 2 || !reflect.DeepEqual(backend.reaps, []string{a.AttemptID, a.AttemptID, a.AttemptID}) {
		t.Fatalf("expected one verified reap and one successor after retry: launches=%d reaps=%v", len(backend.launches), backend.reaps)
	}
	after, err := store.Occurrence(a.RunID)
	if err != nil || after.ReleasedAt.IsZero() {
		t.Fatalf("worker exit did not release: %+v (%v)", after, err)
	}
	after.ReleasedAt = time.Time{}
	if !reflect.DeepEqual(before, after) {
		t.Fatalf("reap changed completed occurrence beyond release: %+v", after)
	}
	if err := e.Complete(a.RunID, a.AttemptID, a.AttemptID, a.Token, report, next); err != nil {
		t.Fatal(err)
	}
	history, err := store.History(job.ID)
	if err != nil || len(history) != 2 || history[0].State != schedule.OccurrenceWorking || len(history[0].Attempts) != 1 {
		t.Fatalf("the next calendar slot failed to dispatch exactly once: %+v (%v)", history, err)
	}
}

func TestRecurringCompletionRetainsAnUnverifiedReservation(t *testing.T) {
	e, store, worker, job, now := lifecycleFixture(t)
	backend := &recurringWorkerFixture{lifecycleBackend: worker}
	e.backend = backend
	due := now.Truncate(24 * time.Hour).Add(32 * time.Hour)
	if err := e.Tick(due); err != nil || len(backend.launches) != 1 {
		t.Fatalf("initial slot: launches=%d err=%v", len(backend.launches), err)
	}
	a := backend.launches[0]
	if err := e.Complete(a.RunID, a.AttemptID, a.AttemptID, a.Token, schedule.Completion{Summary: "Synthetic completion"}, due.Add(time.Minute)); err != nil {
		t.Fatal(err)
	}
	if err := e.Tick(due.Add(24 * time.Hour)); err != nil {
		t.Fatal(err)
	}
	history, err := store.History(job.ID)
	if err != nil || len(history) != 2 || len(backend.reaps) != 0 || history[0].State != schedule.OccurrenceBlocked ||
		len(history[0].Attempts) != 0 || history[1].Completion == nil || !history[1].CompletedAt.IsZero() || !history[1].ReleasedAt.IsZero() {
		t.Fatalf("unverified final did not protect overlap: reaps=%v history=%+v (%v)", backend.reaps, history, err)
	}
}

func TestRecurringClosingMessageAtDueIsReconciledBeforeClaim(t *testing.T) {
	e, store, worker, job, now := lifecycleFixture(t)
	backend := &recurringWorkerFixture{lifecycleBackend: worker, stopped: true}
	e.backend = backend
	due := now.Truncate(24 * time.Hour).Add(32 * time.Hour)
	if err := e.Tick(due); err != nil || len(backend.launches) != 1 {
		t.Fatalf("initial slot: launches=%d err=%v", len(backend.launches), err)
	}
	a := backend.launches[0]
	next := due.Add(24 * time.Hour)
	if err := e.Complete(a.RunID, a.AttemptID, a.AttemptID, a.Token, schedule.Completion{Summary: "Synthetic completion"}, next.Add(-time.Second)); err != nil {
		t.Fatal(err)
	}
	backend.closed = true
	if err := e.Tick(next); err != nil {
		t.Fatal(err)
	}
	history, err := store.History(job.ID)
	if err != nil || len(history) != 2 || len(backend.reaps) != 1 || history[0].State != schedule.OccurrenceWorking ||
		len(history[0].Attempts) != 1 || history[1].ReleasedAt.IsZero() {
		t.Fatalf("the closing message did not release the due slot: reaps=%v history=%+v (%v)", backend.reaps, history, err)
	}
}

func TestProjectionWaitsForSessionRegistryRecovery(t *testing.T) {
	e, store, backend, job, now := lifecycleFixture(t)
	id, err := e.Run(job.ID, schedule.NewID(now), now)
	if err != nil {
		t.Fatal(err)
	}
	attempt := backend.launches[0]
	run, err := store.UpdateOccurrence(id, func(run *schedule.Occurrence) error {
		run.State = schedule.OccurrenceReady
		run.Attempts[0].State = schedule.AttemptComplete
		run.Completion = &schedule.Completion{Summary: "Finished"}
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	delete(backend.sessions, attempt.AttemptID)
	if err := e.project(run); err != nil {
		t.Fatal(err)
	}
	run, err = store.Occurrence(id)
	if err != nil || !run.ProjectedAt.IsZero() {
		t.Fatalf("missing session acknowledged projection: %v (%v)", run.ProjectedAt, err)
	}
	backend.sessions[attempt.AttemptID] = Session{Stopped: true}
	if err := e.Tick(now.Add(time.Minute)); err != nil {
		t.Fatal(err)
	}
	if len(backend.projected) != 1 || backend.projected[0] != attempt.AttemptID {
		t.Fatalf("projections after recovery: %v", backend.projected)
	}
}

func TestWorkspaceLaunchRaceRetriesSameAgent(t *testing.T) {
	e, store, backend, job, now := lifecycleFixture(t)
	job.Spec.AllowOverlap = true
	job, err := store.EditJob(job.ID, job.Spec, now)
	if err != nil {
		t.Fatal(err)
	}
	backend.launchErr = ErrWorkspaceBusy
	id, err := e.Run(job.ID, schedule.NewID(now), now)
	if err != nil {
		t.Fatal(err)
	}
	backend.launchErr = nil
	if err := e.Tick(now.Add(time.Minute)); err != nil {
		t.Fatal(err)
	}
	run, err := store.Occurrence(id)
	if err != nil || run.State != schedule.OccurrenceWorking || len(run.Attempts) != 2 ||
		run.Attempts[0].State != schedule.AttemptDeferred || run.Attempts[0].Agent != run.Attempts[1].Agent {
		t.Fatalf("workspace release did not admit original route: %+v, %v", run, err)
	}
}
