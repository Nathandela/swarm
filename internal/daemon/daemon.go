// Package daemon is the Epic 5 daemon core: the lifecycle authority that can die
// (kill -9) and come back without losing any agent (S1). It is a flock-before-
// bind singleton (S12), rebuilds its registry from persist.Scan on Open and
// reconnects to live shims by (PID, process-start-time) match (S3), launches
// sessions two-phase with crash-safe reconciliation (S11), merges shim side-
// files as the SOLE meta writer (G6), routes kill/delete, enforces a max-session
// cap (S-7), and auto-starts detached on demand (D-1).
package daemon

import (
	"context"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	// internal/adapter is imported for ONE pure syntax predicate,
	// IsCanonicalConversationID (see SetConversationID). The layering rule this
	// package states repeatedly is that the daemon never RESOLVES an adapter --
	// argv, capture rows and backend plans are composed by the assembly and only
	// carried here — and that rule is intact: nothing below constructs or consults
	// an Adapter. internal/adapter depends only on internal/vt, so there is no cycle.
	"github.com/Nathandela/swarm/internal/adapter"
	"github.com/Nathandela/swarm/internal/hermesinput"
	"github.com/Nathandela/swarm/internal/idempotency"
	"github.com/Nathandela/swarm/internal/journal"
	"github.com/Nathandela/swarm/internal/logins"
	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/shim"
	"github.com/Nathandela/swarm/internal/status"
)

// pidFileName is the daemon's own pidfile within the state dir, used by
// `swarm daemon restart` to stop the running daemon before starting its
// replacement. It is not a session and is skipped by persist.Scan (a file, not a
// session directory).
const pidFileName = "daemon.pid"

// Tunables for the daemon's async machinery. All bound waits so nothing hangs.
const (
	monitorPoll = 100 * time.Millisecond // liveness poll for reconnected shims
	dialTimeout = 3 * time.Second        // dial a shim's per-session socket
	helloIO     = 3 * time.Second        // per-op deadline on a shim handshake
)

// deleteWait bounds Delete's wait for a shim to exit after termination, and
// killSpawnedShim's wait for an aborting shim. It is a var (not a const) so a test
// can shorten it to exercise the termination-timeout path quickly.
var deleteWait = 10 * time.Second

// Idempotency-store retention (C4 / R-IDP.4 / A5 review R6). Without these the log
// grows unbounded: every remote kill/delete/take_control/launch appends a permanent
// fsync'd record replayed IN FULL on every restart. A device-signed command's
// ExpiresAt is capped server-side at now+1h (F5), so no accepted command can be
// valid past ~1h. The store GCs on UpdatedAt (not ExpiresAt), so a 24h TTL — far
// larger than the 1h validity cap — can NEVER drop a record whose command is still
// replayable: by the time a record ages out, any command it guards is long expired,
// closing the R6 hole by construction. MaxEntries refuses new operations at capacity;
// compaction never removes unexpired guards to make room for unrelated commands.
const (
	idempotencyTTL             = 24 * time.Hour
	idempotencyMaxEntries      = 100_000
	idempotencyCompactInterval = time.Hour
)

// Control records stay on disk; conversation payloads occupy only the live RAM
// window. Restart or eviction exposes a replay floor and authoritative roster.
const (
	journalMaxBytes  = 64 << 10
	journalMaxFiles  = 16
	journalMaxTotal  = 1 << 20
	journalLiveBytes = 8 << 20
)

// Registry is the read view of the session roster (frozen API).
type Registry interface {
	List() []persist.Meta
	Get(id string) (persist.Meta, bool)
}

