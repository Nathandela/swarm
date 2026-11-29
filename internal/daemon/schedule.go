package daemon

import (
	"errors"
	"fmt"
	"net"

	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/shimwire"
	"github.com/Nathandela/swarm/internal/status"
	"github.com/Nathandela/swarm/internal/worktree"
)

const (
	ScheduleTag        = "automation"
	ScheduleEnvAttempt = "SWARM_SCHEDULE_ATTEMPT"
	ScheduleEnvRun     = "SWARM_SCHEDULE_RUN"
	ScheduleEnvToken   = "SWARM_SCHEDULE_PROOF"
	ScheduleEnvSocket  = "SWARM_SCHEDULE_SOCKET"
	ScheduleEnvBinary  = "SWARM_SCHEDULE_BIN"
)

var ErrScheduledWorkspaceBusy = errors.New("scheduled workspace is owned by a running or unconfirmed Swarm session")
var ErrScheduledWorkspaceInvalid = errors.New("invalid scheduled workspace")
var ErrScheduledWorkerNotIdle = errors.New("scheduled worker is not verifiably idle")

type ScheduledLaunch struct {
	AttemptID        string
	RunID            string
	Token            string
	CompletionSocket string
}

func (d *Daemon) scheduledEnvironment(launch *ScheduledLaunch, id string) []string {
	return []string{
		ScheduleEnvAttempt + "=" + launch.AttemptID,
		ScheduleEnvRun + "=" + launch.RunID,
		ScheduleEnvToken + "=" + launch.Token,
		ScheduleEnvSocket + "=" + launch.CompletionSocket,
		ScheduleEnvBinary + "=" + d.cfg.ShimBinary,
		"SWARM_SESSION_ID=" + id,
	}
}

// ScheduledExit requires the shim's durable receipt, written after containment
// and backend join. A lost shim alone cannot establish that its worker stopped.
func (d *Daemon) ScheduledExit(id, attempt string) bool {
	m, ok := d.Get(id)
	// The final registry update must also be visible to the workspace launch
	// fence before the next occurrence can consume this stop.
	if !ok || attempt == "" || m.ScheduleAttempt != attempt || m.ShimPID <= 0 || m.HermesNative ||
		m.Status.Process == status.ProcessRunning || retirementShimMayLive(m) {
		return false
	}
	exit, hasExit := readExitSideFile(d.sessionDir(id))
	return hasExit && !exit.FinishedAt.IsZero() && !exit.FinishedAt.Before(m.CreatedAt)
}

// ReapScheduledWorker is called under the assembly's input and lifecycle fences.
func (d *Daemon) ReapScheduledWorker(target persist.Meta, attempt string) (bool, error) {
	unlock, err := d.lockComposerCustody()
	if err != nil {
		return false, err
	}
	defer unlock()
	id := target.ID
	m, ok := d.Get(id)
	if !ok || attempt == "" || m.ScheduleAttempt != attempt || !m.ScheduleProjected || m.Role == "manager" || m.WorkerDiscussion != "" || m.HermesNative ||
		m.ShimPID != target.ShimPID || m.ShimStartTime != target.ShimStartTime || m.ConversationID != target.ConversationID ||
		m.Status.Process != status.ProcessRunning || m.Status.Turn != status.TurnIdle || m.Status.Interaction != status.InteractionNone ||
		m.Status.Attention || m.Status.NativeWorkUnknown || d.UnobservedSemanticExecution(id, "") || !d.shimIdentityMatches(m) {
		return false, ErrScheduledWorkerNotIdle
	}
	if !m.ScheduleReapRequested {
		m.ScheduleReapRequested = true
		written, err := d.saveMetaLocked(&m)
		if err != nil {
			return written, err
		}
		if !written {
			return false, ErrScheduledWorkerNotIdle
		}
	}
	// Recover the write embargo even if the daemon dies before the signal.
	if err := syncLaunchDirectories(d.sessionDir(id)); err != nil {
		return true, err
	}
	return true, signalShimChecked(shimSocketPath(d.cfg.StateDir, id), shimwire.SigTerm, func(conn net.Conn) bool {
		unixConn, ok := conn.(*net.UnixConn)
		if !ok {
			return false
		}
		peer, err := retirementPeerPID(unixConn)
		return err == nil && peer == m.ShimPID && d.shimIdentityMatches(m)
	})
}

func (d *Daemon) MarkScheduledExhaustion(id string, exhausted bool) error {
	return d.updateScheduledMeta(id, "", func(m *persist.Meta) bool {
		if m.ScheduleExhausted == exhausted {
			return false
		}
		m.ScheduleExhausted = exhausted
		return true
	})
}

// ProjectScheduledCompletion applies the board marker once. A later owner tag
// edit is permanent even if a recovery tick replays the completion projection.
func (d *Daemon) ProjectScheduledCompletion(id, attempt string) error {
	return d.updateScheduledMeta(id, attempt, func(m *persist.Meta) bool {
		if m.ScheduleProjected {
			return false
		}
		m.ScheduleProjected = true
		m.ScheduledCompleted = true
		m.Tag = ScheduleTag
		return true
	})
}

func (d *Daemon) updateScheduledMeta(id, attempt string, change func(*persist.Meta) bool) error {
	d.writeMu.Lock()
	d.mu.Lock()
	s, ok := d.sessions[id]
	var m persist.Meta
	if ok {
		m = s.meta
	}
	d.mu.Unlock()
	if !ok || m.ScheduleAttempt == "" || (attempt != "" && m.ScheduleAttempt != attempt) {
		d.writeMu.Unlock()
		return fmt.Errorf("scheduled automation: session %q has a different attempt", id)
	}
	if !change(&m) {
		d.writeMu.Unlock()
		return nil
	}
	m.SchemaVersion = persist.SchemaVersion
	m.Env = d.store.MetaEnv(m)
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil {
		return err
	}
	if !written {
		return errors.New("scheduled automation: session disappeared during metadata update")
	}
	if d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return nil
}

// ScheduledWorkspaceAvailable is an advisory check; launch reserves and checks
// the same workspace under the registry mutex before spawning.
func (d *Daemon) ScheduledWorkspaceAvailable(cwd string) bool {
	return d.ScheduleWorkspaceConflict(cwd) == ""
}

// ScheduleWorkspaceConflict returns the owning directory seen by the launch guard.
func (d *Daemon) ScheduleWorkspaceConflict(cwd string) string {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.scheduledWorkspaceConflictLocked(cwd, true)
}

func (d *Daemon) scheduledWorkspaceConflictLocked(cwd string, scheduled bool) string {
	for _, existing := range d.sessions {
		m := existing.meta
		// Leave established ordinary-vs-ordinary launch behavior intact.
		if !scheduled && m.ScheduleAttempt == "" {
			continue
		}
		if m.Status.Process == status.ProcessRunning && worktree.PathsOverlap(cwd, m.ProviderCwd()) {
			return m.ProviderCwd()
		}
		if m.ScheduleAttempt != "" && m.Status.Process == status.ProcessLost && worktree.PathsOverlap(cwd, m.ProviderCwd()) {
			if _, confirmed := readExitSideFile(d.sessionDir(m.ID)); !confirmed {
				return m.ProviderCwd()
			}
		}
	}
	return ""
}