// Config configures a daemon instance.
type Config struct {
	WorkerInstance func(string, int, ...int64) (string, error)
	// NativeInputEnabled is checked at launch; nil keeps ordinary sessions unchanged.
	NativeInputEnabled func() bool

	StateDir    string
	SocketPath  string
	LockPath    string
	MaxSessions int
	ShimBinary  string
	LogPath     string
	// BeforeLoad converts on-disk state while the singleton lock is held.
	BeforeLoad func() error

	// onMetaSave, when non-nil, fires after every daemon meta write with the
	// just-saved meta (test seam E5.3). It observes the reconnect-before-lost
	// ordering: a live shim is never persisted as lost.
	onMetaSave func(persist.Meta)
	// groupNow is a test clock for category transitions. Production leaves it nil
	// and uses time.Now.
	groupNow func() time.Time

	// PreLaunch and PreDelete are optional launch-time isolation hooks (Epic 12):
	// the daemon core calls them generically and carries no worktree-specific
	// logic itself. Both are nil by default (opt-in; every pre-Epic-12 Config
	// leaves current behavior unchanged).
	//
	// PreLaunch runs in launch(), after the session id is reserved and before the
	// shim is spawned. A non-nil cwdOverride replaces the AGENT's working
	// directory (e.g. an isolated git worktree) without altering the persisted
	// meta.Cwd. An error aborts the launch cleanly before any shim exists.
	PreLaunch func(id string, spec LaunchSpec) (cwdOverride string, err error)
	// FinalizeLaunch freezes launch configuration after the actual cwd is known.
	// It runs before any durable reservation or process spawn.
	FinalizeLaunch func(id string, spec LaunchSpec) (LaunchSpec, error)

	// PreDelete runs in Delete, before the session's directory is torn down. An
	// error preserves the session metadata so cleanup can be retried.
	PreDelete func(m persist.Meta) error
	// PreDeleteWithPolicy, when non-nil, supersedes PreDelete during Delete so
	// DeleteWithWorktreePolicy can pass an owner-approved worktree override
	// policy ("", "keep", or "force"). Launch rollbacks still invoke PreDelete.
	PreDeleteWithPolicy func(m persist.Meta, worktreePolicy string) error
	// ManagerDeletionGeneration returns the stopped native generation, if proved.
	// Delete calls it under the metadata writer fence, before removing the session.
	ManagerDeletionGeneration func(persist.Meta) string
	// ManagerLostStartup proves that the exact lost Codex dispatcher never gained native input.
	// It reads only on-disk and process evidence, including when the launch registry is locked.
	ManagerLostStartup func(persist.Meta, string) bool

	// OnSessionStart and OnSessionEnd are optional status-engine wiring hooks (Epic
	// 11). Both are nil by default (opt-in; pre-Epic-11 configs are unchanged).
	//
	// OnSessionStart fires for a launched session — once at fresh launch (after the
	// shim identity is persisted) and again on reconcile when a live shim is
	// reconnected after a daemon restart (L2) — with the session's meta and its
	// per-session hook token. The assembly registers the session with the engine
	// here so an authenticated hook callback can drive its status. The token is
	// never written to meta.json; at fresh launch it arrives from the launch path,
	// and on reconnect reconcile re-reads it from the 0600 shim-launch.json (ADR-004).
	//
	// OnSessionEnd fires when a session ends (its shim exits, or it is deleted), so
	// the assembly retires the engine session and its token (S6).
	OnSessionStart func(m persist.Meta, token string)
	OnSessionEnd   func(id string)
	// OpenCodeReady arms native observation before initial input or owner-input release.
	OpenCodeReady func(context.Context, persist.Meta) error

	// BackendPlanner, when non-nil, is asked at spawn whether a session needs a SIDE
	// PROCESS (Wave R7, Mirror M4.1; backend.go). nil -- and a nil answer -- is the
	// ordinary case: most CLIs need none, and no session of any other provider is touched.
	BackendPlanner BackendPlanner

	// ConnHandler, when non-nil, REPLACES the daemon's minimal 4-byte version
	// handshake (serveClient) as the handler for every connection accepted on the
	// singleton socket (Epic 8 assembly). The daemon still owns the socket —
	// flock-before-bind, stale-socket reclaim under the lock, and the accept loop
	// all stay here (S12) — but the connection SERVING moves to the caller, so the
	// skeleton can run protocol.Server's per-connection loop (and demux hook posts)
	// on the daemon's own socket instead of binding a second one. Each accepted
	// connection is handed to ConnHandler in its own goroutine; the handler owns
	// closing it.
	ConnHandler func(net.Conn)
}

// LaunchSpec is a request to launch a new session.
type ResumeSourceFence struct {
	Instance      string
	ShimPID       int
	ShimStartTime int64
}

type LaunchSpec struct {
	// CheckWorktreeDestination is a host-side check on the physical checkout path.
	CheckWorktreeDestination func(string) error `json:"-"`

	WorkerParentInputHash   string `json:"-"`
	WorkerParentShimPID     int    `json:"-"`
	WorkerParentShimStart   int64  `json:"-"`
	RepairWorkerReservation bool   `json:"-"`
	DispatcherProof         string `json:"-"`
	workerDiscussion        string
	WorkerBridge            string   `json:"-"`
	ScheduledCodexSandbox   string   `json:"-"`
	CodexPolicy             []string `json:"-"`
	managerLogin            *managerLoginBinding
	Manager                 *ManagerLaunchSpec
	HermesOrigins           []string                   `json:"-"`
	HermesInput             *hermesinput.SessionConfig `json:"-"`
	RequiredRuntime         string                     `json:"-"`
	OpenCodeBinding         *persist.OpenCodeBinding   `json:"-"`
	OpenCodeEnv             []string                   `json:"-"`
	OpenCodeLaunch          *shim.OpenCodeConfig       `json:"-"`
	LoginRuntime            *logins.Runtime
	LoginStateRoot          string
	LoginSwitchID           string
	LoginSwitchSource       string
	InputEmbargo            string
	AgentType               string
	Argv                    []string
	Cwd                     string
	ClientEnv               []string
	Cols, Rows              int
	Options                 map[string]string
	// Name is the optional user-provided session label. The daemon only stamps it
	// into the session meta; an empty name falls back to the agent name at display
	// time (P2 / bd agents-tracker-4e2).
	Name string
	// Tag is the optional manual grouping label given at creation -- the same label
	// SetTag assigns to a live session. Like Name, the daemon only stamps it into
	// the session meta, and it is stamped with the RESERVATION, so a tagged launch
	// has no window in which the session exists untagged.
	Tag string
	// InitialPrompt is the optional first prompt text. The Epic 9 adapter composes
	// it into the agent argv; the daemon only carries it (F8).
	InitialPrompt string
	// ConversationID, when non-empty, is a provider-native identity already known
	// before launch (for example, an owner-local import from another supervisor).
	// The daemon seeds it into meta atomically with the new session reservation.
	ConversationID string
	// ResumedFrom, when non-empty, is the LOCAL id of a prior session this launch
	// resumes (Epic 11 / R-2). The daemon stamps it into the new session's
	// meta.ResumedFrom, linking the two; resolving the reference and composing the
	// adapter's resume argv is the assembly's job (the daemon only carries the link).
	ResumedFrom string
	// ResumeSource pins an exact reliable owner resume through reservation.
	ResumeSource *ResumeSourceFence
	// SpawnedFrom, when non-empty, is the LOCAL id of the session that spawned this
	// one (ADR-010-inter-session-orchestration D4), and SpawnIntent is "handoff" or
	// "delegate". The daemon only stamps them into meta — exactly as it does ResumedFrom.
	SpawnedFrom string
	SpawnIntent string
	// Supervision is the supervision mode of a handoff child (ADR-010 Amendment 3
	// C1): "passive", "manual" or "none", empty otherwise. Stamped into meta verbatim,
	// like the lineage above; the server validates it, the assembly's supervisor acts on it.
	Supervision string
	// CaptureEvents are the session adapter's capture=raw events
	// (ADR-010-adapter-structured-capture §6), injected into the agent env so its
	// `swarm hook` keeps the CLI's own body for those events and no others. Resolved
	// by the assembly from the adapter's SignalSources, exactly like Argv: the daemon
	// resolves no adapter and only carries what it is given.
	CaptureEvents []string
	// Backend, when non-nil, is the session's RESOLVED backend plan (Wave R7, Mirror M4.1).
	// The daemon CARRIES it and never derives it: the assembly resolves it from the
	// session's adapter through adapter.ResolveBackend -- which performs the core's
	// LookPath and session-dir containment checks -- exactly as it resolves Argv and
	// CaptureEvents, because this package resolves no adapter.
	Backend *BackendSpec
	// OperationID is the durable launch identity. Signed remote launches use
	// `<device_id>:<client-ULID>`; reliable owner launches also set OwnerLaunchHash.
	// Legacy local launches leave it empty (no idempotency reservation).
	OperationID string
	// OwnerLaunchHash binds an owner operation to its exact wire request. Unlike
	// signed remote launches, uncertain owner launches must never be re-driven.
	OwnerLaunchHash string
	// Scheduled is available only to trusted local daemon assembly.
	Scheduled *ScheduledLaunch
	// AuthIdentity is the provider-account identity the agent is being launched
	// under (ADR-024). The assembly resolves it from the adapter's AuthProbe and
	// the credentials on disk — exactly as it resolves Argv — and the daemon only
	// stamps it into meta.AuthIdentity.
	AuthIdentity string
	CLIIdentity  *persist.CLIIdentity
	// ExpectedCLIIdentity gates an automatic refresh against installer races.
	ExpectedCLIIdentity *persist.CLIIdentity
}

// session is the daemon's live handle on one session: its last-known meta plus a
// per-session stop channel that halts its monitor without finalizing it (Delete,
// and the clean-shutdown / abandon paths via the shared stop below).
type session struct {
	agyLastRepeat time.Time // guarded by writeMu; repeated ticks only advance the in-memory clock
	meta          persist.Meta
	stop          chan struct{}
	// persisted is false for a launch reservation until its first saveMetaLocked
	// commits, and true for any session known to disk (adopted via putMem). It lets
	// the journal choke point tell a fresh launch (no prior on disk) apart from a
	// running->running status tick, so exactly one `launched` record is written even
	// though the reservation already occupies the registry slot before that write.
	persisted bool
	// Guarded by mu. Hold off Kill and Delete while the launch owns the reservation.
	scheduledLaunching bool
}

// Daemon is the running lifecycle authority. Exactly one holds the flock + bound
// socket (S12).
type Daemon struct {
	openedAt time.Time // live agy ticks from the previous daemon epoch are stale
	cfg      Config
	store    *persist.Store
	journal  *journal.Journal   // daemon-wide durable event log (R-JRN)
	idem     *idempotency.Store // two-phase launch idempotency (R-IDP)
	lockFile *os.File
	listener net.Listener

	mu       sync.Mutex          // guards sessions + closed
	sessions map[string]*session // the registry
	closed   bool

	// savedEnv is daemon.env as read back at Open: the environment nil-ClientEnv
	// launches (the remote/preset path) resolve against, so every consumer of "the
	// daemon's policy environment" reads the ONE file converge also spawns from
	// (ADR-020) rather than this process's live environ. The two are identical at
	// every start today; they diverge the day the write policy learns to keep a
	// good file over a bare start, and this field is what makes that day a no-op
	// here. nil (a failed read) falls back to the live environ via PolicyEnv.
	savedEnv []string

	writeMu  sync.Mutex     // serializes meta writes (single-writer, G6)
	deleteMu sync.Mutex     // serializes cleanup after termination, preserving retryable rows
	stopCh   chan struct{}  // closed by Close/abandon: stop monitors + accept loop
	wg       sync.WaitGroup // accept loop + poll/launched supervisors (not the reapers)

	// tombMu guards deleted, a set of ids removed by Delete. A concurrent exit-merge
	// must not recreate a session's dir or registry entry after Delete removed it
	// (F3): saveMeta/putMem consult this set and skip a tombstoned id. It is a leaf
	// lock, taken only for the brief map op. The set grows by one per Delete over the
	// daemon's lifetime; that bound is acceptable (ids are never reused).
	tombMu  sync.Mutex
	deleted map[string]struct{}

	// reapMu serializes reapOrphanBackend's read-validate-kill-remove sequence. Its three
	// callers -- markLost (a Kill RPC goroutine), handleShimExit (the shim monitor) and
	// reconcile's orphan arm -- can otherwise interleave two reaps of the same session:
	// both validate the same recorded (pid, start-time), the first kills and removes the
	// record, and a pid recycled inside that window hands the second one's signal to a
	// stranger's group. A leaf lock like tombMu; reaps happen only on session death, so
	// daemon-wide is the simple shape and contention is irrelevant.
	reapMu sync.Mutex

	// gapEmitMu makes the journal scan + append in EmitStructuredGapOnce one
	// transaction among gap reporters. Journal.Append is durable; this lock only
	// closes the in-process check/append race between two drainers.
	gapEmitMu sync.Mutex
}

// Open acquires the singleton (flock-before-bind), rebuilds the registry from the
// meta scan, reconnects live shims, and starts serving. It returns
// ErrAlreadyRunning if another daemon holds the lock.
func Open(cfg Config) (*Daemon, error) {
	store, err := persist.NewStore(cfg.StateDir) // creates + hardens the state dir 0700
	if err != nil {
		return nil, err
	}

	lockFile, err := acquireLock(cfg.LockPath)
	if err != nil {
		return nil, err // ErrAlreadyRunning if held, else a real error
	}
	if cfg.BeforeLoad != nil {
		if err := cfg.BeforeLoad(); err != nil {
			_ = releaseLock(lockFile)
			return nil, err
		}
	}

	// Bind the socket only AFTER the lock is held; unlink a stale socket under the
	// lock so a crashed prior daemon's leftover path is reclaimed safely (S12).
	listener, err := bindSocket(cfg.SocketPath)
	if err != nil {
		_ = releaseLock(lockFile)
		return nil, err
	}

	// The daemon-wide durable journal (R-JRN) and the two-phase idempotency store
	// (R-IDP) both live under the state dir and must be open BEFORE reconcile, whose
	// restart transitions journal through the saveMeta choke point.
	jrnl, err := journal.Open(filepath.Join(cfg.StateDir, "journal"),
		journal.Options{MaxBytes: journalMaxBytes, MaxFiles: journalMaxFiles, MaxTotalBytes: journalMaxTotal, LiveBytes: journalLiveBytes})
	if err != nil {
		_ = listener.Close()
		_ = releaseLock(lockFile)
		return nil, err
	}
	idem, err := idempotency.OpenWithOptions(filepath.Join(cfg.StateDir, "idempotency"),
		idempotency.Options{TTL: idempotencyTTL, MaxEntries: idempotencyMaxEntries})
	if err != nil {
		_ = jrnl.Close()
		_ = listener.Close()
		_ = releaseLock(lockFile)
		return nil, err
	}

	d := &Daemon{
		openedAt: time.Now(),
		cfg:      cfg,
		store:    store,
		journal:  jrnl,
		idem:     idem,
		lockFile: lockFile,
		listener: listener,
		sessions: make(map[string]*session),
		stopCh:   make(chan struct{}),
		deleted:  make(map[string]struct{}),
	}
	if err := d.startLogMaintenance(); err != nil {
		_ = jrnl.Close()
		_ = listener.Close()
		_ = releaseLock(lockFile)
		return nil, err
	}
	writePIDFile(cfg.StateDir) // best-effort; for `swarm daemon restart`
	// Record the environment this daemon started with, so an unattended restart can
	// spawn the replacement from it instead of from a timer's bare environment (L2).
	// Best-effort like the pidfile: a daemon that serves is worth more than one that
	// refuses to start over a file only tomorrow's converge reads, and its absence is
	// exactly what makes that converge refuse.
	if err := writeSavedEnv(cfg.StateDir); err != nil {
		d.logf("save daemon environment: %v", err)
	}
	// Read the file back rather than trusting the write: when the write failed but an
	// older daemon.env survives, launches resolve against that survivor -- the same
	// preference converge has -- and a failed read leaves nil, which PolicyEnv turns
	// into the live environ (today's exact behavior).
	// len > 0, not err == nil: LoadSavedEnv deliberately returns non-nil EMPTY
	// for an empty file (that loudness serves the restart path), and an empty
	// environment adopted here would hand nil-ClientEnv launches no PATH and no
	// HOME -- the round-4 BLOCKER-1 failure (R1 audit M2). Empty degrades to the
	// live environ exactly like an unreadable file.
	if saved, err := LoadSavedEnv(cfg.StateDir); err == nil && len(saved) > 0 {
		d.savedEnv = saved
	} else if err != nil {
		d.logf("read saved daemon environment: %v", err)
	}

	// Rebuild + reconnect BEFORE serving so List/Get are correct. A scan failure is
	// fatal to Open: serving a blind, possibly-empty registry would silently drop
	// live sessions (F4). Release everything acquired above before returning.
	if err := d.reconcile(); err != nil {
		close(d.stopCh)
		d.wg.Wait()
		_ = d.listener.Close()
		_ = d.journal.Close()
		removePIDFile(cfg.StateDir)
		_ = releaseLock(lockFile)
		return nil, err
	}

	// Resolve launch idempotency records left in flight by a mid-launch crash whose
	// reserved session did not survive (W1 missing / W3 reconcile-LOST), so the
	// operation_id is re-drivable rather than a permanent poison/corpse (fix-pack 4a).
	// Runs after reconcile so d.sessions already reflects the reconnected world.
	d.resolveStaleLaunches()

	// Bound the idempotency log (C4): compact once at startup — AFTER
	// resolveStaleLaunches has seen the full replayed set — so the NEXT restart's
	// replay is bounded, then keep it bounded with a lifecycle-tied ticker. Both drop
	// only TTL-expired records; a within-validity command's replay guard is
	// never GC'd (R6, see idempotencyTTL). The initial Compact is best-effort: a
	// failure must not block serving, so it is logged, not fatal.
	if err := d.idem.Compact(); err != nil {
		d.logf("idempotency compact (startup): %v", err)
	}
	d.wg.Add(1)
	go d.compactLoop()

	d.wg.Add(1)
	go d.acceptLoop()

	return d, nil
}

// compactLoop periodically compacts the idempotency store so its durable log stays
// bounded over the daemon's lifetime (C4). It is registered on d.wg and returns on
// d.stopCh, so Close drains it — no goroutine leak. Mirrors pollMonitor's shape.
func (d *Daemon) compactLoop() {
	defer d.wg.Done()
	t := time.NewTicker(idempotencyCompactInterval)
	defer t.Stop()
	for {
		select {
		case <-d.stopCh:
			return
		case <-t.C:
			if err := d.idem.Compact(); err != nil {
				d.logf("idempotency compact: %v", err)
			}
		}
	}
}

// List returns a snapshot of every session's meta.
func (d *Daemon) List() []persist.Meta {
	d.mu.Lock()
	defer d.mu.Unlock()
	out := make([]persist.Meta, 0, len(d.sessions))
	for _, s := range d.sessions {
		out = append(out, cloneOpenCodeMeta(s.meta))
	}
	return out
}

// Get returns a session's meta by id.
func (d *Daemon) Get(id string) (persist.Meta, bool) {
	d.mu.Lock()
	defer d.mu.Unlock()
	s, ok := d.sessions[id]
	if !ok {
		return persist.Meta{}, false
	}
	return cloneOpenCodeMeta(s.meta), true
}

// SetStatus routes an engine-derived status change through the daemon's single
// meta writer (G6), making it durable and observable in List — the write seam the
// status engine's Emit uses (Epic 11 seam c). Only the ACTIVITY dimensions
// (turn/interaction) are applied: the daemon stays the sole authority on the
// lifecycle dimension (process), so a late engine emit can never resurrect an
// exited or lost session. It is a no-op for an unchanged status and an error for
// an unknown session; a tombstoned (deleted) session is dropped by saveMeta.
func (d *Daemon) SetStatus(id string, s status.Status) error {
	return d.setStatus(id, s, "")
}

// SetOpenCodeStatus fences native observations at the sole durable writer.
func (d *Daemon) SetOpenCodeStatus(id, generation string, s status.Status) error {
	if generation == "" {
		return fmt.Errorf("daemon: missing OpenCode status generation")
	}
	return d.setStatus(id, s, generation)
}

func (d *Daemon) setStatus(id string, s status.Status, generation string) error {
	// Hold writeMu across the whole read-modify-write so the status write is an
	// ATOMIC RMW against the CURRENT meta under one serialization boundary. Every
	// process-dimension writer (handleShimExit/markLost/reconcile via saveMeta)
	// also commits under writeMu, so re-reading the live meta HERE, inside the
	// write section, observes any exit that already committed — closing the TOCTOU
	// window in which a stale read let a late emit resurrect an exited session (F1).
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	closed := d.closed
	var m persist.Meta
	if ok {
		m = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: unknown session %q", id)
	}
	if strings.HasPrefix(generation, "hermes:") {
		desc, readErr := hermesinput.ReadDescriptor(d.sessionDir(id))
		if closed || !m.HermesNative || readErr != nil || "hermes:"+desc.Generation != generation || desc.ShimPID != m.ShimPID || desc.ShimStartTime != m.ShimStartTime {
			d.writeMu.Unlock()
			return fmt.Errorf("daemon: stale Hermes native status observation")
		}
	} else if generation != "" && (closed || m.RequiredRuntime != persist.RequiredRuntimeOpenCode || m.OpenCodeBinding == nil || m.OpenCodeBinding.Generation != generation) {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: stale OpenCode status observation")
	}
	// Refuse to persist activity for a session that is no longer running: the
	// daemon stays the sole authority on the process dimension, so a late engine
	// emit can never overwrite an exited or lost session back to running (F1).
	if m.Status.Process != status.ProcessRunning {
		d.writeMu.Unlock()
		return nil
	}
	next := m.Status
	next.Turn = s.Turn
	next.Interaction = s.Interaction
	next.Attention = s.Attention
	if next == m.Status {
		d.writeMu.Unlock()
		return nil // no activity change to persist
	}
	m.Status = next
	m.SchemaVersion = persist.SchemaVersion
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil || !written {
		return err
	}
	if d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return nil
}

// SetConversationID records a session's native conversation id captured from its
// output (Epic 11 / R-2) — the id a later resume replays. It is WRITE-ONCE: the
// first non-empty capture wins and later captures are ignored, so the id never
// flaps. The write goes through the sole meta writer under writeMu (G6, no second
// writer); an unknown or tombstoned session and an empty id are no-ops. A capture
// that cannot be this provider's id is refused before the latch (see below) and is
// likewise a no-op, not an error.
func (d *Daemon) SetConversationID(id, convID string) error {
	if convID == "" {
		return nil
	}
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	var m persist.Meta
	if ok {
		m = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: unknown session %q", id)
	}
	// VALIDATE BEFORE LATCHING. The transcript-tail scraper can extract something
	// that is not an id at all — on the owner's machine two real claude sessions
	// had latched the literal "./cmd/swarm/" — and because the latch is write-once,
	// junk in the field means the AUTHORITATIVE hook-sourced id can never correct
	// it. Refusing here, BEFORE the write-once branch, leaves the field EMPTY so
	// that later capture still wins; write-once itself is untouched, only the set
	// of values allowed to take the latch shrinks. The check is gated on agent type
	// exactly as skeleton's validateStoredResumeConversationID gates it: claude and
	// codex are the only providers whose id format is characterized, and refusing an
	// uncharacterized provider's perfectly valid id would be a regression. A refusal
	// returns nil because it is a policy outcome, not a fault: SetConversationID
	// already answers nil whenever a capture does not become the stored id, and its
	// callers log every error they get while the scraper retries on every transcript
	// growth.
	if (m.AgentType == "claude" || m.AgentType == "codex") && !adapter.IsCanonicalConversationID(convID) {
		d.writeMu.Unlock()
		return nil
	}
	if m.ConversationID != "" {
		d.writeMu.Unlock()
		return nil // write-once: already captured
	}
	m.ConversationID = convID
	m.SchemaVersion = persist.SchemaVersion
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil || !written {
		return err
	}
	if d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return nil
}

// Rename updates a session's user-provided display label (v0.5). The new name is
// re-validated/sanitized server-side (the protocol layer) before it reaches here;
// the daemon persists it through the SINGLE meta writer (G6) so the change is
// durable and observable in List, and fires onMetaSave so a roster event fans out
// to every client (all clients converge). It mirrors SetConversationID's RMW under
// writeMu. An unknown session is an error; a no-op rename (same name) skips the
// write; a tombstoned session is dropped by saveMetaLocked. NameSetAt is stamped now:
// this is swarm's own rename, the moment the newest-wins clock (ADR-022) records.
func (d *Daemon) Rename(id, name string) error {
	_, err := d.rename(id, name, time.Time{})
	return err
}

// RenameAt compares the native observation and commits it under the same write lock.
func (d *Daemon) RenameAt(id, name string, at time.Time) (bool, error) {
	if at.IsZero() {
		return false, nil
	}
	return d.rename(id, name, at)
}

func (d *Daemon) rename(id, name string, at time.Time) (bool, error) {
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	var m persist.Meta
	if ok {
		m = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return false, fmt.Errorf("daemon: unknown session %q", id)
	}
	priorTitle := m.AgyTitle
	changed := m.Name != name
	if at.IsZero() {
		at = time.Now()
	} else if m.AgentType == "agy" {
		if at.Before(d.openedAt) || !at.After(sess.agyLastRepeat) || !at.After(m.AgyTitleObservedAt) {
			d.writeMu.Unlock()
			return false, nil
		}
		if m.AgyTitle == name {
			sess.agyLastRepeat = at
			d.writeMu.Unlock()
			return false, nil
		}
		// A pre-upgrade session with a post-launch name may already have a manual override.
		baseline := m.AgyTitle == "" && m.NameSetAt.After(m.CreatedAt)
		changed = changed && !baseline && at.After(m.NameSetAt)
		m.AgyTitle, m.AgyTitleObservedAt = name, at
	} else {
		changed = changed && at.After(m.NameSetAt)
	}
	if changed {
		m.Name, m.NameSetAt = name, at
	} else if priorTitle == m.AgyTitle {
		d.writeMu.Unlock()
		return false, nil
	}
	m.SchemaVersion = persist.SchemaVersion
	m.Env = d.store.MetaEnv(m)
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil || !written {
		return false, err
	}
	if changed && d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return changed, nil
}

// SetTag updates a session's manual grouping label. It follows the same durable,
// observable single-writer path as Rename; an empty tag clears the assignment.
func (d *Daemon) SetTag(id, tag string) error {
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	var m persist.Meta
	if ok {
		m = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: unknown session %q", id)
	}
	if m.Tag == tag {
		d.writeMu.Unlock()
		return nil
	}
	m.Tag = tag
	m.ScheduledCompleted = false
	m.SchemaVersion = persist.SchemaVersion
	m.Env = d.store.MetaEnv(m)
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil || !written {
		return err
	}
	if d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return nil
}

// SetRosterHidden archives an ended attempt without removing its history or checkout.
func (d *Daemon) SetRosterHidden(id string, hidden bool) error {
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	var m persist.Meta
	if ok {
		m = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: unknown session %q", id)
	}
	if m.RosterHidden == hidden {
		d.writeMu.Unlock()
		return nil
	}
	if hidden && m.Status.Process == status.ProcessRunning {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: cannot hide running session %q", id)
	}
	m.RosterHidden = hidden
	m.SchemaVersion = persist.SchemaVersion
	m.Env = d.store.MetaEnv(m)
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil || !written {
		return err
	}
	if d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return nil
}

// Close is a clean shutdown: stop serving and release the singleton (flock +
// socket). Running shims are independent and survive; their monitors are stopped
// without finalizing them. The lock is released so a fresh daemon can take over.
func (d *Daemon) Close() error {
	d.mu.Lock()
	if d.closed {
		d.mu.Unlock()
		return nil
	}
	d.closed = true
	close(d.stopCh)
	d.mu.Unlock()

	_ = d.listener.Close() // unlinks the socket (clean shutdown)
	d.wg.Wait()            // accept loop + supervisors drain on stopCh
	d.writeMu.Lock()
	defer d.writeMu.Unlock()
	_ = d.journal.Close()
	// The idempotency store fsyncs every write, so dropping its handle loses nothing;
	// it exposes no Close (internal/idempotency), so the fd is released on GC.
	removePIDFile(d.cfg.StateDir)
	return releaseLock(d.lockFile)
}

// abandon models a kill -9 of the daemon (E5.8/S1): drop the lock + socket fds
// with NO cleanup and NO shim signalling, exactly as the OS does when the daemon
// is SIGKILLed. The socket file is deliberately left on disk (stale) for the next
// Open to reclaim under the lock; no meta is finalized and no shim is touched.
func (d *Daemon) abandon() {
	d.mu.Lock()
	if d.closed {
		d.mu.Unlock()
		return
	}
	d.closed = true
	close(d.stopCh) // stop monitors + accept loop WITHOUT finalizing anything
	d.mu.Unlock()

	// Leave the socket file on disk (as a crash would): drop the fd only.
	if ul, ok := d.listener.(*net.UnixListener); ok {
		ul.SetUnlinkOnClose(false)
	}
	_ = d.listener.Close()
	_ = d.lockFile.Close() // release the flock as the OS would on process death
	// Every journal / idempotency write was fsync'd before its ack, so dropping these
	// handles (as a kill -9 would) loses nothing already made durable. The idempotency
	// store exposes no Close (internal/idempotency), so only the journal handle closes.
	_ = d.journal.Close()
}

// saveMeta is the SINGLE meta-write choke point (G6): it stamps the meta to the
// on-disk form, persists it atomically, updates the in-memory registry, and fires
// the onMetaSave observer. Writes are serialized by writeMu.
func (d *Daemon) saveMeta(m persist.Meta) error {
	m.SchemaVersion = persist.SchemaVersion

	d.writeMu.Lock()
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err != nil || !written {
		return err
	}
	if d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return nil
}

// saveMetaLocked persists m to disk AND publishes it to the in-memory registry as
// ONE step; the caller holds writeMu, so the on-disk write and the in-memory
// update commit together and no reader can observe disk and memory disagreeing
// (this is what lets SetStatus re-read a trustworthy live process dimension under
// writeMu, F1). The tombstone check + store.Save are under writeMu, mutually
// exclusive with Delete's tombstone-set + store.Delete, so a merge racing a Delete
// can never recreate the session dir after it is removed (F3). It returns
// written=false for a tombstoned id, leaving disk and memory untouched. Firing the
// onMetaSave observer is the caller's job, done after writeMu is released.
//
// m.Env is NOT re-filtered here (R3.1.2 dedup): store.Save is the sole allowlist
// enforcement point (persist.go, ADR-004), and every caller of saveMeta/
// saveMetaLocked already carries pre-filtered Env — freshly filtered at Meta
// construction (launch.go) or inherited unchanged from a previously-persisted,
// already-filtered Meta (reconcile scan, sess.meta). A future caller that
// constructs a Meta from a raw, unfiltered env source must filter before
// reaching here, or the unfiltered value will reach the in-memory registry
// (store.Save only protects disk, since it filters its own copy of m).
func (d *Daemon) saveMetaLocked(m *persist.Meta) (written bool, err error) {
	if m.HermesNative && m.ConversationID == "" && m.CLIIdentity != nil {
		if desc, readErr := hermesinput.ReadDescriptor(d.sessionDir(m.ID)); readErr == nil && desc.WorkerID == m.ID && desc.ShimPID == m.ShimPID && desc.ShimStartTime == m.ShimStartTime && desc.ProviderVersion == m.CLIIdentity.Version {
			m.ConversationID = desc.Binding.SessionID
		}
	}
	if m.HermesNative && m.Status.Process != status.ProcessRunning {
		*m = protectHermesNative(*m)
	}
	if m.HermesNative {
		m.SchemaVersion = persist.HermesSchemaVersion
	}
	if m.RequiredRuntime == persist.RequiredRuntimeOpenCode {
		m.SchemaVersion = persist.OpenCodeSchemaVersion
	}
	if d.isDeleted(m.ID) {
		return false, nil // session was deleted; do not resurrect its on-disk state
	}
	// Derive the journal record from the PREVIOUS state, read BEFORE putMem overwrites
	// it. A launch reservation is prevExists=false (persisted still false) so a fresh
	// launch journals `launched`, not a same-group tick.
	d.mu.Lock()
	prevSess, inMap := d.sessions[m.ID]
	prevExists := inMap && prevSess.persisted
	var prev persist.Meta
	if prevExists {
		prev = prevSess.meta
	}
	d.mu.Unlock()

	// Category-entry time changes only when the derived display group changes.
	// Every durable meta mutation passes this choke point, so unrelated writes
	// (rename, conversation-id capture, activity within one group) preserve it.
	if prevExists {
		if status.Derive(prev.Status) != status.Derive(m.Status) {
			m.GroupEnteredAt = d.categoryNow()
		} else {
			m.GroupEnteredAt = prev.EffectiveGroupEnteredAt()
		}
	} else if m.GroupEnteredAt.IsZero() {
		m.GroupEnteredAt = m.EffectiveGroupEnteredAt()
		if m.GroupEnteredAt.IsZero() {
			m.GroupEnteredAt = d.categoryNow()
		}
	}

	// WAL: the journal record is durable BEFORE the meta write, so a crash may leave a
	// journal record without meta (tolerable) but never meta without journal (A7).
	if rec, ok := journalRecordFor(prev, prevExists, *m); ok {
		rec.SessionInstance = d.recordedJournalInstance(*m)
		if _, jerr := d.appendJournal(rec); jerr != nil {
			return false, jerr
		}
	}
	if err := d.store.Save(*m); err != nil {
		return false, err
	}
	d.putMem(*m)
	return true, nil
}

func (d *Daemon) categoryNow() time.Time {
	if d.cfg.groupNow != nil {
		return d.cfg.groupNow()
	}
	return time.Now()
}

// processRank orders the process dimension for the terminal-write precedence
// (S1): a terminal transition may only ADVANCE the rank, so exited (from the
// authoritative exit side-file) always wins over lost, lost wins over running, and
// neither can regress a more-terminal state. Two concurrent finalizers (markLost
// vs handleShimExit) thus converge on the highest-rank outcome regardless of the
// order in which they commit.
func processRank(p status.Process) int {
	switch p {
	case status.ProcessExited:
		return 2
	case status.ProcessLost:
		return 1
	default: // running (or unknown)
		return 0
	}
}

// finalizeTerminal atomically transitions a session to a terminal process state
// under writeMu, re-reading the LIVE meta so two concurrent finalizers cannot
// clobber each other (S1). compute derives the target meta from the CURRENT meta;
// the write is applied ONLY if it advances the process rank (exited > lost >
// running), so a late lost can never overwrite an authoritative exited+code and no
// finalizer regresses a more-terminal state. Fires the onMetaSave observer on a
// write (mirrors saveMeta).
func (d *Daemon) finalizeTerminal(id string, compute func(cur persist.Meta) persist.Meta) bool {
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	var cur persist.Meta
	if ok {
		cur = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return true
	}
	next := compute(cur)
	if next.HermesNative {
		next = protectHermesNative(next)
	}
	if processRank(next.Status.Process) <= processRank(cur.Status.Process) {
		d.writeMu.Unlock()
		return true // would not advance the terminal state: refuse (S1)
	}
	next.SchemaVersion = persist.SchemaVersion
	written, err := d.saveMetaLocked(&next)
	d.writeMu.Unlock()
	if err != nil {
		d.logf("finalize: persist terminal meta for %s: %v", id, err)
		return false
	}
	if written && d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(next)
	}
	return true
}

// isDeleted reports whether id has been tombstoned by Delete (F3).
func (d *Daemon) isDeleted(id string) bool {
	d.tombMu.Lock()
	_, ok := d.deleted[id]
	d.tombMu.Unlock()
	return ok
}

// tombstoneID marks id as deleted so no later write recreates its dir or registry
// entry (F3). Delete calls it under d.mu, together with the registry removal.
func (d *Daemon) tombstoneID(id string) {
	d.tombMu.Lock()
	d.deleted[id] = struct{}{}
	d.tombMu.Unlock()
}

// logf appends a line to the daemon log (best-effort). It surfaces reconcile and
// side-file-merge persistence errors that would otherwise be silently dropped,
// rather than letting the served registry diverge from disk unseen (F4).
func (d *Daemon) logf(format string, args ...any) {
	f, err := openDaemonLog(d.cfg.LogPath)
	if err != nil {
		return
	}
	_, _ = fmt.Fprintf(f, "daemon: "+format+"\n", args...)
	_ = f.Close()
}

// sessionDir returns the on-disk directory for a session id.
func (d *Daemon) sessionDir(id string) string {
	return filepath.Join(d.cfg.StateDir, id)
}

// liveCountLocked counts running sessions; caller holds d.mu.
func (d *Daemon) liveCountLocked() int {
	n := 0
	for _, s := range d.sessions {
		if s.meta.Status.Process == status.ProcessRunning {
			n++
		}
	}
	return n
}

// writePIDFile records the daemon's PID and its process-start-time ("PID START")
// for `swarm daemon restart`, so the stop step can verify the pidfile still names
// THIS daemon before signalling it — not a PID-reused stranger (S3, F1).
// Best-effort: if the start-time cannot be read the pidfile is skipped, which makes
// a later restart a safe no-op rather than an unverifiable signal.
func writePIDFile(stateDir string) {
	pid := os.Getpid()
	st, err := processStartTime(pid)
	if err != nil {
		return
	}
	_ = os.WriteFile(filepath.Join(stateDir, pidFileName), []byte(fmt.Sprintf("%d %d\n", pid, st)), 0o600)
}

func removePIDFile(stateDir string) {
	_ = os.Remove(filepath.Join(stateDir, pidFileName))
}

// ClearCLIIdentity invalidates a launch observation when an installer raced it.
func (d *Daemon) ClearCLIIdentity(id string) error {
	d.writeMu.Lock()
	d.mu.Lock()
	sess, ok := d.sessions[id]
	var m persist.Meta
	if ok {
		m = sess.meta
	}
	d.mu.Unlock()
	if !ok {
		d.writeMu.Unlock()
		return fmt.Errorf("daemon: unknown session %q", id)
	}
	m.CLIIdentity = nil
	written, err := d.saveMetaLocked(&m)
	d.writeMu.Unlock()
	if err == nil && written && d.cfg.onMetaSave != nil {
		d.cfg.onMetaSave(m)
	}
	return err
}
