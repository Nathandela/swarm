package protocol

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unicode"

	"github.com/Nathandela/swarm/internal/daemon"
	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/protocol/schema"
	"github.com/Nathandela/swarm/internal/status"
	"github.com/Nathandela/swarm/internal/version"
	"github.com/Nathandela/swarm/internal/wire"
)

// OptionWorktree is the reserved launch-option key through which the worktree
// toggle (LaunchReq.Worktree) reaches the daemon's PreLaunch/PreDelete hooks. The
// daemon LaunchSpec carries no dedicated field, so the boolean travels in Options
// (value "true"); the assembly (skeleton) reads it to gate worktree isolation.
const OptionWorktree = "worktree"

// OptionResumeFrom is the reserved launch-option key through which a resume-as-new-
// session request (Epic 11 / R-2) carries the SOURCE session's namespaced id. Like
// OptionWorktree it travels in Options rather than a dedicated wire field, so the
// frozen protocol schema is unchanged; the assembly (skeleton) resolves it to the
// source's local id, links the new session's meta.ResumedFrom, and composes the
// adapter's resume argv from the source conversation id.
const OptionResumeFrom = "resume_from"

// OptionResumeRelocate explicitly authorizes using LaunchReq.Cwd instead of the
// source's saved checkout on an owner-tier linked resume. It is never inherited.
const OptionResumeRelocate = "resume_relocate"

// OptionResumeConversationID is the owner-tier-only launch-option key used to
// adopt a provider-native conversation that is not already represented by a
// swarm session. It is capability-gated so an older daemon cannot mistake the
// request for a fresh launch.
const OptionResumeConversationID = "resume_conversation_id"

// OptionHandoffFrom is the owner-tier-only launch-option key of the hands-off
// handoff (ADR-010 Amendment 4): it carries the NAMESPACED id of the SOURCE
// session whose conversation the new session is told to go and read. Composition
// -- resolving the source, its conversation identity and its transcript path --
// is the assembly's, because only the daemon holds the resolved agent cwd; the
// protocol layer declares the key, gates it, and forwards it verbatim. Like the
// two resume keys it is capability-gated, so an older daemon cannot mistake the
// request for a fresh launch; UNLIKE them, setting it to "" is an error rather
// than a way of not setting it (ADR-010 Amendment 4 E7 -- see handleLaunch).
const OptionHandoffFrom = "handoff_from"

// remoteForbiddenOptions is the hard-coded, value-aware launch-option denylist for the
// remote tier (R-POL.4): each guarded option key maps to its single forbidden value, so
// the safe default of the same key ("dangerously-skip-permissions"=="false",
// "sandbox"=="workspace-write") is still allowed. Config-free by design (slice 1b adds
// config).
var remoteForbiddenOptions = map[string]string{
	"dangerously-skip-permissions": "true",               // claude adapter full-access (claude.go:193)
	"sandbox":                      "danger-full-access", // codex adapter full-access (codex.go:89)
}

var errWorktreePolicy = errors.New("worktree destination violates remote launch policy")

// daemonLaunchSpec builds the DaemonAPI launch spec from a validated request,
// applying the server-side env allowlist (S-6). Argv composition is the adapter's
// job (Epic 9), so it is left empty here. On the remote tier the client env is DROPPED
// entirely (R-POL.5): it is an unauthenticated channel (LaunchContentHash excludes Env),
// so filtering is not enough — it must not survive at all.
func daemonLaunchSpec(req *LaunchReq, remote bool, operationID string) daemon.LaunchSpec {
	var manager *daemon.ManagerLaunchSpec
	if req.Manager != nil {
		manager = &daemon.ManagerLaunchSpec{NativeCLI: req.Manager.NativeCLI, ConversationID: req.Manager.ConversationID, BridgeSocket: req.Manager.BridgeSocket, AuthFile: req.Manager.AuthFile, RetireOperationID: req.Manager.RetireOperationID}
		if req.Agent == "claude" && req.Env != nil {
			config := ""
			for _, entry := range req.Env {
				if value, ok := strings.CutPrefix(entry, "CLAUDE_CONFIG_DIR="); ok {
					config = value
				}
			}
			manager.ClaudeConfigDir = &config
		}
	}
	var clientEnv, openCodeEnv []string
	var hermesOrigins []string
	if !remote && req.Env != nil {
		// Capture owner configuration origins before the launch allowlist removes
		// them. Nil still requests daemon policy; an explicit empty env stays empty.
		clientEnv = persist.FilterEnv(req.Env)
		if req.Manager != nil {
			clientEnv = daemon.ManagerLaunchEnvironment(req.Agent, req.Env)
		}
		if req.Agent == "hermes" {
			hermesOrigins = daemon.HermesConfigurationEnvironment(req.Env)
		}
		if req.Agent == "opencode" {
			openCodeEnv = make([]string, 0)
			for _, entry := range req.Env {
				key, _, _ := strings.Cut(entry, "=")
				if persist.OpenCodeProfileKey(key) || strings.HasPrefix(key, "OPENCODE_") || key == "SWARM_OPENCODE_UNSUPPORTED_ORIGIN" {
					openCodeEnv = append(openCodeEnv, entry)
				}
			}
		}
	}
	var resumeSource *daemon.ResumeSourceFence
	if req.ResumeSourceInstance != "" {
		resumeSource = &daemon.ResumeSourceFence{Instance: req.ResumeSourceInstance}
	}
	return daemon.LaunchSpec{
		ResumeSource: resumeSource,
		WorkerBridge: req.WorkerBridge, DispatcherProof: req.DispatcherProof,
		Manager:       manager,
		HermesOrigins: hermesOrigins,
		AgentType:     req.Agent,
		Name:          SanitizeName(req.Name), // P2: re-validate the label server-side (E6.6)
		// The launch-time tag takes the SAME sanitization as set_tag's (handleSetTag):
		// a client is never trusted to have sanitized it, and a blank tag is no tag.
		Tag:         strings.TrimSpace(SanitizeName(req.Tag)),
		Cwd:         req.Cwd,
		ClientEnv:   clientEnv,
		OpenCodeEnv: openCodeEnv,
		Cols:        req.Cols,
		Rows:        req.Rows,
		Options:     launchOptions(req),
		// Remote signed launches and capability-gated owner launches carry their
		// operation ID into durable reservation. Legacy owner launches leave it empty.
		OperationID:   operationID,
		InitialPrompt: req.InitialPrompt, // carry through to the Epic 9 adapter (F8)
		// ADR-010 D4: the spawn lineage is carried VERBATIM — the server validates the
		// intent vocabulary and nothing else; the daemon stamps both into meta.
		SpawnedFrom: req.SpawnedFrom,
		SpawnIntent: req.SpawnIntent,
		Supervision: req.Supervision, // ADR-010 Amendment 3 C1: validated vocabulary, carried verbatim
	}
}

// validSpawnIntent reports whether an intent is one the closed ADR-010 D4 vocabulary
// admits. Empty is valid: the overwhelming majority of launches carry no lineage.
func validSpawnIntent(intent string) bool {
	switch intent {
	case "", SpawnIntentHandoff, SpawnIntentDelegate:
		return true
	}
	return false
}

// validSupervision reports whether a supervision mode is one the closed ADR-010
// Amendment 3 C1 vocabulary admits. Empty is valid: only a handoff carries a mode.
func validSupervision(mode string) bool {
	switch mode {
	case "", SupervisionPassive, SupervisionManual, SupervisionNone:
		return true
	}
	return false
}

// SanitizeName re-validates an externally supplied session name (E6.6/P-6): it strips
// control characters and caps the value to maxNameRunes, so a persisted/displayed
// name is always a single line of printable text regardless of what the client
// sent. It is a cosmetic label, so a hostile or over-long value is sanitized rather
// than rejected — the launch never fails over a display field.
func SanitizeName(s string) string {
	s = strings.Map(func(r rune) rune {
		if unicode.IsControl(r) {
			return -1
		}
		return r
	}, s)
	if r := []rune(s); len(r) > maxNameRunes {
		return string(r[:maxNameRunes])
	}
	return s
}

// launchOptions returns the launch options, adding the reserved worktree flag when
// the request opted in. It copies the client map so the injected key never mutates
// the caller's request.
func launchOptions(req *LaunchReq) map[string]string {
	if !req.Worktree {
		return req.Options
	}
	out := make(map[string]string, len(req.Options)+1)
	for k, v := range req.Options {
		out[k] = v
	}
	out[OptionWorktree] = "true"
	return out
}

// Server-side validation caps (E6.6/P-6). Every client-supplied field is
// re-validated against these before it reaches the DaemonAPI, regardless of any
// client check.
const (
	maxDim         = 1000    // cols/rows upper bound (matches the shim's resizeMax)
	maxAgentLen    = 256     // agent-name length cap
	maxNameRunes   = 64      // session-label rune cap (P2); a cosmetic field, so an over-long value is truncated, not rejected
	maxOptionValue = 4 << 10 // per-option value cap (a few KiB; well under the wire cap)
	// eventQueueCap bounds the per-subscriber event queue (S9). It is generous
	// enough to absorb a legitimate status-change burst (e.g. many sessions
	// transitioning at once on a daemon reconnect) without evicting a healthy
	// subscriber, while still far below any flood a genuinely wedged subscriber
	// produces — so a wedged subscriber is still disconnected within a bound.
	eventQueueCap = 256

	// journalSndBuf bounds the kernel send buffer (SO_SNDBUF) of a journal-subscribe
	// connection. Journal events are small, so with a default (large, OS-autotuned)
	// send buffer a subscriber that stops reading can have hundreds of KB of events
	// buffered in the kernel before its writer ever blocks — pinning kernel memory and
	// deferring eviction. A small bound caps per-subscriber kernel memory and makes a
	// wedged subscriber's writer block after a bounded volume, so its queue overflows
	// and the fan-out evicts it (S9/P-3). See handleJournalSubscribe.
	journalSndBuf = 4 << 10

	// snapshotChunkSize is the largest snapshot slice carried in one TSnapshot
	// frame. A grid snapshot can exceed wire.MaxFrame (maxDim=1000 → far over
	// 1 MiB), so the Server chunks it across frames the client reassembles (F2).
	snapshotChunkSize = wire.MaxFrame - 1

	// maxPeekCols/maxPeekRows bound a remote terminal PEEK snapshot to the phone
	// viewport so its single OpTerminalSnapshot control frame -- which since R8 carries
	// the clipped grid TWICE (the legacy Terminal body plus the versioned TerminalView
	// body) -- can never exceed wire.MaxFrame (A7 J). A session grid can be up to maxDim
	// (1000) square, whose sanitized text would JSON-encode well past 1 MiB; WriteFrame
	// rejects such a frame with wire.ErrFrameTooLarge and the peek's write-error arm
	// cancels the render loop, ending the peek (see handleTerminalPeek's emission path --
	// the frame is not silently dropped). The 200x300 bound keeps even the worst case
	// (two bodies of 200x300 runes at up to ~6 escaped bytes each, ~0.7 MiB) under the
	// cap. v1 CLIPS the already-sanitized render to this bound (clipPeek); chunking a
	// peek across frames like the lease snapshot is a future enhancement.
	maxPeekCols = 300
	maxPeekRows = 200
)

// pumpWriteTimeout bounds every controller-facing write (lease, snapshot chunk,
// live frame). A wedged controller's write fails at the deadline, so the pump is
// evicted and supersede/detach always proceed within a bound (F3/S9). It is an
// atomic (nanoseconds) so a test can shorten it without racing the many pump
// goroutines that read it; the zero value means the 5 s default.
var pumpWriteTimeoutNS atomic.Int64

func pumpWriteTimeout() time.Duration {
	if ns := pumpWriteTimeoutNS.Load(); ns > 0 {
		return time.Duration(ns)
	}
	return 5 * time.Second
}

// serverNowNS is the server-clock seam (mirroring pumpWriteTimeoutNS): when nonzero
// it fixes s.now() to that wall-clock instant (unix nanoseconds), so a test can
// freeze/advance the clock to drive control-session lazy expiry deterministically.
// Zero (the default) means the real time.Now().
var serverNowNS atomic.Int64

func (s *Server) now() time.Time {
	if ns := serverNowNS.Load(); ns > 0 {
		return time.Unix(0, ns)
	}
	return time.Now()
}

// maxControlSessionTTL is the server cap on a control-session lifetime (slice A5-b / A7 R7):
// the lifetime is the EARLIEST of the device-signed ExpiresAt, now+maxControlSessionTTL, and
// — when the caller sets one — now+TTLSeconds. The R5 lower-clamp keeps an overflowing
// TTLSeconds from wrapping to a past (immediately-expired) instant.
const maxControlSessionTTL = 30 * time.Minute

// maxCommandValidity caps a device-signed command's ExpiresAt server-side (F5): a command
// signed with a far-future expiry would otherwise stay cryptographically valid indefinitely,
// widening the replay window without bound and outrunning the idempotency GC TTL.
// requireRemoteAuthz rejects any command whose ExpiresAt is beyond now+maxCommandValidity, so
// the replay-validity window is bounded to an hour (the parallel idempotency compaction TTL is
// kept comfortably larger than this).
const maxCommandValidity = 1 * time.Hour

// serverCaps is the maximal capability set the daemon protocol supports; the handshake returns
// the intersection with the client's offer after removing capabilities whose optional backend
// surface is absent. Ordinary remote-tier caps are protocol features and remain advertised; a
// journal op still requires both the negotiated `journal` cap and a JournalBackend.
var serverCaps = []string{
	CapAttach, CapSubscribe,
	CapRemoteGateway, CapJournal, CapJournalSubscribeFrom, CapActivity, CapPolicy, CapPairing,
	CapJournalSourceIdentity,
	CapExternalResume, CapResumeRelocate, CapHandsOffHandoff,
	CapContextGuardSettings,
	CapDeleteWorktreeOverride,
	CapLoginsManage,
	CapSchedule, CapScheduleRunID, CapScheduleWorkspace, CapScheduleHostTime, CapScheduleRoute,
	CapSemanticSend, CapSemanticTarget, CapMessageOrigin, CapOpenCodeObservation, CapNativeRequests, CapOwnerLaunch, CapOwnerBoundResume, CapTeammateWorkerBridge, CapWorkerMail, CapWorkerMailFiles, CapManagerLaunch, CapManagerNativeCLI, CapManagerProvenance, CapManagerInterrupt, CapManagerRetire, CapManagerRetireCancel, CapManagerReplace,
}

// Server is the client-facing protocol endpoint: it accepts client connections on
// a UNIX socket, wraps a DaemonAPI, holds the per-session controller lease (S2),
// and fans daemon status events out to subscribers (S9).
type Server struct {
	d  DaemonAPI
	ln net.Listener

	// endpointID, when non-empty, is the STABLE endpoint id every connection to
	// this server is assigned — the assembled daemon is a single federation
	// endpoint (NewServer sets it to the daemon's persistent identity), so a
	// session's namespaced id is the same for every client and across daemon
	// restarts. Empty (the Serve default) falls back to a per-connection counter.
	endpointID string
	epSeq      atomic.Uint64 // per-connection endpoint-id source (when endpointID == "")

	// remoteTier marks a Server bound on the dedicated remote socket (ServeRemote):
	// every connection is unconditionally remote-origin, so every remote mutating op
	// must carry an operation_id (amendment D.0-A1/A4).
	remoteTier     bool
	completionTier bool

	// composerFallback caches exact outcomes only for legacy/test backends that expose the
	// old bool idempotency seam but not ComposerOperationExecutor. Production coreAPI uses
	// the durable executor; this compatibility cache prevents coded replies degrading during
	// one server lifetime without pretending it survives a process crash.
	composerFallbackMu sync.Mutex
	composerFallback   map[string]composerCachedOutcome

	// composerOpLocks singleflights live requests sharing one operation_id across the
	// whole claim -> send -> terminal-commit transaction. Durable phases handle process
	// death; this bounded in-memory layer closes the live prepared/preflight/commit race.
	composerOpMu    sync.Mutex
	composerOpLocks map[string]*composerOperationLock

	// severGen is a monotonic counter bumped on every severControl (re-audit finding A).
	// take_control captures it BEFORE authorizing and re-checks it AFTER publishing
	// cc.control under ctlMu; if a concurrent sever advanced it, the just-established lease
	// escaped the sever's snapshot (a silent-resume hole `on` would reopen with no fresh
	// take_control), so take_control fails closed. Atomic because the bump (before s.mu in
	// severControl) and the re-check (under ctlMu) cross lock domains.
	severGen atomic.Uint64

	// The Wave R8 terminal control generations (ADR-017 T6), on their OWN plane and their
	// own mutex: a generation is deliberately NOT a controlSession, because the two have
	// different lifetimes, different ceremonies and different authority (OPEN-C4).
	//
	// THEY LIVE ON THE SERVER, NOT ON A CONNECTION, and round 3 is where that stopped being
	// optional: Gateway.ForwardCommand dials a fresh daemon connection per command, so the
	// connection that mints a generation is closed before the first byte is typed. A
	// connection-scoped registry meant every phone input frame in the product answered
	// `stale_generation` with zero bytes at the PTY.
	//
	// termSeverGen is severGen's counterpart on this plane: bumped BEFORE a sever sweeps,
	// re-checked under termMu when a begin publishes, so a generation minted across a sever
	// fails closed rather than escaping it (round-3 minor 7).
	termMu       sync.Mutex
	termGens     map[string]*terminalGeneration
	termSeverGen atomic.Uint64

	// remoteControlledFn is the source of SessionView.RemoteControlled: the assembly
	// registers the REMOTE-tier Server's IsControlled here on the OWNER-tier Server, so
	// an owner's roster row reports when a paired device holds the lease. Unset (no
	// remote listener configured) means no row is ever stamped.
	//
	// An atomic pointer, not a plain field: the setter runs at assembly while the
	// accept loop is already live, and stampView reads it from every serving goroutine.
	remoteControlledFn atomic.Pointer[controlledFunc]
	// supervisionPendingFn is the source of SessionView.SupervisionPending (ADR-010
	// Amendment 3 C5): the assembly registers its supervisor's pending query here.
	// Same shape and same reason for the atomic pointer as remoteControlledFn.
	supervisionPendingFn atomic.Pointer[controlledFunc]
	// remoteActivityFn is the source of SessionView.RemoteActivityAt (conversation surface,
	// Wave G item G.2): WHEN a paired device last delivered a message, already bounded by the
	// daemon's horizon. Same shape and same reason for the atomic pointer as the two above.
	//
	// It is a SECOND source rather than a widening of remoteControlledFn because the two
	// answer different questions: that one gates the supervisor and the roster poller's diff
	// key, this one supplies the words on a row. A lease has no instant, so neither can be
	// derived from the other.
	remoteActivityFn atomic.Pointer[activityFunc]

	// inputGateFn, when set, can refuse a typed message (send_input, supervisor
	// notification) before its first byte -- production wires ContextGuard's
	// effect-window gate (ADR-023 amendment 1). Same atomic-pointer shape as the
	// seams above.
	inputGateFn   atomic.Pointer[inputGateFunc]
	newTurnGateFn atomic.Pointer[inputGateFunc]
	// directInputObserverFn is the assembly-owned, durable pre-write marker. It is
	// invoked under a session's attachMu -> inMu immediately before the first
	// SessionStream.Input attempt, on both one-shot and attached raw input paths.
	directInputObserverFn atomic.Pointer[directInputObserverFunc]

	mu     sync.Mutex
	conns  map[*clientConn]struct{}
	leases map[string]*sessionLease // keyed by local session id
	closed bool

	subMu sync.Mutex
	subs  map[*clientConn]struct{}

	jsubMu sync.Mutex
	jsubs  map[*clientConn]struct{} // legacy journal subscribers (global fan-out)
	jdsubs map[*clientConn]struct{} // direct atomic journal subscribers

	stop chan struct{}
	wg   sync.WaitGroup
}

// sessionLease is the per-session controller lease. genCounter is monotonic for
// the Server's lifetime and never resets; stream is the single upstream pipe held
// while a controller is attached (ADR-002/L3).
type sessionLease struct {
	genCounter uint64
	stream     SessionStream
	controller *clientConn
	pumpStop   chan struct{}
	pumpDone   chan struct{}

	// inMu serializes the generation-check-and-send in forwardInput/forwardResize
	// with the supersede that invalidates the lease, so a keystroke validated at
	// generation N can never reach the shim once a supersede to N+1 has begun
	// (F5/S2). It is a per-lease lock, so no shim I/O is ever done under s.mu.
	inMu sync.Mutex

	// attachMu serializes the whole attach operation per session (claim -> tear
	// down prior -> close old shim conn -> open fresh conn -> start pump). It closes
	// the publication race (pump channels are published only with a started pump)
	// and enforces close-old-before-open-new for the one-connection shim.
	attachMu sync.Mutex
}

// Serve binds the client socket and starts accepting connections and fanning out
// daemon events. The caller closes it with Close.
func Serve(d DaemonAPI, socketPath string) (*Server, error) {
	ln, err := net.Listen("unix", socketPath)
	if err != nil {
		return nil, err
	}
	s := newServer(d)
	s.ln = ln
	s.startWorkers()
	s.wg.Add(1)
	go s.acceptLoop(nil)
	return s, nil
}

// NewServer builds a Server that does NOT own a listener: the caller accepts
// connections elsewhere and feeds it the CLIENT ones via ServeConn. This is the
// Epic 8 assembly seam — the daemon owns the singleton socket and demuxes hook
// posts from client connections, so only the client connections reach the Server.
// It still fans daemon events out to subscribers. Close it with Close.
//
// endpointID is the stable id every connection is assigned (the assembled daemon
// is one federation endpoint), so a session's namespaced id is identical for every
// client and stable across restarts. An empty endpointID falls back to the
// per-connection counter (the Serve default).
func NewServer(d DaemonAPI, endpointID string) *Server {
	s := newServer(d)
	s.endpointID = endpointID
	s.startWorkers()
	return s
}

// newServer allocates without publishing workers. Each constructor configures
// its listener, endpoint and tier before calling startWorkers exactly once.
func newServer(d DaemonAPI) *Server {
	s := &Server{
		d:                d,
		conns:            make(map[*clientConn]struct{}),
		leases:           make(map[string]*sessionLease),
		subs:             make(map[*clientConn]struct{}),
		jsubs:            make(map[*clientConn]struct{}),
		jdsubs:           make(map[*clientConn]struct{}),
		composerFallback: make(map[string]composerCachedOutcome),
		composerOpLocks:  make(map[string]*composerOperationLock),
		stop:             make(chan struct{}),
	}
	if observer, ok := d.(DirectInputObserver); ok {
		s.SetDirectInputObserver(observer.ObserveDirectInput)
	}
	return s
}

func (s *Server) startWorkers() {
	s.wg.Add(1)
	go s.fanoutLoop()
	// ADR-017 T6-c: expire idle terminal control generations on the SERVER's clock. It is
	// started here rather than beside the listener because NewServer (the assembled daemon's
	// seam) never runs Serve, and a generation that expires only under Serve would be a
	// generation that never expires in the shipped binary.
	s.wg.Add(1)
	go s.terminalSweepLoop()
	// When the backend exposes a journal, drain its single source and fan journal
	// events out to journal subscribers (reusing the bounded-queue evict discipline).
	if jb, ok := s.d.(JournalBackend); ok {
		source, cancel := jb.JournalSubscribe()
		s.wg.Add(1)
		go s.journalFanoutLoop(jb, source, cancel)
	}
}

// ServeConn serves one already-accepted client connection to completion. It is
// the per-connection half of the accept loop, exposed for a caller that owns the
// socket (the daemon) and hands the Server only the client connections it demuxed.
// It blocks until the connection ends, so the caller runs it in its own goroutine.
func (s *Server) ServeConn(conn net.Conn) {
	cc := s.registerConn(conn)
	if cc == nil {
		return
	}
	cc.serve() // blocks; its defer calls wg.Done
}

// Close stops serving, disconnects every client, and releases the socket.
func (s *Server) Close() error {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return nil
	}
	s.closed = true
	close(s.stop)
	conns := make([]*clientConn, 0, len(s.conns))
	for cc := range s.conns {
		conns = append(conns, cc)
	}
	s.mu.Unlock()

	if s.ln != nil {
		_ = s.ln.Close() // NewServer has no listener; the daemon owns the socket
	}
	for _, cc := range conns {
		cc.close()
	}
	s.wg.Wait()
	// If the DaemonAPI runs a background event source (FromDaemon's roster
	// poller), stop it so no goroutine is left behind.
	if es, ok := s.d.(interface{ stopEvents() }); ok {
		es.stopEvents()
	}
	return nil
}

func (s *Server) acceptLoop(ready <-chan struct{}) {
	defer s.wg.Done()
	if ready != nil {
		select {
		case <-ready:
		case <-s.stop:
			return
		}
	}
	for {
		conn, err := s.ln.Accept()
		if err != nil {
			return // listener closed
		}
		cc := s.registerConn(conn)
		if cc == nil {
			return // server closed while accepting
		}
		go cc.serve()
	}
}

// registerConn tracks an accepted connection and reserves its wg slot, returning
// its clientConn (or nil, having closed the connection, if the server is closing).
// The caller runs cc.serve(), which calls wg.Done when the connection ends.
func (s *Server) registerConn(conn net.Conn) *clientConn {
	cc := &clientConn{srv: s, conn: conn, done: make(chan struct{})}
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		_ = conn.Close()
		return nil
	}
	s.conns[cc] = struct{}{}
	s.mu.Unlock()
	s.wg.Add(1)
	return cc
}

// fanoutLoop drains the single daemon event source and distributes each status
// change to every subscriber via its bounded queue; a wedged subscriber is
// disconnected, never allowed to block the loop (S9, L1).
func (s *Server) fanoutLoop() {
	defer s.wg.Done()
	events := s.d.Events()
	for {
		select {
		case <-s.stop:
			return
		case m, ok := <-events:
			if !ok {
				return
			}
			s.distribute(m)
		}
	}
}

// distribute fans one status change out to every subscriber. Production
// always assigns every connection the SAME stable endpoint id (skeleton's
// NewServer(d.api, epID) assembly), so every subscriber's OpEvent Control is
// byte-identical within each negotiated view: at most two encodings are shared
// across subscriber queues (with and without owner native observations).
// Only the per-connection ep-<seq> fallback (Serve, or
// NewServer(d, "")) still marshals individually, since each connection's
// endpoint id — and therefore its namespaced session id — differs there.
func (s *Server) distribute(m persist.Meta) {
	hidden, successor := s.projectEvent(&m)
	group := status.Derive(m.Status)
	// Sampled ONCE per event, not per subscriber: the controller lease is a property
	// of the session, so every subscriber's row must agree, and the shared-marshal
	// fast path below depends on the two branches stamping the same value.
	controlled := s.remoteControlled(m.ID)
	pending := s.supervisionPending(m.ID)
	sentAt := s.remoteActivityAt(m.ID)

	var shared, sharedNative []byte
	if s.endpointID != "" {
		view := stampSuperseded(s.stampView(s.endpointID, m, group, controlled, pending, sentAt), hidden, successor)
		if view.OpenCode != nil {
			sharedNative, _ = EncodeControl(Control{Op: OpEvent, EndpointID: s.endpointID, Session: view})
			view.OpenCode = nil
		}
		shared, _ = EncodeControl(Control{Op: OpEvent, EndpointID: s.endpointID, Session: view})
	}

	s.subMu.Lock()
	var dead []*clientConn
	for sc := range s.subs {
		body := shared
		if sc.hasCap(CapOpenCodeObservation) && sharedNative != nil {
			body = sharedNative
		}
		if body == nil {
			view := stampSuperseded(s.stampView(sc.endpointID, m, group, controlled, pending, sentAt), hidden, successor)
			if !sc.hasCap(CapOpenCodeObservation) {
				view.OpenCode = nil
			}
			body, _ = EncodeControl(Control{Op: OpEvent, EndpointID: sc.endpointID, Session: view})
			if body == nil {
				continue // Control marshaling cannot fail in practice; skip defensively
			}
		}
		select {
		case sc.eventQ <- body:
		default:
			dead = append(dead, sc)
		}
	}
	for _, sc := range dead {
		delete(s.subs, sc)
	}
	s.subMu.Unlock()
	for _, sc := range dead {
		sc.close() // wedged subscriber: disconnect within a bound (S9/P-3)
	}
}

// journalFanoutLoop drains one JournalBackend source at a time and distributes each
// record to every legacy journal subscriber via its bounded queue. A backend source
// closes when its own bounded queue overflows; that is a gap boundary, so every client
// on the old source is disconnected for cursor replay and the server immediately
// registers a fresh source for future connections. The loop owns each cancel func so
// Close cannot race a replacement subscription and leak it.
func (s *Server) journalFanoutLoop(jb JournalBackend, source <-chan JournalRecord, cancel func()) {
	defer s.wg.Done()
	for {
		select {
		case <-s.stop:
			cancel()
			return
		case rec, ok := <-source:
			if !ok {
				cancel()
				s.severLegacyJournalSubscribers()
				select {
				case <-s.stop:
					return
				default:
				}
				source, cancel = jb.JournalSubscribe()
				continue
			}
			s.distributeJournal(rec)
		}
	}
}

func (s *Server) distributeJournal(rec JournalRecord) {
	// C2a: stop streaming journal events while remote control is disabled — a phone that
	// subscribed before `off` must stop receiving session lifecycle events on the next event
	// (the subscribe-time gate blocks NEW subscriptions; this blanks the live stream). Cheap
	// (one switch read per record, not per subscriber). REMOTE-TIER ONLY (finding B): the owner
	// Server shares the same KillSwitch-implementing coreAPI, so gating unconditionally would
	// wrongly blank the OWNER-tier journal too; the kill switch gates the remote tier alone.
	if s.remoteTier && s.remoteControlDisabled() {
		return
	}
	s.jsubMu.Lock()
	var dead []*clientConn
	for sc := range s.jsubs {
		// Encode HERE (in the fan-out), not in the writer, so one encoding is shared
		// across subscribers and the fan-out never blocks on a slow writer.
		body, err := EncodeControl(Control{Op: OpJournalEvent, EndpointID: sc.endpointID, Cursor: rec.Cursor, Journal: legacyJournalRecords([]JournalRecord{rec})})
		if err != nil {
			continue
		}
		select {
		case sc.jEventQ <- body:
		default:
			// Full queue: the subscriber is not draining its socket (its writer is
			// blocked on a full kernel buffer while eventQueueCap events backed up).
			// Evict it here, within the bound (S9/P-3), so a wedged subscriber never
			// grows the queue unboundedly nor blocks the fan-out. A draining subscriber
			// keeps its queue below the cap and is never evicted (mirrors distribute).
			dead = append(dead, sc)
		}
	}
	for _, sc := range dead {
		delete(s.jsubs, sc)
	}
	s.jsubMu.Unlock()
	for _, sc := range dead {
		sc.close()
	}
}

func (s *Server) removeConn(cc *clientConn) {
	s.mu.Lock()
	delete(s.conns, cc)
	s.mu.Unlock()
	s.subMu.Lock()
	delete(s.subs, cc)
	s.subMu.Unlock()
	s.jsubMu.Lock()
	delete(s.jsubs, cc)
	delete(s.jdsubs, cc)
	s.jsubMu.Unlock()
}

// IsControlled reports whether local currently has a controller lease — attached
// or mid-attach (controller is set at claim, before the pump is installed, and
// cleared on detach/eviction/release). The daemon's grid tap consults it to SKIP a
// controlled session, so a tap attach never steals a live controller's stream
// under concurrent shim serving (R1.3.7); this preserves exactly today's heuristic
// blindness while a session is attached.
func (s *Server) IsControlled(local string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()
	ls := s.leases[local]
	return ls != nil && ls.controller != nil
}

// controlledFunc reports whether a session (by LOCAL id) currently has a controller
// lease. Named so the setter can hand it to an atomic.Pointer.
type controlledFunc func(local string) bool

// SetRemoteControlledFunc registers the source of SessionView.RemoteControlled.
// Production wires the remote-tier Server's IsControlled onto the owner-tier Server
// (skeleton.serve), so an owner's roster shows which sessions a paired device is
// driving. nil clears it; unset, no row is ever stamped.
func (s *Server) SetRemoteControlledFunc(fn func(local string) bool) {
	if fn == nil {
		s.remoteControlledFn.Store(nil)
		return
	}
	f := controlledFunc(fn)
	s.remoteControlledFn.Store(&f)
}

// remoteControlled answers the registered source, false when none is registered.
func (s *Server) remoteControlled(local string) bool {
	if p := s.remoteControlledFn.Load(); p != nil {
		return (*p)(local)
	}
	return false
}

// activityFunc reports WHEN a session (by LOCAL id) last received a remote message, or the
// zero time when none is in the daemon's window. Named so the setter can hand it to an
// atomic.Pointer.
type activityFunc func(local string) time.Time

type inputGateFunc func(local string) error

type directInputObserverFunc func(local string, class DirectInputClass) error

// SetRemoteActivityFunc registers the source of SessionView.RemoteActivityAt. Production
// wires the assembly's own horizon-bounded read (skeleton.serve), so an owner's roster can
// say when a phone last sent rather than merely that one did. nil clears it; unset, no row is
// ever stamped.
func (s *Server) SetRemoteActivityFunc(fn func(local string) time.Time) {
	if fn == nil {
		s.remoteActivityFn.Store(nil)
		return
	}
	f := activityFunc(fn)
	s.remoteActivityFn.Store(&f)
}

// remoteActivityAt answers the registered source, the zero time when none is registered.
func (s *Server) remoteActivityAt(local string) time.Time {
	if p := s.remoteActivityFn.Load(); p != nil {
		return (*p)(local)
	}
	return time.Time{}
}

// SetSupervisionPendingFunc registers the source of SessionView.SupervisionPending
// (ADR-010 Amendment 3 C5). Production wires the assembly supervisor's pending query
// here, so a child's roster row shows that an attention event awaits its source. nil
// clears it; unset, no row is ever stamped.
func (s *Server) SetSupervisionPendingFunc(fn func(local string) bool) {
	if fn == nil {
		s.supervisionPendingFn.Store(nil)
		return
	}
	f := controlledFunc(fn)
	s.supervisionPendingFn.Store(&f)
}

// supervisionPending answers the registered source, false when none is registered.
func (s *Server) supervisionPending(local string) bool {
	if p := s.supervisionPendingFn.Load(); p != nil {
		return (*p)(local)
	}
	return false
}

// attach installs cc as the controller of local at a new, higher generation (S2),
// superseding any prior controller. Rather than splice a fresh snapshot into a
// reused stream, a supersede RE-ATTACHES: it tears down the prior controller,
// CLOSES the old upstream shim connection, and opens a FRESH one. The shim serves
// one connection at a time and delivers snapshot-then-frames atomically (Epic 4,
// S10) — so the new controller always sees the CURRENT grid with no daemon-side
// splice (F1). A fresh-attach failure is a HARD error: the supersede fails cleanly
// and never shows a stale screen.
//
// The whole attach is serialized per session by attachMu: this closes the
// publication race (the controller + pump channels are published ONLY once a real
// pump is started, so a concurrent supersede/detach never waits on a not-yet-
// started pump) and guarantees the close-old-before-open-new ordering the shim
// needs. A supersede's own blocking is bounded by the shim dial; it never waits on
// a wedged pump (evicted here within the pump's write bound).
func (s *Server) attach(cc *clientConn, local string) error {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return fmt.Errorf("protocol: server closed")
	}
	ls := s.leases[local]
	if ls == nil {
		ls = &sessionLease{}
		s.leases[local] = ls
	}
	s.mu.Unlock()

	ls.attachMu.Lock()
	defer ls.attachMu.Unlock()
	// Auth recycling publishes its gate before waiting for this same attachMu.
	// An attach that was already inside completes before recycle's final safety
	// check; one that waited behind a successful recycle refuses before claiming
	// a controller or opening the dying shim's stream.
	if err := s.inputGate(local); err != nil {
		return err
	}

	// Phase 1 — claim the lease at a NEW generation and capture the prior state.
	// inMu serializes the generation bump with in-flight input (F5); lock order is
	// always attachMu -> inMu -> s.mu. The controller is published with a nil
	// stream/pump until Phase 4 installs a real pump, so stale/own input is dropped
	// (stream == nil) meanwhile.
	ls.inMu.Lock()
	s.mu.Lock()
	if s.closed || s.leases[local] != ls {
		s.mu.Unlock()
		ls.inMu.Unlock()
		return fmt.Errorf("protocol: session %q no longer attachable", local)
	}
	prev := ls.controller
	prevStop, prevDone := ls.pumpStop, ls.pumpDone
	oldStream := ls.stream
	ls.genCounter++
	myGen := ls.genCounter
	ls.controller = cc
	ls.stream = nil
	ls.pumpStop = nil
	ls.pumpDone = nil
	s.mu.Unlock()
	ls.inMu.Unlock()

	cc.setAttach(local, myGen)

	// Phase 2 — tear down the prior controller and FREE its shim connection so the
	// fresh attach below can be served (the shim handles one connection at a time).
	if prev != nil {
		if prevStop != nil {
			close(prevStop)
			<-prevDone
		}
		if prev != cc { // self re-attach must not clear its own new claim
			prev.sendDetach(local)
			prev.clearAttach(local)
		}
	}
	if oldStream != nil {
		_ = oldStream.Close()
	}

	// Phase 3 — open a FRESH upstream stream: its snapshot is the shim's CURRENT
	// grid, atomic with its first live frame (S10). A failure is a HARD error (F1).
	newStream, aerr := s.d.Attach(local)
	if aerr != nil {
		s.abandonClaim(cc, local, myGen)
		return aerr
	}
	snap := newStream.Snapshot()

	// Phase 4 — install the fresh stream + pump IF still the current controller.
	// Publishing the pump channels together with the started pump keeps done always
	// closable, so no supersede/detach ever waits on a dangling pumpDone (F2).
	ls.inMu.Lock()
	s.mu.Lock()
	if s.closed || s.leases[local] != ls || ls.controller != cc || ls.genCounter != myGen {
		s.mu.Unlock()
		ls.inMu.Unlock()
		_ = newStream.Close() // superseded/released while opening: a newer attach owns it
		return nil
	}
	stop := make(chan struct{})
	done := make(chan struct{})
	ls.stream = newStream
	ls.pumpStop = stop
	ls.pumpDone = done
	s.wg.Add(1)
	go s.pump(cc, local, newStream, myGen, snap, stop, done)
	s.mu.Unlock()
	ls.inMu.Unlock()
	return nil
}

// abandonClaim clears a lease claim whose fresh-stream open failed, if this
// connection still holds it (no stream/pump were installed for it).
func (s *Server) abandonClaim(cc *clientConn, local string, gen uint64) {
	s.mu.Lock()
	if ls := s.leases[local]; ls != nil && ls.controller == cc && ls.genCounter == gen {
		ls.controller = nil
	}
	s.mu.Unlock()
	cc.clearAttach(local)
}

// pump writes one controller's lease grant + snapshot (S10), then streams its live
// output frames until superseded/detached (stop) or the upstream ends. The lease +
// snapshot chunks share a single TOTAL write deadline and the loop checks stop
// BETWEEN chunks, so a supersede/detach during a slow snapshot send is never
// blocked; each live frame gets its own write deadline. A wedged controller is
// evicted within a bound and never blocks supersede/detach (F3).
func (s *Server) pump(cc *clientConn, local string, stream SessionStream, gen uint64, snap []byte, stop, done chan struct{}) {
	defer s.wg.Done()
	defer close(done)

	// A REMOTE-tier controller (the phone, via take_control) gets OpLease + input acks
	// ONLY: its terminal view is the sealed daemon-rendered snapshot stream (Slices
	// C/D/E/F2), so raw output is suppressed — SnapshotLen 0, no TSnapshot chunks, no
	// live TDataOut. Frames are STILL drained below so end-of-session and lease
	// lifecycle are unchanged. The LOCAL (owner) tier path is byte-identical (A7/F3).
	suppress := s.remoteTier
	snapLen := len(snap)
	if suppress {
		snapLen = 0
	}
	// Lease grant carrying the snapshot's total length (for chunk reassembly),
	// then the snapshot chunk frames, BEFORE any live frame (S10/F2).
	body, err := EncodeControl(Control{
		Op:          OpLease,
		EndpointID:  cc.endpointID,
		SessionID:   NamespacedID(cc.endpointID, local),
		Generation:  gen,
		SnapshotLen: snapLen,
	})
	if err != nil {
		s.evictPump(cc, local)
		return
	}
	deadline := time.Now().Add(pumpWriteTimeout()) // TOTAL bound for lease + all chunks
	select {
	case <-stop:
		return
	default:
	}
	if werr := cc.writeFrameBy(wire.TControl, body, deadline); werr != nil {
		s.evictPump(cc, local)
		return
	}
	if !suppress {
		for off := 0; off < len(snap); off += snapshotChunkSize {
			select {
			case <-stop:
				return // supersede/detach during the snapshot send: stop promptly, don't evict
			default:
			}
			end := off + snapshotChunkSize
			if end > len(snap) {
				end = len(snap)
			}
			if werr := cc.writeFrameBy(wire.TSnapshot, snap[off:end], deadline); werr != nil {
				s.evictPump(cc, local)
				return
			}
		}
	}

	frames := stream.Frames()
	for {
		select {
		case <-stop:
			return
		case data, ok := <-frames:
			if !ok {
				s.releaseFromPump(cc, local, true)
				return
			}
			if suppress {
				continue // remote tier: drain the frame (end detection intact) but send no raw output
			}
			if werr := cc.writeFrameDeadline(wire.TDataOut, data); werr != nil {
				s.evictPump(cc, local) // wedged/gone controller: evict within a bound (F3)
				return
			}
		}
	}
}

// releaseFromPump releases cc's lease from within its exiting pump: it clears the
// controller and closes the single upstream stream (1->0), optionally telling the
// client its Frames() is closing. It never touches the pump lifecycle channels
// (the pump is already exiting).
func (s *Server) releaseFromPump(cc *clientConn, local string, notify bool) {
	s.mu.Lock()
	ls := s.leases[local]
	if ls == nil || ls.controller != cc {
		s.mu.Unlock()
		return
	}
	stream := ls.stream
	ls.controller = nil
	ls.stream = nil
	ls.pumpStop = nil
	ls.pumpDone = nil
	s.mu.Unlock()
	if stream != nil {
		_ = stream.Close()
	}
	if notify {
		cc.sendDetach(local)
	}
	cc.clearAttach(local)
}

// evictPump releases the lease when a controller-facing write fails (wedged or
// gone): it releases like an upstream end but skips the best-effort detach notice
// (the socket is already broken) and disconnects the controller, so a wedged
// client can never hold the lease or block supersede/detach (F3/S9).
func (s *Server) evictPump(cc *clientConn, local string) {
	s.releaseFromPump(cc, local, false)
	cc.close()
}

// releaseLease releases cc's lease on local (self-detach or client EOF): it stops
// the pump and closes the fresh upstream stream (1->0, L3). When matchGen is set
// the detach's gen MUST equal the current lease generation, so a delayed
// old-generation detach cannot release the current lease (F11); the EOF path uses
// matchGen=false to release whatever this connection holds. notify sends the
// client an OpDetach so its Frames() closes on an orderly detach.
func (s *Server) releaseLease(cc *clientConn, local string, gen uint64, matchGen, notify bool) {
	s.mu.Lock()
	ls := s.leases[local]
	if ls == nil || ls.controller != cc || (matchGen && ls.genCounter != gen) {
		s.mu.Unlock()
		return
	}
	stop, done := ls.pumpStop, ls.pumpDone
	stream := ls.stream
	ls.controller = nil
	ls.stream = nil
	ls.pumpStop = nil
	ls.pumpDone = nil
	s.mu.Unlock()

	if stop != nil {
		close(stop)
		<-done
	}
	if stream != nil {
		_ = stream.Close()
	}
	if notify {
		cc.sendDetach(local)
	}
	cc.clearAttach(local)
}

// dropLease releases and removes a deleted session's lease so s.leases stays
// bounded over the Server's lifetime (F13). Any controller (this connection or
// another) is stopped, its stream closed, and it is notified.
func (s *Server) dropLease(local string) {
	s.mu.Lock()
	ls := s.leases[local]
	if ls == nil {
		s.mu.Unlock()
		return
	}
	delete(s.leases, local)
	controller := ls.controller
	stop, done := ls.pumpStop, ls.pumpDone
	stream := ls.stream
	ls.controller = nil
	ls.stream = nil
	ls.pumpStop = nil
	ls.pumpDone = nil
	s.mu.Unlock()

	if stop != nil {
		close(stop)
		<-done
	}
	if stream != nil {
		_ = stream.Close()
	}
	if controller != nil {
		controller.sendDetach(local)
		controller.clearAttach(local)
	}
}

// forwardInput forwards a controller's input only under the current lease
// generation; a stale (superseded) connection's input is dropped server-side (S2).
// The generation check and the shim write are serialized against supersede by the
// per-lease input lock, so a keystroke validated at generation N never reaches the
// shim after a supersede to N+1 (F5); s.mu is never held across the shim I/O.
func (s *Server) forwardInput(cc *clientConn, local string, gen uint64, p []byte) {
	if len(p) == 0 {
		return
	}
	s.mu.Lock()
	ls := s.leases[local]
	s.mu.Unlock()
	if ls == nil {
		return
	}
	ls.attachMu.Lock()
	defer ls.attachMu.Unlock()
	ls.inMu.Lock()
	defer ls.inMu.Unlock()
	s.mu.Lock()
	valid := s.leases[local] == ls && ls.controller == cc && ls.genCounter == gen
	stream := ls.stream
	s.mu.Unlock()
	if !valid || stream == nil {
		return
	}
	// Recheck the assembly gate under the exact write locks. A recycler can
	// publish its embargo after handleDataIn's remote authority check while this
	// frame waits behind another writer; that stale frame must not cross it.
	if err := s.inputGate(local); err != nil {
		return
	}
	if err := s.observeDirectInput(local, DirectInputDraft); err != nil {
		return // raw input is fire-and-forget; marker failure drops before bytes
	}
	if err := stream.Input(p); err == nil && rawDirectInputSubmits(p) {
		// Same two-phase rule as send_input: only an exact CR whose Input call
		// returned success advances Draft to Submitted. Update failure leaves the
		// safer Draft marker and raw input has no reply channel.
		_ = s.observeDirectInput(local, DirectInputSubmitted)
	}
}

// forwardResize forwards a resize only under the current lease generation and
// within the accepted dimension range; stale or out-of-range resizes are dropped
// (S2/P-5/P-6). Like forwardInput it serializes the generation check + shim write
// against supersede via the per-lease input lock (F5).
func (s *Server) forwardResize(cc *clientConn, local string, gen uint64, cols, rows int) {
	if cols < 1 || cols > maxDim || rows < 1 || rows > maxDim {
		return
	}
	s.mu.Lock()
	ls := s.leases[local]
	s.mu.Unlock()
	if ls == nil {
		return
	}
	ls.inMu.Lock()
	defer ls.inMu.Unlock()
	s.mu.Lock()
	valid := s.leases[local] == ls && ls.controller == cc && ls.genCounter == gen
	stream := ls.stream
	s.mu.Unlock()
	if !valid || stream == nil {
		return
	}
	_ = stream.Resize(cols, rows)
}

// ---------------------------------------------------------------------------
// clientConn — one client connection's server-side state.
// ---------------------------------------------------------------------------

type clientConn struct {
	srv        *clientSrv
	conn       net.Conn
	endpointID string
	caps       []string
	helloed    bool

	// opID is the operation_id of the control CURRENTLY being handled, echoed onto the
	// reply by replyOK/replyError/replyErrorCode (PB-SYNC-7 reply correlation). Without
	// it a phone with two ops in flight cannot tell which reply -- or which REFUSAL --
	// answers which op, so PB-SYNC-2's repair, PB-STATE-1's outcome persistence and
	// PB-INPUT-4's retry all lose their attribution at the source.
	//
	// Owned solely by the serve goroutine: serve reads controls sequentially and
	// handleControl runs to completion before the next is read, so it needs no lock (the
	// same discipline as helloed/caps). Background writers (eventWriter, journalWriter,
	// the peek and pairing goroutines) use writeControl directly and never these helpers.
	opID string
	// launch is the request of the launch control being handled, nil for any other op;
	// logRefusal names it. Owned by the serve goroutine like opID.
	launch *LaunchReq

	writeMu sync.Mutex

	// subscription. eventQ carries pre-encoded TControl bodies (R3.3.1): the
	// marshal happens in distribute(), once per event (shared across
	// subscribers when they share one endpoint id), not per subscriber here.
	subOnce sync.Once
	eventQ  chan []byte

	// journal subscription (separate bounded queue + writer, same evict discipline).
	// The queue carries PRE-ENCODED frame bodies: encoding happens in the fan-out
	// goroutine, not the writer, so the fan-out and writer run at balanced speeds and
	// a draining subscriber's writer keeps its queue below the cap (only a wedged one
	// overflows).
	jSubOnce      sync.Once
	jEventQ       chan []byte
	jDirectMu     sync.Mutex
	jDirectCancel func()

	// controller state (this conn as the controller of attSession)
	attMu      sync.Mutex
	attSession string
	attGen     uint64

	// pairing state: at most one owner-tier pairing in flight per connection
	// (handlePairStart). pair is guarded by pairMu; handlePairConfirm routes the
	// SAS-gate decision through it.
	pairMu sync.Mutex
	pair   *pairSession

	// remote-control lease state (slice A5-a): the session this connection took
	// control of via take_control and the lease generation attach assigned it.
	// Guarded by ctlMu, mirroring pairMu/pair. A5-b adds input forwarding under this
	// lease and A5-c binds a single-use gate token; both extend controlSession then.
	ctlMu   sync.Mutex
	control *controlSession

	// remote terminal peek (A7 F2): peekCancel cancels this connection's single in-flight
	// terminal_subscribe render goroutine. A second terminal_subscribe cancels the first
	// (mirrors handleAttach's one-lease-per-conn), so one connection never runs two peeks.
	// peekGen distinguishes the CURRENT peek from a superseded one: when a render goroutine
	// returns it only signals the gateway / clears the cancel if it is still the current peek
	// (peekGen unchanged), so a newer peek that took over the conn is never disturbed.
	peekMu     sync.Mutex
	peekCancel context.CancelFunc
	peekGen    uint64

	closeOnce sync.Once
	done      chan struct{}
}

// controlSession records an established take_control lease: the target local session
// id, the lease generation s.attach assigned (published via setAttach), the server-clock
// instant at which the session lazily expires (slice A5-b), and the AUTHENTICATED device
// id that established it (C1). Its fields are set once at establishment and never mutated,
// so the input gate can capture the struct under ctlMu and read them after releasing the
// lock. Slice A5-c adds the gate token; C1 adds deviceID so controlGateOpen can drop a
// keystroke once the establishing device is revoked (per-keystroke sever).
type controlSession struct {
	target   string
	leaseGen uint64
	expiry   time.Time
	deviceID string // the authenticated c.DeviceID that took control (C1 revoke sever)
}

// clientSrv is the subset of *Server a clientConn needs; it is *Server. (Named to
// keep the field concise.)
type clientSrv = Server

func (cc *clientConn) serve() {
	defer cc.srv.wg.Done()
	defer cc.cleanup()
	for {
		typ, payload, err := wire.ReadFrame(cc.conn)
		if err != nil {
			return
		}
		switch typ {
		case wire.TControl:
			ctrl, derr := DecodeControl(payload)
			if derr != nil {
				cc.opID = "" // an undecodable request names no op; never echo the PREVIOUS one
				cc.replyError("malformed control payload")
				continue
			}
			cc.handleControl(ctrl)
		case wire.TDataIn:
			if !cc.srv.completionTier {
				cc.handleDataIn(payload)
			}
		default:
			// TDataOut/TSnapshot are server->client only; ignore from a client.
		}
	}
}

func (cc *clientConn) handleControl(c Control) {
	// Every reply to THIS control -- success or refusal, from any handler -- echoes the
	// request's operation_id (see clientConn.opID).
	cc.opID = c.OperationID
	cc.launch = nil
	if c.Op == OpLaunch {
		cc.launch = c.Launch
	}
	if c.Op == OpHello {
		cc.handleHello(c)
		return
	}
	if !cc.helloed {
		cc.replyError("handshake required: send hello first")
		return
	}
	// F-1: every post-hello message must carry this connection's endpoint id.
	if c.EndpointID != cc.endpointID {
		cc.replyError("foreign endpoint id")
		return
	}
	if cc.srv.completionTier && c.Op != OpScheduleComplete {
		cc.replyErrorCode("only scheduled worker completion is available on this socket", CodeNotAuthorized)
		return
	}
	switch c.Op {
	case OpList:
		cc.handleList()
	case OpLaunch:
		cc.handleLaunch(c)
	case OpKill:
		cc.handleKill(c)
	case OpDelete:
		cc.handleDelete(c)
	case OpRename:
		cc.handleRename(c)
	case OpSetTag:
		cc.handleSetTag(c)
	case OpAttach:
		cc.handleAttach(c)
	case OpDetach:
		cc.handleDetach(c)
	case OpResize:
		cc.handleResize(c)
	case OpSubscribe:
		cc.handleSubscribe()
	case OpJournalRead:
		cc.handleJournalRead(c)
	case OpJournalSubscribe:
		cc.handleJournalSubscribe()
	case OpJournalSubscribeFrom:
		cc.handleJournalSubscribeFrom(c)
	case OpTerminalSubscribe:
		cc.handleTerminalSubscribe(c)
	case OpSendInput:
		cc.handleSendInput(c)
	case OpDeviceList:
		cc.handleDeviceList()
	case OpPolicyQuery:
		cc.handlePolicyQuery()
	case OpDeviceRevoke:
		cc.handleDeviceRevoke(c)
	case OpDeviceRegrant:
		cc.handleDeviceRegrant(c)
	case OpRemoteSetControl:
		cc.handleRemoteSetControl(c)
	case OpContextGuardGet:
		cc.handleContextGuardGet()
	case OpContextGuardSet:
		cc.handleContextGuardSet(c)
	case OpLoginsManage:
		cc.handleLogins(c)
	case OpTakeControl:
		cc.handleTakeControl(c)
	case OpTakeControlEnd:
		cc.handleTakeControlEnd(c)
	case OpPushPrefs:
		cc.handlePushPrefs(c)
	case OpApprove:
		cc.handleApprove(c)
	case OpSessionLaunch:
		// The REAL Wave R5 handler. Names no session instance yet (it creates one): the
		// authz subject is pinned to OperationSessionSentinel UNCONDITIONALLY inside the
		// handler, mirroring handleLaunch's unconditional LaunchSessionSentinel -- never
		// derived from the wire c.SessionID.
		cc.handleSessionLaunch(c)
	case OpComposerSend:
		// The REAL Wave R6 handler (Mirror M2.4, IS-LIFE-5). Session-bound: the signed
		// tuple's own subject is the wire session id, as for kill/approve.
		cc.handleComposerSend(c)
	case OpSemanticSend:
		cc.handleSemanticSend(c)
	case OpWorkerMail:
		cc.handleWorkerMail(c)
	case OpOwnerLaunch:
		cc.handleOwnerLaunch(c)
	case OpScheduleRoute:
		cc.handleScheduleRoute(c)
	case OpScheduleWorkspace:
		cc.handleScheduleWorkspace(c)
	case OpScheduleTick, OpScheduleRun, OpScheduleComplete:
		cc.handleSchedule(c)
	case OpOwnerLaunchStatus:
		cc.handleOwnerLaunchStatus(c)
	case OpSemanticTarget:
		cc.handleSemanticTarget(c)
	case OpSemanticStatus:
		cc.handleSemanticStatus(c)
	case OpNativeDecide:
		cc.handleNativeDecide(c)
	case OpNativeRequests:
		cc.handleNativeRequests(c)
	case OpManagerRetire, OpManagerRetireStatus, OpManagerRetireCancel:
		cc.handleManagerRetire(c)
	case OpManagerInterrupt, OpManagerInterruptStatus:
		cc.handleManagerInterrupt(c)
	case OpManagerRuntime, OpManagerResolveCall, OpManagerInputStatus:
		cc.handleManagerRuntime(c)
	case OpNativeDecisionStatus:
		cc.handleNativeDecisionStatus(c)
	case OpOperationStatus:
		// The REAL Wave R5 handler. Names no session instance: pinned like
		// session_launch above.
		cc.handleOperationStatus(c)
	case OpLaunchPresets:
		// Wave R5: the signed read of the machine-authored preset list. Session-less,
		// pinned to the operation sentinel like its two siblings above.
		cc.handleLaunchPresets(c)
	case OpTurnInterrupt:
		// The REAL Wave R6 handler (Mirror M2.4: Stop is a signed op, not a keystroke).
		cc.handleTurnInterrupt(c)
	case OpInteractionHistory:
		// Wave R6 M3.1: unsigned paged read (IS-CAP-2's terminal_watch precedent).
		cc.handleInteractionHistory(c)
	case OpInteractionDetail:
		// Wave R6 M3.3: unsigned detail-on-demand read.
		cc.handleInteractionDetail(c)
	case OpTerminalControlBegin:
		// Wave R8 (ADR-017 T6): the REAL handler. The Wave R1 op_not_implemented stub is
		// gone -- while it owned this op the fallback was read-only in the strongest
		// possible sense, which was R8a's correct state and is R8b's starting point.
		cc.handleTerminalControlBegin(c)
	case OpTerminalControlEnd:
		cc.handleTerminalControlEnd(c)
	case OpTerminalInput:
		// Wave R8 (ADR-017 T6): one of the exception's exactly two UNSIGNED frame kinds.
		cc.handleTerminalInput(c)
	case OpTerminalControlKeepalive:
		cc.handleTerminalControlKeepalive(c)
	case OpPairStart:
		cc.handlePairStart(c)
	case OpPairConfirm:
		cc.handlePairConfirm(c)
	default:
		cc.replyError("unknown op " + strconv.Quote(c.Op))
	}
}

func (cc *clientConn) handleHello(c Control) {
	if cc.helloed {
		return
	}
	if cc.srv.endpointID != "" {
		cc.endpointID = cc.srv.endpointID // stable per-daemon id (assembly)
	} else {
		cc.endpointID = "ep-" + strconv.FormatUint(cc.srv.epSeq.Add(1), 10)
	}
	if c.ProtocolVersion != Version {
		cc.replyError(d8Message(Version, c.ProtocolVersion)) // (daemonV, clientV) — was swapped (F10)
		return
	}
	cc.caps = intersectCaps(c.Capabilities, cc.srv.supportedCaps())
	// Context-guard settings are strictly owner-tier. Do not advertise the owner
	// capability to a remote peer: a remote request is still refused before capability
	// or body checks, but its hello must not suggest the operation exists for it.
	if cc.srv.remoteTier {
		cc.caps = withoutCap(cc.caps, CapContextGuardSettings)
		cc.caps = withoutCap(cc.caps, CapLoginsManage)
	}
	if _, ok := cc.srv.d.(LoginsBackend); !ok {
		cc.caps = withoutCap(cc.caps, CapLoginsManage)
	}
	cc.helloed = true
	_ = cc.writeControl(Control{
		Op:              OpHello,
		EndpointID:      cc.endpointID,
		ProtocolVersion: Version,
		BuildVersion:    version.Version,
		Capabilities:    cc.caps,
	})
}

// supportedCaps binds advertised atomicity to the backend that can actually provide it. An older
// DaemonAPI may still satisfy JournalBackend and serve the legacy read+subscribe path; advertising
// subscribe-from to it would make a new gateway select an operation the server must then refuse.
func (s *Server) supportedCaps() []string {
	if s.completionTier {
		return []string{CapSchedule}
	}
	managerSource, managerLaunch := s.d.(ManagerLaunchSource)
	boundResume, hasBoundResume := s.d.(OwnerBoundResumeSource)
	_, scheduled := s.d.(ScheduleSource)
	_, ownerLaunch := s.d.(OwnerLaunchSource)
	_, journalFrom := s.d.(JournalSubscribeFromBackend)
	journalIdentity, hasJournalIdentity := s.d.(JournalIdentityBackend)
	_, durable := s.d.(ComposerOperationExecutor)
	_, sender := s.d.(ComposerSender)
	_, transactional := s.d.(TransactionalComposerSender)
	_, semantic := s.d.(SemanticComposerSender)
	_, nativeObservation := s.d.(OpenCodeObservationBackend)
	_, nativeDecisions := s.d.(NativeDecisionApplier)
	managerInterrupt, hasManagerInterrupt := s.d.(ManagerInterruptSource)
	managerRetire, hasManagerRetire := s.d.(ManagerRetireSource)
	_, managerProvenance := s.d.(ManagerRuntimeSource)
	_, deleteWorktreeOverride := s.d.(WorktreeOverrideDeleter)
	out := make([]string, 0, len(serverCaps))
	for _, cap := range serverCaps {
		if cap == CapDeleteWorktreeOverride && (s.remoteTier || s.completionTier || !deleteWorktreeOverride) {
			continue
		}
		if cap == CapJournalSourceIdentity && (!journalFrom || !hasJournalIdentity || !ValidJournalSourceID(journalIdentity.JournalSourceID())) {
			continue
		}
		if cap == CapManagerInterrupt && (s.remoteTier || !hasManagerInterrupt || !managerInterrupt.ManagerInterruptSupported()) {
			continue
		}
		if (cap == CapManagerRetire || cap == CapManagerRetireCancel || cap == CapManagerReplace) && (s.remoteTier || !hasManagerRetire || !managerRetire.ManagerRetireSupported()) {
			continue
		}
		if cap == CapManagerProvenance && (s.remoteTier || !managerProvenance) {
			continue
		}
		if (cap == CapManagerLaunch || cap == CapManagerNativeCLI) && (s.remoteTier || !ownerLaunch || !managerLaunch || !managerSource.ManagerLaunchSupported()) {
			continue
		}
		if cap == CapOwnerBoundResume && (s.remoteTier || !ownerLaunch || !hasBoundResume || !boundResume.OwnerBoundResumeSupported()) {
			continue
		}
		if cap == CapScheduleRoute {
			if _, ok := s.d.(scheduleRouteSource); !ok || s.remoteTier || s.completionTier {
				continue
			}
		}
		if cap == CapScheduleWorkspace {
			if _, ok := s.d.(scheduleWorkspaceSource); !ok || s.remoteTier || s.completionTier {
				continue
			}
		}
		if (cap == CapSchedule || cap == CapScheduleRunID || cap == CapScheduleHostTime) && (s.remoteTier || !scheduled) {
			continue
		}
		if cap == CapWorkerMail || cap == CapWorkerMailFiles {
			if _, ok := s.d.(workerMailSource); !ok || s.remoteTier || s.completionTier {
				continue
			}
		}
		if (cap == CapOwnerLaunch || cap == CapTeammateWorkerBridge) && (s.remoteTier || !ownerLaunch) {
			continue
		}
		if cap == CapNativeRequests && !nativeDecisions {
			continue
		}
		if cap == CapOpenCodeObservation && (s.remoteTier || !nativeObservation) {
			continue
		}
		if cap == CapJournalSubscribeFrom && !journalFrom {
			continue
		}
		if cap == CapSemanticTarget {
			if _, ok := s.d.(semanticTargetSource); !ok || s.remoteTier || s.completionTier || !durable || !sender || !transactional || !semantic {
				continue
			}
		}
		if (cap == CapSemanticSend || cap == CapMessageOrigin) && (s.remoteTier || !durable || !sender || !transactional || !semantic) {
			continue
		}
		out = append(out, cap)
	}
	return out
}

func (cc *clientConn) handleList() {
	metas := cc.srv.d.List()
	_, hidden := persist.ProjectDiscussions(metas)
	successors := discussionSuccessors(hidden)
	views := make([]SessionView, 0, len(metas))
	proof, canProve := cc.srv.d.(interface{ FailedManagerStartupInstance(persist.Meta) string })
	for _, m := range metas {
		m.RosterHidden = m.RosterHidden && m.Status.Process != status.ProcessRunning
		view := cc.stampView(m, status.Derive(m.Status))
		if canProve && !cc.srv.remoteTier && !cc.srv.completionTier && m.Status.Process == status.ProcessLost && schema.IsDiscordManager(m.Role, m.ManagerConversationID) {
			view.FailedManagerInstance = proof.FailedManagerStartupInstance(m)
		}
		stampSuperseded(view, hidden[m.ID], successors[m.ID])
		views = append(views, *view)
	}
	_ = cc.writeControl(Control{Op: OpList, EndpointID: cc.endpointID, Sessions: views})
}

func (cc *clientConn) handleLaunch(c Control) {
	if c.Launch != nil && c.Launch.Manager != nil {
		if cc.srv.remoteTier || c.Op != OpOwnerLaunch {
			cc.replyErrorCode("manager launch is owner-only and requires owner_launch", CodePolicy)
			return
		}
		if !cc.hasCap(CapManagerLaunch) {
			cc.replyErrorCode("manager-launch capability was not negotiated", CodeNotImplemented)
			return
		}
		if err := validateManagerLaunch(*c.Launch); err != nil {
			cc.replyErrorCode("manager launch: "+err.Error(), CodeInvalidField)
			return
		}
	}
	if !cc.srv.remoteTier && c.Op != OpOwnerLaunch && c.OperationID != "" {
		cc.replyErrorCode("launch operation IDs require the owner_launch capability and operation", CodeInvalidField)
		return
	}
	req := c.Launch
	if req == nil {
		cc.replyError("launch: missing request")
		return
	}
	// R-POL.9: launch has no pre-existing session, so it is signed over the reserved
	// LaunchSessionSentinel, and its spec is bound via LaunchContentHash so a gateway
	// cannot alter the agent/cwd/options/prompt of a validly-signed launch.
	if !cc.requireRemoteAuthz(c, ActionLaunch, LaunchSessionSentinel, LaunchContentHash(req)) {
		return
	}
	if req.ResumeSourceInstance != "" && (c.Op != OpOwnerLaunch || cc.srv.remoteTier || req.Options[OptionResumeFrom] == "" ||
		req.Options[OptionResumeConversationID] != "" || req.Options[OptionResumeRelocate] != "" ||
		req.Worktree || req.InitialPrompt != "" || len(req.ResumeSourceInstance) > 256 ||
		strings.TrimSpace(req.ResumeSourceInstance) != req.ResumeSourceInstance || strings.ContainsFunc(req.ResumeSourceInstance, unicode.IsControl)) {
		cc.replyErrorCode("launch: resume_source_instance requires an exact reliable owner resume", CodeInvalidField)
		return
	}
	if req.Manager != nil && (req.ResumeSourceInstance != "" || req.Manager.RetireOperationID != "") {
		if req.ResumeSourceInstance == "" || !validManagerRetireOperationID(req.Manager.RetireOperationID) || req.Options[OptionHandoffFrom] != "" {
			cc.replyErrorCode("launch: parked manager resume requires an exact retirement operation and source instance", CodeInvalidField)
			return
		}
		if !cc.hasCap(CapManagerRetire) {
			cc.replyErrorCode("parked manager resume capability was not negotiated", CodeCapabilityRefused)
			return
		}
	}

	// The hands-off handoff (ADR-010 Amendment 4). Guarded BEFORE the external-resume
	// block so a request that carries both keys is refused for what it actually is --
	// a caller bug -- rather than for whichever capability the client happened not to
	// offer.
	//
	// PRESENCE, not emptiness, opens this block -- unlike the two resume keys below,
	// which test `!= ""`. ADR-010 Amendment 4 E7 is specific to this flow: no refusal
	// may degrade to a bare, context-free launch, because an agent loose in the owner's
	// checkout with no idea what it is continuing is worse than no handoff at all -- the
	// owner would believe the work was carried over. A caller that sets the key and
	// computes an EMPTY source id has a bug, and reading that as "absent" would launch
	// bare by a second route, past the capability gate that closes the first. So the key
	// is refused present-but-empty and only a key that was never set is an ordinary
	// launch. Options is a plain map[string]string over encoding/json, so a comma-ok
	// lookup tells those two apart.
	if handoffFrom, present := req.Options[OptionHandoffFrom]; present {
		if cc.srv.remoteTier {
			cc.replyErrorCode("launch: hands-off handoff is not permitted on the remote tier", CodePolicy)
			return
		}
		// Checked before the capability, because a malformed value is a defect in THIS
		// request whatever was negotiated, and naming the empty field is more actionable
		// than naming a capability the client may well have offered.
		if handoffFrom == "" {
			cc.replyErrorCode("launch: "+OptionHandoffFrom+" is empty; it must name the source session", CodeInvalidField)
			return
		}
		// THE LOAD-BEARING GUARD. An older daemon does not know this option key, so it
		// would silently IGNORE it and perform a BARE LAUNCH: a context-free agent loose
		// in the user's checkout, which the design names as the worst available outcome.
		// Negotiation converts that silent degrade into a refusal the client can see and
		// act on before it launches anything.
		if !cc.hasCap(CapHandsOffHandoff) {
			cc.replyErrorCode("launch: hands-off handoff capability was not negotiated", CodeCapabilityRefused)
			return
		}
		// handoff_from, resume_from and resume_conversation_id are three different answers
		// to "where does this session come from". Combining them is a caller bug, not a
		// merge, so each pairing is refused BY NAME rather than resolved by a silent
		// precedence rule. (The resume pair's own mutual exclusion lives one layer down,
		// in the assembly's coreAPI.Launch, and takes the same "cannot be combined with"
		// shape.)
		if req.Options[OptionResumeFrom] != "" {
			cc.replyErrorCode("launch: "+OptionHandoffFrom+" cannot be combined with "+OptionResumeFrom, CodeInvalidField)
			return
		}
		if req.Options[OptionResumeConversationID] != "" {
			cc.replyErrorCode("launch: "+OptionHandoffFrom+" cannot be combined with "+OptionResumeConversationID, CodeInvalidField)
			return
		}
	}
	if relocate, present := req.Options[OptionResumeRelocate]; present {
		if cc.srv.remoteTier {
			cc.replyErrorCode("launch: resume relocation is owner-tier only", CodePolicy)
			return
		}
		if relocate != "true" || req.Options[OptionResumeFrom] == "" {
			cc.replyErrorCode("launch: resume_relocate requires true and resume_from", CodeInvalidField)
			return
		}
		if !cc.hasCap(CapResumeRelocate) {
			cc.replyErrorCode("launch: resume relocation capability was not negotiated", CodeCapabilityRefused)
			return
		}
	}
	if req.Options[OptionResumeConversationID] != "" {
		if cc.srv.remoteTier {
			cc.replyErrorCode("launch: external resume is not permitted on the remote tier", CodePolicy)
			return
		}
		if !cc.hasCap(CapExternalResume) {
			cc.replyErrorCode("launch: external resume capability was not negotiated", CodeCapabilityRefused)
			return
		}
	}
	// R-POL.4/.2: on the remote tier refuse a dangerous option (value-aware, hard-coded)
	// AFTER authz but BEFORE argv/cwd validation, so the policy refusal precedes the cwd
	// stat and produces no daemon side effect.
	if cc.srv.remoteTier {
		for k, v := range req.Options {
			if forbidden, ok := remoteForbiddenOptions[k]; ok && forbidden == v {
				cc.replyErrorCode("launch: option "+strconv.Quote(k)+"="+strconv.Quote(v)+" not permitted on the remote tier", CodePolicy)
				return
			}
		}
	}
	// R-POL.3/.2: on the remote tier, confine the launch to the backend's machine-configured
	// cwd roots. A backend that exposes NO LaunchPolicy at all is refused (F4, fail-closed on
	// backend misassembly) rather than left unconfined — mirroring requireRemoteAuthz's
	// fail-closed-absent handling of a missing DeviceAuthenticator. Resolve the cwd
	// (symlink-hardened) HERE so the RESOLVED real path is what the policy checks — a symlink
	// textually under a root but resolving outside it is refused — and do it AFTER
	// authz/denylist but BEFORE the cwd stat / any side effect. An unresolvable cwd (e.g.
	// nonexistent) is refused CodePolicy.
	// resolvedCwd is the symlink-resolved launch cwd on the remote tier (empty on the owner
	// tier). ADR-007 D8 (finding D): the RESOLVED real path the policy checked must be the path
	// the shim uses, so a symlink validated here cannot be re-pointed before the launch.
	var resolvedCwd string
	var checkWorktreeDestination func(string) error
	if cc.srv.remoteTier {
		lp, ok := cc.launchPolicy()
		if !ok {
			cc.replyErrorCode("launch: no remote launch policy configured", CodePolicy)
			return
		}
		resolved, err := filepath.EvalSymlinks(req.Cwd)
		if err != nil {
			cc.replyErrorCode("launch: cwd is not a resolvable directory on the remote tier", CodePolicy)
			return
		}
		if err := lp.RemoteLaunchAllowed(resolved); err != nil {
			cc.replyErrorCode("launch: "+err.Error(), CodePolicy)
			return
		}
		resolvedCwd = resolved
		checkWorktreeDestination = func(path string) error {
			if err := lp.RemoteLaunchAllowed(path); err != nil {
				return fmt.Errorf("%w: %v", errWorktreePolicy, err)
			}
			return nil
		}
	}
	if req.Agent == "" || len(req.Agent) > maxAgentLen {
		cc.replyError("launch: invalid agent")
		return
	}
	if fi, err := os.Stat(req.Cwd); err != nil || !fi.IsDir() {
		cc.replyError("launch: cwd is not an existing directory")
		return
	}
	for k, v := range req.Options {
		if len(v) > maxOptionValue {
			cc.replyError("launch: option " + strconv.Quote(k) + " value too large")
			return
		}
	}
	if req.Cols < 1 || req.Cols > maxDim || req.Rows < 1 || req.Rows > maxDim {
		cc.replyError("launch: cols/rows out of range")
		return
	}
	if req.DispatcherProof != "" && (len(req.DispatcherProof) != 64 || cc.srv.remoteTier || c.Op != OpOwnerLaunch || !cc.hasCap(CapWorkerMail) || req.WorkerBridge != "" || req.Manager != nil || req.SpawnIntent != SpawnIntentDelegate) {
		cc.replyErrorCode("invalid dispatcher child binding", CodeInvalidField)
		return
	}
	if req.WorkerBridge != "" {
		socket, token, ok := strings.Cut(req.WorkerBridge, ":")
		_, tokenErr := hex.DecodeString(token)
		if cc.srv.remoteTier || c.Op != OpOwnerLaunch || c.OperationID == "" || req.Manager != nil || req.SpawnedFrom == "" || req.SpawnIntent != SpawnIntentDelegate ||
			!ok || !filepath.IsAbs(socket) || filepath.Clean(socket) != socket || strings.ContainsAny(socket, "\x00\r\n") || len(socket) > 104 || len(token) != 64 || tokenErr != nil {
			cc.replyErrorCode("launch: invalid worker bridge", CodeInvalidField)
			return
		}
	}
	// ADR-010 D4: the spawn lineage is validated BEFORE any daemon side effect. The
	// intent vocabulary is closed (an unvalidated value would persist into meta and
	// out to every roster), and an intent names a LINK, so it is meaningless — and
	// unrenderable — without the session it links to.
	if !validSpawnIntent(req.SpawnIntent) {
		cc.replyErrorCode("launch: spawn_intent "+strconv.Quote(req.SpawnIntent)+" is not "+
			strconv.Quote(SpawnIntentHandoff)+" or "+strconv.Quote(SpawnIntentDelegate), CodeInvalidField)
		return
	}
	if req.SpawnIntent != "" && req.SpawnedFrom == "" {
		cc.replyErrorCode("launch: spawn_intent requires spawned_from", CodeInvalidField)
		return
	}
	// ADR-010 Amendment 3 C1: the same discipline for the supervision mode -- a closed
	// vocabulary (it persists into meta and drives the assembly's supervisor), and a
	// mode says how the SOURCE follows a HANDOFF child, so it is meaningless elsewhere.
	if !validSupervision(req.Supervision) {
		cc.replyErrorCode("launch: supervision "+strconv.Quote(req.Supervision)+" is not "+
			strconv.Quote(SupervisionPassive)+", "+strconv.Quote(SupervisionManual)+" or "+strconv.Quote(SupervisionNone), CodeInvalidField)
		return
	}
	if req.Supervision != "" && req.SpawnIntent != SpawnIntentHandoff {
		cc.replyErrorCode("launch: supervision requires spawn_intent handoff", CodeInvalidField)
		return
	}
	// A mode makes spawned_from ACTIONABLE (the assembly later types into that session)
	// and LaunchContentHash does not bind lineage, so a gateway could graft a mode onto a
	// validly signed launch: the remote tier refuses every mode (R-POL.9 posture).
	if req.Supervision != "" && cc.srv.remoteTier {
		cc.replyErrorCode("launch: supervision is not permitted on the remote tier", CodePolicy)
		return
	}
	spec := daemonLaunchSpec(req, cc.srv.remoteTier, c.OperationID)
	if c.Op == OpOwnerLaunch {
		spec.OwnerLaunchHash = ownerLaunchHash(req)
	}
	if resolvedCwd != "" {
		spec.Cwd = resolvedCwd // ADR-007 D8 (finding D): use the RESOLVED path the policy validated
		spec.CheckWorktreeDestination = checkWorktreeDestination
	}
	m, err := cc.srv.d.Launch(spec)
	if err != nil {
		if c.Op == OpOwnerLaunch {
			cc.ownerLaunchError(err)
			return
		}
		if errors.Is(err, errWorktreePolicy) {
			cc.replyErrorCode("launch: "+err.Error(), CodePolicy)
			return
		}
		cc.replyError("launch: " + err.Error())
		return
	}
	// OperationID for the reason replyOK and replyError carry it (see clientConn.opID): a
	// reply is claimed BY operation id (PB-SYNC-2). Untagged, a launch that SUCCEEDED is
	// unattributable -- the gateway seals it verbatim onto the phone's reply bucket and
	// phonecore.foldContent drops a command reply naming no op rather than mis-key it -- so
	// the op stays in flight for the life of the phone process while the session runs.
	_ = cc.writeControl(Control{Op: OpLaunch, EndpointID: cc.endpointID, OperationID: cc.opID,
		Session: cc.stampView(m, status.Derive(m.Status))})
}

func (cc *clientConn) handleKill(c Control) {
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	if !cc.requireRemoteAuthz(c, ActionKill, c.SessionID, nil) {
		return
	}
	// Replay-safe when the backend is an IdempotentExecutor (DHI-3): claim the
	// operation_id AFTER authz. A replay (existed) replies the CACHED outcome WITHOUT
	// re-executing Kill, so a captured remote kill cannot double-fire the side effect.
	// REMOTE-tier ONLY: owner-tier local calls carry no operation_id and must bypass the
	// claim (which rejects an empty operation_id); requireOperationID has already ensured
	// a non-empty operation_id on the remote tier.
	if exec, ok := cc.srv.d.(IdempotentExecutor); ok && cc.srv.remoteTier {
		existed, priorOK, err := exec.ClaimIdempotentOp(c.OperationID, ActionKill, local)
		if err != nil {
			cc.replyError("kill: " + err.Error())
			return
		}
		if existed {
			if priorOK {
				cc.replyOK(c.SessionID)
			} else {
				cc.replyError("kill: prior attempt failed")
			}
			return
		}
		kerr := cc.srv.d.Kill(local)
		_ = exec.CommitIdempotentOp(c.OperationID, kerr == nil)
		if kerr != nil {
			cc.replyError("kill: " + kerr.Error())
			return
		}
		// ADR-017 T8: SESSION KILL is a SYNCHRONOUS severance trigger for the terminal control
		// plane. A generation that outlives its session is one the next incarnation under the
		// same id inherits, and a phone that has gone away sends no frame for the per-frame
		// re-check to refuse.
		cc.srv.severTerminalControlForSession(local)
		cc.replyOK(c.SessionID)
		return
	}
	if err := cc.srv.d.Kill(local); err != nil {
		cc.replyError("kill: " + err.Error())
		return
	}
	cc.srv.severTerminalControlForSession(local) // ADR-017 T8, as above
	cc.replyOK(c.SessionID)
}

func (cc *clientConn) handleDelete(c Control) {
	if c.DeleteWorktree != "" && cc.srv.remoteTier {
		cc.replyErrorCode("delete: worktree override is owner-tier only", CodeNotAuthorized)
		return
	}
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	if !cc.requireRemoteAuthz(c, ActionDelete, c.SessionID, nil) {
		return
	}
	if c.DeleteWorktree != "" {
		if !cc.hasCap(CapDeleteWorktreeOverride) {
			cc.replyErrorCode("delete: worktree override capability was not negotiated", CodeCapabilityRefused)
			return
		}
		if c.DeleteWorktree != DeleteWorktreeKeep && c.DeleteWorktree != DeleteWorktreeForce {
			cc.replyErrorCode("delete: delete_worktree must be \"keep\" or \"force\"", CodeInvalidField)
			return
		}
		deleter, ok := cc.srv.d.(WorktreeOverrideDeleter)
		if !ok {
			cc.replyErrorCode("delete: worktree override is unsupported by this daemon", CodeNotImplemented)
			return
		}
		if err := deleter.DeleteWithWorktreePolicy(local, c.DeleteWorktree); err != nil {
			if errors.Is(err, daemon.ErrWorktreeOwnershipUnverified) {
				cc.replyErrorCode("delete: "+err.Error(), CodeWorktreeOwnershipUnverified)
			} else {
				cc.replyError("delete: " + err.Error())
			}
			return
		}
		cc.srv.dropLease(local)
		cc.srv.severTerminalControlForSession(local)
		cc.replyOK(c.SessionID)
		return
	}
	// Replay-safe when the backend is an IdempotentExecutor (DHI-3): claim the
	// operation_id AFTER authz. A replay (existed) replies the CACHED outcome WITHOUT
	// re-executing Delete, so a captured remote delete cannot append a duplicate
	// tombstone or re-fire OnSessionEnd.
	// REMOTE-tier ONLY: owner-tier local calls carry no operation_id and must bypass the
	// claim (which rejects an empty operation_id); requireOperationID has already ensured
	// a non-empty operation_id on the remote tier.
	if exec, ok := cc.srv.d.(IdempotentExecutor); ok && cc.srv.remoteTier {
		existed, priorOK, err := exec.ClaimIdempotentOp(c.OperationID, ActionDelete, local)
		if err != nil {
			cc.replyError("delete: " + err.Error())
			return
		}
		if existed {
			if priorOK {
				cc.replyOK(c.SessionID)
			} else {
				cc.replyError("delete: prior attempt failed")
			}
			return
		}
		derr := cc.srv.d.Delete(local)
		_ = exec.CommitIdempotentOp(c.OperationID, derr == nil)
		if derr != nil {
			cc.replyError("delete: " + derr.Error())
			return
		}
		cc.srv.dropLease(local) // bound s.leases growth: drop the deleted session's lease (F13)
		// ADR-017 T8: the terminal control plane is SEPARATE from the lease plane (OPEN-C4), so
		// dropping the lease leaves a live generation. A deleted session's generation goes here.
		cc.srv.severTerminalControlForSession(local)
		cc.replyOK(c.SessionID)
		return
	}
	if err := cc.srv.d.Delete(local); err != nil {
		if errors.Is(err, daemon.ErrWorktreeOwnershipUnverified) {
			cc.replyErrorCode("delete: "+err.Error(), CodeWorktreeOwnershipUnverified)
		} else {
			cc.replyError("delete: " + err.Error())
		}
		return
	}
	cc.srv.dropLease(local)                      // bound s.leases growth: drop the deleted session's lease (F13)
	cc.srv.severTerminalControlForSession(local) // ADR-017 T8, as above
	cc.replyOK(c.SessionID)
}

// handleRename updates a session's display label (v0.5). The id is validated like
// any session-scoped op (endpoint + path-safe local id) and the new name is
// RE-VALIDATED server-side with sanitizeName — the same cosmetic-label sanitizer
// launch uses (control chars stripped, capped to maxNameRunes), so a hostile or
// over-long value is sanitized, never rejected. The daemon persists the change and
// its roster event fans out to every subscriber (all clients converge).
func (cc *clientConn) handleRename(c Control) {
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	if err := cc.srv.d.Rename(local, SanitizeName(c.Name)); err != nil {
		cc.replyError("rename: " + err.Error())
		return
	}
	cc.replyOK(c.SessionID)
}

// handleSetTag persists a sanitized manual grouping label, mirroring handleRename.
func (cc *clientConn) handleSetTag(c Control) {
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	if err := cc.srv.d.SetTag(local, strings.TrimSpace(SanitizeName(c.Tag))); err != nil {
		cc.replyError("set_tag: " + err.Error())
		return
	}
	cc.replyOK(c.SessionID)
}

// handleDeviceRevoke serves device_revoke (slice A3.2): removes a paired device from
// the daemon's device registry. The resource being acted on is the TARGET device
// (c.TargetDeviceID), NOT the caller's own authenticating device (c.DeviceID) --
// passing TargetDeviceID as requireRemoteAuthz's resource means the caller's
// signature binds the target, so a device can revoke another device, not just
// itself (see remote_devicerevoke_test.go's field-collision guard).
//
// KNOWN GAPS (out of scope for A3.2, tracked for later slices): (a) this removes
// only the daemon-side device.Registry entry -- it does NOT purge the relay-side
// registration/mailbox (atomic-revoke-closes-live-socket is A6/ME-1); (b)
// device_revoke maps to ActionControl (deviceauth.go actionClass), so any CapFull
// device can revoke any other device -- there is no separate admin tier yet.
func (cc *clientConn) handleDeviceRevoke(c Control) {
	dr, ok := cc.srv.d.(DeviceRevoker)
	if !ok {
		cc.replyError("device_revoke not supported by this daemon")
		return
	}
	if !cc.requireRemoteAuthz(c, ActionDeviceRevoke, c.TargetDeviceID, nil) {
		return
	}
	removed, err := dr.RevokeDevice(c.TargetDeviceID)
	// C1 [UNANIMOUS BLOCKER] + round-5 finding 1: PROACTIVELY sever the revoked device's live control
	// lease + terminal peek on THIS Server whenever the device WAS removed -- even if RevokeDevice
	// ALSO returned a trailing durability (dir-fsync) error. Registry.Remove returns (true, err) when
	// the removal committed (rename landed) but the post-rename dir-fsync failed: the device IS
	// durably revoked, so its live lease/peek must die regardless of the error. (The per-keystroke
	// controlGateOpen presence check is the cross-Server backstop; this closes the live lease + peek
	// at once when the revoke reaches the Server holding them.)
	if removed {
		cc.srv.severRevokedDeviceControl(c.TargetDeviceID)
	}
	// Round-6 finding 3 (codex#3 + sonnet#2, CONSENSUS -- regressed round-3's Finding 4b): SURFACE
	// the error honestly. The round-5 handler replied OpOK once removed==true, SWALLOWING a
	// grant.Delete cleanup failure or a committed-registry durability error -- and internal/protocol
	// has no logger, so the failure became invisible. Reply error whenever RevokeDevice reported one:
	// the device is already revoked + severed above, so the client's idempotent retry is harmless,
	// but the operator must learn of a stranded sidecar / unconfirmed durability.
	if err != nil {
		cc.replyError("device_revoke: " + err.Error())
		return
	}
	// An OWNER-tier revoke that removed nothing is a REFUSAL, not a success (residuals §3).
	// `swarm remote revoke <id>` printed "revoked device <id>" and exited 0 for an id the
	// machine had never paired -- during a device-loss incident, exactly the output that says
	// the lost handset is cut off, produced by a command that cut nothing off. It was not even
	// inert: cmd/swarm's runRemoteRevoke purges the machine's outbound journal once the daemon
	// reports no error, so a mistyped id also dropped the frames queued for the phone that IS
	// paired. `device_regrant` already fails closed on an unknown id; this is the same refusal
	// for the same condition, so the two verbs answer a typo the same way.
	//
	// OWNER TIER ONLY, and the exclusion is the point rather than caution. The remote tier is
	// the phone's own panic button arriving over an at-least-once relay: a retry of a revoke
	// that already succeeded legitimately removes nothing, and answering that with an error
	// would tell a handset its revocation failed when it did not. `removed` is computed inside
	// RevokeDevice's transaction, so on the owner tier -- one operator, one command -- it is a
	// presence answer and not a race.
	if !removed && !cc.srv.remoteTier {
		cc.replyError(fmt.Sprintf("device_revoke: no such device %q; nothing to revoke", c.TargetDeviceID))
		return
	}
	cc.replyOK(c.TargetDeviceID)
}

// handleDeviceRegrant serves the OWNER-TIER device_regrant op (PB-KEY-3's documented
// machine-side unblock). Gate order mirrors handleRemoteSetControl: owner tier, then the
// negotiated `pairing` cap, then the backend seam.
//
// It is deliberately NOT behind requireRemoteAuthz like device_revoke. That gate demands a
// device signature over the command tuple, and the party who needs a regrant is a phone
// that cannot author a sealed command at all -- it holds no epoch content key, which is the
// whole condition being repaired. Making the remedy require what is broken is the brick
// PB-STATE-10 forbids, so the remedy is the OWNER's, at the machine.
func (cc *clientConn) handleDeviceRegrant(c Control) {
	if cc.srv.remoteTier {
		cc.replyErrorCode("device_regrant is owner-tier only", CodeNotAuthorized)
		return
	}
	if !cc.hasCap(CapPairing) {
		cc.replyError("pairing capability not negotiated")
		return
	}
	rg, ok := cc.srv.d.(DeviceRegranter)
	if !ok {
		cc.replyError("device_regrant not supported by this daemon")
		return
	}
	if c.TargetDeviceID == "" {
		cc.replyErrorCode("device_regrant requires target_device_id", CodeInvalidField)
		return
	}
	if err := rg.RegrantDevice(c.TargetDeviceID); err != nil {
		cc.replyError("device_regrant: " + err.Error())
		return
	}
	cc.replyOK(c.TargetDeviceID)
}

// handlePushPrefs AUTHORIZES a device's push-preference change and does nothing else
// (PB-PUSH-8). The daemon is the one authorizer -- it holds the device registry and the
// pinned command-signing keys -- while the durable record and the delivery decision live
// at the gateway, because PB-PUSH-10 puts durability where delivery is decided and the
// daemon never talks to the relay (D5). So there is deliberately no preference state here
// to read, write, or reply with: an OK means "this device is who it says it is and may set
// this", and the gateway persists on that OK.
//
// It carries no side effect, so it needs no OperationClaimer replay dedup the way kill and
// delete do: a re-delivered push_prefs re-authorizes and the gateway's monotonic Version
// refuses the stale write.
func (cc *clientConn) handlePushPrefs(c Control) {
	if !cc.requireRemoteAuthz(c, ActionPushPrefs, c.SessionID, nil) {
		return
	}
	cc.replyOK(c.SessionID)
}

// handleApprove serves the signed approve op (IS-LIFE-4): the phone's answer to one pending
// approval_request. It is the route approveInteraction has been waiting for -- that function
// holds the content check no other hop can make (ADR-007 D7's binding tuple, the content hash
// and the daemon-authoritative expiry), and this handler is the authorization and structural
// half in front of it.
//
// THE CONTENT HASH IS THE SIGNED TUPLE'S CONTENT SLOT. D7 spends that slot on the interaction
// content and IS-APR-2 makes the phone echo `content_hash` verbatim, so the bytes bound into
// the signature are exactly the digest the item shipped. It is decoded from the WIRE body,
// which is what makes the binding real: a relay or gateway that swaps the hash to redirect an
// approval produces a different tuple and the device signature stops verifying, rather than
// reaching the daemon as a well-formed approve for some other card. A hash that is not 32
// bytes of hex is refused here rather than signed over as empty -- SHA256("") is a valid
// digest, the same trap handleTakeControl's empty-gate-token check exists for.
//
// The body's own Session must be the session the signature covered. The gateway opens the
// sealed frame and is the documented D4/D5 owner-uid residual, so leaving the two free to
// differ would let it point a signature authorized for one session at another -- the
// field-collision hazard remote_devicerevoke_test.go records for TargetDeviceID, in the one
// place where the collision would apply a decision.
//
// It needs no OperationClaimer replay dedup, for handlePushPrefs's reason arrived at from the
// other side: a re-delivered approve is refused CodeStaleApproval by approveInteraction, which
// is the correct answer to a replay and fails closed by construction rather than by a second
// store. WHICH of its cases catches the replay depends on when it arrives, and M1.2 added the
// one that covers the gap the others left: the tap no longer resolves anything, so between the
// keystroke and the observation that resolves the request the approval is still pending and
// "already resolved" catches nothing -- `ap.applied != ""` catches it instead, and refuses the
// second keystroke that would otherwise land in the composer the instant the dialog goes. After
// the observation lands the first case (`ap == nil`) has it again. Both windows are covered,
// which is what makes the absence of a claimer safe rather than lucky.
func (cc *clientConn) handleApprove(c Control) {
	ia, ok := cc.srv.d.(InteractionApprover)
	if !ok {
		cc.replyError("approve not supported by this daemon")
		return
	}
	if c.Approve == nil {
		cc.replyErrorCode("approve requires an approve body", CodeInvalidField)
		return
	}
	if c.Approve.Session != c.SessionID {
		cc.replyErrorCode("approve body names a session the command does not", CodeInvalidField)
		return
	}
	hash, err := hex.DecodeString(c.Approve.ContentHash)
	if err != nil || len(hash) != sha256.Size {
		cc.replyErrorCode("approve content_hash is not a 32-byte hex digest", CodeInvalidField)
		return
	}
	if !cc.requireRemoteAuthz(c, ActionApprove, c.SessionID, hash) {
		return
	}
	if code, err := ia.ApproveInteraction(cc.endpointID, c.OperationID, *c.Approve); err != nil {
		cc.replyErrorCode("approve: "+err.Error(), code)
		return
	}
	cc.replyOK(c.SessionID)
}

// THE R1 REFUSAL DISPATCH IS GONE, and its absence is the wave ledger rather than a deletion
// to notice later. `handleRefusalOp` was the shared body for every Wave R1 semantic op this
// build MAPPED (playbook §6.3, ADR-017 T5) but had not yet built a real handler for: it ran
// requireRemoteAuthz FIRST -- the SAME choke point kill/delete/launch/approve ride -- then
// requireBodyVersion, and only once both held did it answer the sealed, stable
// op_not_implemented refusal.
//
// Every op it once owned now has a real handler, and each inherited that ordering unchanged
// rather than reproducing it: R5 took session_launch and operation_status (remote_launch.go,
// pinned by r5_sessionlaunch_test.go), R6 took composer_send and turn_interrupt
// (remote_chat.go, pinned by r6_composersend_test.go / r6_turninterrupt_test.go), and R8 took
// terminal_control_begin and terminal_control_end (remote_terminal.go, pinned by
// r8_terminalcontrol_test.go). r1_refusalops_test.go still drives all six through the same
// choke-point assertions; what changed is the CODE each answers a malformed frame with, which
// that table records op by op.
//
// CodeNotImplemented itself is NOT retired: it is still the answer a backend without the seam
// gives (remote_chat.go, remote_terminal.go), which is a different fact from "this build does
// not know the op" and is why the constant outlives its first dispatcher.

// severControl force-releases every control lease whose establishing control session matches the
// predicate and cancels every active terminal peek. It is the shared severance machinery behind
// the C1 device-revoke sever (match by establishing DeviceID) and the C2a kill-switch sever (match
// all). It snapshots the controllers + connections under s.mu, then acts OUTSIDE the lock
// (releaseLease and cancelPeek take other locks), so no lock is held across the sever. Terminal
// peeks carry NO device identity (terminal_subscribe is unsigned), so ALL active peeks are
// cancelled regardless of the lease predicate — coarse but safe (sever is rare; other devices
// simply reconnect).
func (s *Server) severControl(match func(*controlSession) bool) {
	// Bump the sever generation BEFORE snapshotting (re-audit finding A): a take_control that
	// publishes its lease/cc.control after this snapshot re-checks the generation under ctlMu
	// and, seeing it advanced, fails closed rather than escaping the sever.
	s.severGen.Add(1)
	s.mu.Lock()
	controllers := make([]*clientConn, 0, len(s.leases))
	for _, ls := range s.leases {
		if ls.controller != nil {
			controllers = append(controllers, ls.controller)
		}
	}
	conns := make([]*clientConn, 0, len(s.conns))
	for cc := range s.conns {
		conns = append(conns, cc)
	}
	s.mu.Unlock()

	// Release every matching control lease, clearing cc.control so the input gate shuts.
	for _, cc := range controllers {
		cc.ctlMu.Lock()
		matched := cc.control != nil && match(cc.control)
		var target string
		var gen uint64
		if matched {
			target, gen = cc.control.target, cc.control.leaseGen
			cc.control = nil // shut the input gate for this connection
		}
		cc.ctlMu.Unlock()
		if matched {
			// matchGen: release only if still the current generation (never clobber a newer
			// lease); notify: send OpDetach so the client's Frames() closes.
			s.releaseLease(cc, target, gen, true, true)
		}
	}

	// Cancel every active terminal peek (coarse: peeks carry no device identity).
	for _, cc := range conns {
		cc.cancelPeek()
	}
}

// severRevokedDeviceControl force-releases exactly the revoked device's live control leases
// (matched PRECISELY by the establishing DeviceID recorded on the control session) and cancels
// every active terminal peek on this Server (C1).
func (s *Server) severRevokedDeviceControl(deviceID string) {
	s.severControl(func(ctl *controlSession) bool { return ctl.deviceID == deviceID })
	// ADR-017 T8 lists device revocation as SYNCHRONOUS AT THE DAEMON. Without this line it
	// was a lazy per-frame DeviceRegistered poll, and a lazy poll REVERSES: measured on the
	// assembled server, re-pairing the same device id resumed the SAME generation typing
	// onto the PTY with no fresh terminal_control_begin (round-2 major 8).
	s.severTerminalControl(func(devID string) bool { return devID == deviceID })
}

// severTerminalControl drops every live terminal control generation whose signing device
// matches, on this Server. It is the terminal plane's half of the severance the lease plane
// has had since C1/C2a -- a separate call because a generation is NOT a controlSession
// (OPEN-C4) and the two planes are deliberately not shared.
// It sweeps the SERVER-WIDE registry rather than the connections, because a generation is
// not bound to one (round-3 blocker 1): the gateway dials per command, so the connection that
// minted a generation is closed before the first byte is ever typed, and a connection-scoped
// sever would have had nothing to find.
func (s *Server) severTerminalControl(match func(deviceID string) bool) {
	s.severTerminalGenerations(match)
}

// sweepTerminalControl drops every generation whose signed horizon or missing-keepalive
// deadline has passed (ADR-017 T6-c). It runs off the server's own clock on a ticker, so an
// IDLE generation -- one receiving no frames at all, which is exactly the state a
// backgrounded app or a phone in an attacker's hands leaves behind -- expires without the
// phone ever asking anything.
func (s *Server) sweepTerminalControl() {
	s.expireTerminalGenerations(s.now())
	// ADR-017 T8's SESSION-REPLACEMENT trigger, on the same clock (closing review, finding 8).
	// A generation bound to an incarnation the session no longer has is severed here rather
	// than merely refused on a frame that may never arrive.
	s.severReplacedTerminalGenerations()
}

// severTerminalControlForSession is T8's SESSION KILL / SESSION DELETE trigger, called
// synchronously from the handlers that end a session. There is nothing to observe and nothing
// to poll: the generation is gone before the reply is written.
func (s *Server) severTerminalControlForSession(local string) {
	s.severTerminalGenerationsForSession(local)
}

// anyLiveTerminalGeneration reports whether any connection still holds a control generation.
// It is the observable the idle-sweep test asserts on: "the generation is gone from the
// server's own state" is a different fact from "the next frame would be refused", and T6-c
// is about the first.
func (s *Server) anyLiveTerminalGeneration() bool {
	s.termMu.Lock()
	defer s.termMu.Unlock()
	return len(s.termGens) > 0
}

// terminalSweepLoop drives sweepTerminalControl until the Server closes.
func (s *Server) terminalSweepLoop() {
	defer s.wg.Done()
	t := time.NewTicker(TerminalIdleSweep)
	defer t.Stop()
	for {
		select {
		case <-s.stop:
			return
		case <-t.C:
			s.sweepTerminalControl()
		}
	}
}

// SeverAllRemoteControl force-releases EVERY remote control lease and cancels EVERY active terminal
// peek on this Server (C2a). It is the PROACTIVE teardown the kill switch invokes when remote
// control transitions to DISABLED (`swarm remote off`, or the last paired device removed): the
// per-keystroke controlGateOpen clause-1 drop only PAUSES a live lease, so turning the switch back
// ON before the signed expiry would silently RESUME it without a fresh take_control — no new device
// signature, no new single-use gate token. This SEVERS the lease instead — clearing cc.control and
// closing its upstream stream — so resuming control requires a new take_control. Exported so the assembly's coreAPI
// kill-switch setter can signal the remote Server across the package boundary (mirroring how the
// daemon's cross-package hooks are wired as callbacks).
func (s *Server) SeverAllRemoteControl() {
	s.severControl(func(*controlSession) bool { return true })
	// The SAME argument this function's own comment makes for the lease, on the plane where
	// the bytes are raw. The per-frame kill-switch clause in liveTerminalGeneration only
	// PAUSES a generation: measured on the assembled server, `swarm remote off` then `on`
	// resumed the identical generation typing onto the PTY with no fresh signed begin
	// (round-2 blocker 2). This SEVERS it, so resuming costs a new terminal_control_begin.
	s.severTerminalControl(func(string) bool { return true })
	// Finding C: on the DISABLE transition also TERMINATE remote journal subscriber
	// connections. While off, distributeJournal merely DROPS records (no envelope, so no
	// sequence gap) — a surviving subscription would silently resume mid-stream on `on`,
	// missing the off-interval events undetectably. Closing the connection forces a fresh
	// journal_read (full resync) on reconnect. Remote-tier only (mirrors finding B): the owner
	// tier's journal is never kill-switch-severed.
	if s.remoteTier {
		s.severJournalSubscribers()
	}
}

// severJournalSubscribers closes every journal subscriber connection (finding C): the disable
// transition tears them down like the control leases/peeks, so resuming journal delivery
// requires a fresh journal_read. It snapshots under jsubMu and closes OUTSIDE the lock (cc.close
// is idempotent, and the connection's cleanup unregisters it from jsubs).
func (s *Server) severJournalSubscribers() {
	s.jsubMu.Lock()
	subs := make([]*clientConn, 0, len(s.jsubs)+len(s.jdsubs))
	for sc := range s.jsubs {
		subs = append(subs, sc)
	}
	for sc := range s.jdsubs {
		subs = append(subs, sc)
	}
	s.jsubMu.Unlock()
	for _, sc := range subs {
		sc.close()
	}
}

func (s *Server) severLegacyJournalSubscribers() {
	s.jsubMu.Lock()
	subs := make([]*clientConn, 0, len(s.jsubs))
	for sc := range s.jsubs {
		subs = append(subs, sc)
	}
	s.jsubMu.Unlock()
	for _, sc := range subs {
		sc.close()
	}
}

// remoteControlDisabled reports whether the backend exposes a kill switch that is currently OFF.
// Journal ops and the journal fan-out consult it so `swarm remote off` blanks the phone's journal
// stream too (mirroring the terminal peek's kill-switch gate); a backend without a KillSwitch is
// never disabled (behavior unchanged, e.g. the owner tier's non-remote backends).
func (s *Server) remoteControlDisabled() bool {
	ks, ok := s.d.(KillSwitch)
	return ok && !ks.RemoteControlEnabled()
}

// handleRemoteSetControl serves the owner-tier remote_set_control op (A4) — the durable
// manual kill switch behind `swarm remote off`/`on`. Gate order mirrors handlePairStart:
// OWNER-TIER ONLY, so a remote-tier connection is refused not_authorized BEFORE the
// backend is ever consulted (a remote device must never re-enable a switch its owner
// turned off); then the negotiated `pairing` cap is required (like device_list/pair_start);
// then the backend must implement RemoteControlSetter. It DURABLY flips the master override
// the choke points read via RemoteControlEnabled — with the switch off, requireRemoteAuthz
// refuses every remote mutating op, controlGateOpen drops live input, and an established
// peek is blanked — so `off` severs remote control at the daemon choke point.
func (cc *clientConn) handleRemoteSetControl(c Control) {
	// Owner-tier only: fail closed on the remote tier before consulting the backend.
	if cc.srv.remoteTier {
		cc.replyErrorCode("remote control toggle is owner-tier only", CodeNotAuthorized)
		return
	}
	if !cc.hasCap(CapPairing) {
		cc.replyError("pairing capability not negotiated")
		return
	}
	setter, ok := cc.srv.d.(RemoteControlSetter)
	if !ok {
		cc.replyError("remote control toggle not supported by this daemon")
		return
	}
	if c.RemoteControl == nil {
		cc.replyErrorCode("remote_set_control requires remote_control", CodeInvalidField)
		return
	}
	if err := setter.SetRemoteControl(*c.RemoteControl); err != nil {
		cc.replyError("remote_set_control: " + err.Error())
		return
	}
	cc.replyOK("")
}

// handleContextGuardGet returns the daemon-global context-guard settings. It is
// owner-tier-only: settings control an owner guardrail, so a remote peer is rejected
// before negotiation or backend discovery.
func (cc *clientConn) handleContextGuardGet() {
	if cc.srv.remoteTier {
		cc.replyErrorCode("context guard settings are owner-tier only", CodeNotAuthorized)
		return
	}
	if !cc.hasCap(CapContextGuardSettings) {
		cc.replyErrorCode("context guard settings capability was not negotiated", CodeCapabilityRefused)
		return
	}
	backend, ok := cc.srv.d.(ContextGuardSettingsBackend)
	if !ok {
		cc.replyErrorCode("context guard settings are unavailable on this daemon", CodeUnavailable)
		return
	}
	settings, err := backend.ContextGuardSettings()
	if err != nil {
		cc.replyErrorCode("context guard settings are unavailable", CodeUnavailable)
		return
	}
	_ = cc.writeControl(Control{Op: OpContextGuardGet, EndpointID: cc.endpointID, ContextGuardSettings: &settings})
}

// handleContextGuardSet applies one settings compare-and-swap. Gate order is a
// security contract: remote refusal, negotiated capability, request body, backend.
func (cc *clientConn) handleContextGuardSet(c Control) {
	if cc.srv.remoteTier {
		cc.replyErrorCode("context guard settings are owner-tier only", CodeNotAuthorized)
		return
	}
	if !cc.hasCap(CapContextGuardSettings) {
		cc.replyErrorCode("context guard settings capability was not negotiated", CodeCapabilityRefused)
		return
	}
	if c.ContextGuardSet == nil {
		cc.replyErrorCode("context_guard_set requires context_guard_set", CodeInvalidField)
		return
	}
	if err := ValidateContextGuardAutoCompact(c.ContextGuardSet.AutoCompact); err != nil {
		cc.replyErrorCode("context_guard_set: "+err.Error(), CodeInvalidField)
		return
	}
	backend, ok := cc.srv.d.(ContextGuardSettingsBackend)
	if !ok {
		cc.replyErrorCode("context guard settings are unavailable on this daemon", CodeUnavailable)
		return
	}
	settings, err := backend.SetContextGuardSettings(c.ContextGuardSet.ExpectedRevision, c.ContextGuardSet.AutoCompact)
	if err != nil {
		if errors.Is(err, ErrContextGuardSettingsStaleRevision) {
			cc.replyErrorCode("context guard settings revision is stale", CodeStaleRevision)
			return
		}
		cc.replyErrorCode("context guard settings are unavailable", CodeUnavailable)
		return
	}
	_ = cc.writeControl(Control{Op: OpContextGuardSet, EndpointID: cc.endpointID, ContextGuardSettings: &settings})
}

func (cc *clientConn) handleAttach(c Control) {
	// Fail closed on the remote tier: no signed take_control gate exists yet, so
	// interactive control (lease acquisition) is refused before any session is
	// resolved or lease established (HIGH-2 / A4-R).
	if cc.srv.remoteTier {
		cc.replyErrorCode("interactive control not permitted on the remote tier (take_control not yet implemented)", CodeNotAuthorized)
		return
	}
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	// A second attach on this connection auto-detaches the first, so one
	// connection never holds two leases or cross-routes data (F7).
	cc.attMu.Lock()
	prev, prevGen := cc.attSession, cc.attGen
	cc.attMu.Unlock()
	if prev != "" && prev != local {
		cc.srv.releaseLease(cc, prev, prevGen, false, true) // release this conn's first lease
	}
	if err := cc.srv.attach(cc, local); err != nil {
		cc.replyError("attach: " + err.Error())
	}
}

// handleTakeControl serves the signed take_control op (slice A5-a) — the ONLY
// remote-tier path that acquires a controller lease. It mirrors handleKill's
// authorization (the SAME requireRemoteAuthz choke point every remote mutating op
// uses: kill switch first, then operation_id + DeviceAuthenticator) and, only once
// authorized, handleAttach's lease establishment (the SAME s.attach path the owner
// tier uses). On an authenticator refusal requireRemoteAuthz has already replied, so
// we return WITHOUT attaching — no lease may open on refusal. On success the pump's
// OpLease grant is the observed reply (no extra reply here, exactly like handleAttach).
// SCOPE: establishment + authz. Input forwarding under this lease
// (OpDataIn/OpResize) is slice A5-b.
//
// Slice A5-c binds a one-shot ANTI-SWAP gate token into the device signature and makes
// the operation_id single-use. The token is a random 16 bytes minted per take_control; it
// attests nothing about who is holding the phone and never did (ADR-007 B133) — its whole
// function is that the daemon recomputes SHA256 over the WIRE value, so a relay that
// substitutes it produces a content_hash the device signature does not cover and
// verification fails. Both properties require the durable
// idempotency store, so the whole mechanism engages ONLY when the backend implements
// OperationClaimer (the production coreAPI always does); a bare stub keeps the A5-a/A5-b
// establishment path unchanged. When engaged, the order is: present-check (an absent
// token can never gate control, even though SHA256("") is a valid 32-byte hash) ->
// requireRemoteAuthz with content_hash = SHA256(GateToken) (so a relay that swaps the
// wire token breaks the signature, exactly as launch binds its spec) -> single-use claim
// AFTER authz (so an unauthenticated caller cannot flood the durable log) -> attach.
func (cc *clientConn) handleTakeControl(c Control) {
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	// The gate-token/single-use mechanism is coupled to the durable store: single-use is
	// unenforceable without it, so it engages only when the backend is an OperationClaimer.
	claimer, gated := cc.srv.d.(OperationClaimer)
	var contentHash []byte
	if gated {
		// Present-check: refuse an empty one-shot token before authz. A hash-only check
		// would wrongly accept it because SHA256("") is a valid 32-byte hash (A5-c).
		if c.GateToken == "" {
			cc.replyErrorCode("take_control requires a gate token", CodeInvalidField)
			return
		}
		// Bind the gate token into the signed tuple via content_hash. The daemon
		// recomputes SHA256(wire GateToken); a swapped token yields a different hash, so
		// the device signature (which covers it) fails to verify (anti-tamper).
		h := sha256.Sum256([]byte(c.GateToken))
		contentHash = h[:]
	}
	// Capture the sever generation BEFORE authorizing (re-audit finding A). It is re-checked
	// after cc.control is published; a sever that ran in between (an `off`/revoke racing this
	// take_control) will have advanced it, so the lease is failed closed instead of escaping.
	severAtStart := cc.srv.severGen.Load()
	if !cc.requireRemoteAuthz(c, ActionTakeControl, c.SessionID, contentHash) {
		return
	}
	// Single-use: claim the operation_id AFTER authz. A duplicate (existed) is a REPLAY —
	// refuse with NO attach, so a captured take_control cannot open a second lease. Unlike
	// launch, take_control is never redriven; a consumed operation_id stays consumed.
	if gated {
		existed, err := claimer.ClaimOperation(c.OperationID, ActionTakeControl, local)
		if err != nil {
			cc.replyError("take_control: claim operation: " + err.Error())
			return
		}
		if existed {
			cc.replyErrorCode("take_control operation_id already used", CodeStaleApproval)
			return
		}
	}
	// A second lease on this connection auto-detaches the first (mirror handleAttach),
	// so one connection never holds two leases or cross-routes data (F7).
	cc.attMu.Lock()
	prev, prevGen := cc.attSession, cc.attGen
	cc.attMu.Unlock()
	if prev != "" && prev != local {
		cc.srv.releaseLease(cc, prev, prevGen, false, true)
	}
	if err := cc.srv.attach(cc, local); err != nil {
		cc.replyError("take_control: " + err.Error())
		return
	}
	// Record the controller session at the generation attach assigned (attach publishes
	// it via setAttach -> cc.attGen), stamping its lazy-expiry deadline from the caller's
	// requested TTL clamped to the server bounds (never immediately-expired nor unbounded).
	cc.attMu.Lock()
	gen := cc.attGen
	cc.attMu.Unlock()
	// Bind the control-session lifetime to the EARLIEST of three bounds so it can never
	// outlive what the device SIGNED nor the server cap (R7): the server maximum
	// (now+maxControlSessionTTL); the signed command ExpiresAt (always present on the remote
	// tier — requireRemoteAuthz refuses a nil expires_at and verifies *c.ExpiresAt against the
	// signature, so it is device-authenticated, not a relay-forgeable hint); and, when the
	// caller requested one, now+TTLSeconds (the A5-b hint).
	now := cc.srv.now()
	expiry := now.Add(maxControlSessionTTL)
	if c.TTLSeconds > 0 {
		ttl := time.Duration(c.TTLSeconds) * time.Second
		// ttl <= 0 catches an int64 overflow (a huge TTLSeconds wraps the ns multiply to a
		// NEGATIVE duration): an absurdly large request clamps to the server maximum, never
		// to a past expiry, so the session is never immediately-expired (R5).
		if ttl <= 0 || ttl > maxControlSessionTTL {
			ttl = maxControlSessionTTL
		}
		if t := now.Add(ttl); t.Before(expiry) {
			expiry = t
		}
	}
	if c.ExpiresAt != nil && c.ExpiresAt.Before(expiry) {
		expiry = *c.ExpiresAt
	}
	cc.ctlMu.Lock()
	// Re-audit finding A: re-check the sever generation while STILL holding ctlMu — the same
	// lock a sever clears cc.control under. If it advanced since severAtStart, a sever (`off`/
	// revoke) ran concurrently and may have snapshotted its live leases BEFORE this one was
	// published (a silent escape that a later `on` would resume with NO fresh take_control). So
	// FAIL CLOSED: do not publish cc.control, and release the just-established lease below. A
	// fresh take_control — a new device signature over a new single-use gate token — is then
	// required to resume control.
	if cc.srv.severGen.Load() != severAtStart {
		cc.ctlMu.Unlock()
		cc.srv.releaseLease(cc, local, gen, true, true)
		return
	}
	// deviceID is the ALREADY-AUTHENTICATED c.DeviceID (requireRemoteAuthz verified the
	// signature over the tuple that includes it), so controlGateOpen can drop this lease's
	// keystrokes the moment the device is revoked, and handleDeviceRevoke can proactively
	// release exactly the revoked device's leases (C1).
	cc.control = &controlSession{target: local, leaseGen: gen, expiry: expiry, deviceID: c.DeviceID}
	cc.ctlMu.Unlock()
}

// handleTakeControlEnd serves take_control_end (slice A5-b): the caller-scoped teardown
// of its OWN control session. It clears cc.control (shutting the input gate — clause 2
// fail-closed once cc.control is nil) and releases the caller's lease using the session
// + generation it carries, mirroring handleDetach. No device signature is required: a
// caller can only end a session it already holds, and releaseLease's controller==cc +
// generation match is the gate (a delayed old-generation end cannot release a later
// controller's lease, F11).
func (cc *clientConn) handleTakeControlEnd(c Control) {
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	// Shut the input gate ONLY when the end identifies the CURRENT control session (same
	// target + generation). A STALE end carrying an OLD generation (reordered by the
	// untrusted relay) targets a superseded lease, so it must leave the live, newer control
	// session intact: releaseLease already refuses the release on a generation mismatch
	// (F11), and this makes the input-gate side agree so a replayed end can never shut a
	// newer session's keystrokes (R3).
	cc.ctlMu.Lock()
	if cc.control != nil && cc.control.target == local && cc.control.leaseGen == c.Generation {
		cc.control = nil
	}
	cc.ctlMu.Unlock()
	cc.srv.releaseLease(cc, local, c.Generation, true, true)
}

// controlGateOpen is the slice A5-b gate (extended by C1): on the remote tier a keystroke or
// resize reaches the shim ONLY inside a live, authorized control session. Every clause must
// hold: (1) the kill switch is still ON (re-checked here so a mid-session `off` halts input),
// (2) a control session exists (fail-closed default), (3) it has not lazily expired on the
// server clock, (4) the lease-establishing device is STILL registered (C1 — so a device_revoke
// severs this live lease per keystroke, even across the owner/remote Server split), and (5) it
// still targets this connection's current lease (session + generation). Any clause false =>
// drop. It captures the control-session fields under ctlMu and the lease identity under attMu,
// releasing each lock before the caller forwards, so ctlMu is never held across the lease locks
// forwardInput takes.
func (cc *clientConn) controlGateOpen() bool {
	// clause 1 — re-check the kill switch on every keystroke.
	if ks, ok := cc.killSwitch(); ok && !ks.RemoteControlEnabled() {
		return false
	}
	// clause 2 — fail-closed default: capture the (immutable) control session, release ctlMu.
	cc.ctlMu.Lock()
	ctl := cc.control
	cc.ctlMu.Unlock()
	if ctl == nil {
		return false
	}
	// clause 3 — lazy expiry on the server clock.
	if !cc.srv.now().Before(ctl.expiry) {
		return false
	}
	// clause 4 — the lease-establishing device is STILL registered (C1). Re-checked on every
	// keystroke so a device_revoke severs this live lease immediately — the daemon-side
	// guarantee that holds even when the revoke was handled by a DIFFERENT Server sharing the
	// backend registry but not this lease map (the production owner/remote split). Consulted
	// only when the backend can answer device presence (optional, like the kill switch).
	if reg, ok := cc.deviceRegistrar(); ok && !reg.DeviceRegistered(ctl.deviceID) {
		return false
	}
	// clause 5 — still bound to this connection's current lease (session + generation).
	cc.attMu.Lock()
	sess, gen := cc.attSession, cc.attGen
	cc.attMu.Unlock()
	return ctl.target == sess && ctl.leaseGen == gen
}

func (cc *clientConn) handleDetach(c Control) {
	ep, local, ok := ParseID(c.SessionID)
	if !ok || ep != cc.endpointID || !validLocalID(local) {
		cc.replyError("invalid session id")
		return
	}
	// The detach MUST carry the current lease generation: generation 0 is not a
	// wildcard, and a delayed old-generation detach cannot release the current
	// lease (F11).
	if c.Generation == 0 {
		cc.replyError("detach: invalid generation")
		return
	}
	cc.srv.releaseLease(cc, local, c.Generation, true, true)
}

func (cc *clientConn) handleResize(c Control) {
	// Remote tier (slice A5-b): a resize reaches the shim ONLY inside a live, authorized
	// control session (the four-clause gate); any out-of-session resize is dropped. On the
	// remote tier the resize is forwarded on the SAME server-tracked lease identity the gate
	// validated (cc.attSession/cc.attGen), mirroring handleDataIn, so the gated identity and
	// the forwarded identity are identical rather than the (potentially divergent) wire
	// session/generation (R4). The owner tier keeps full interactive trust and its original
	// wire-addressed behavior — the gate applies only on the remote tier. Resize is
	// fire-and-forget, so no reply either way.
	if cc.srv.remoteTier {
		if !cc.controlGateOpen() {
			return
		}
		cc.attMu.Lock()
		local, gen := cc.attSession, cc.attGen
		cc.attMu.Unlock()
		if local == "" {
			return
		}
		cc.srv.forwardResize(cc, local, gen, c.Cols, c.Rows)
		return
	}
	ep, local, ok := ParseID(c.SessionID)
	if !ok || ep != cc.endpointID || !validLocalID(local) {
		return // resize is fire-and-forget; a bad id is simply dropped
	}
	cc.srv.forwardResize(cc, local, c.Generation, c.Cols, c.Rows)
}

func (cc *clientConn) handleSubscribe() {
	cc.subOnce.Do(func() {
		cc.eventQ = make(chan []byte, eventQueueCap)
		// Start the writer BEFORE registering, so the bounded queue is always being
		// drained the moment distribute can see this subscriber — no fill window that
		// could wrongly evict a healthy subscriber. Register BEFORE the ack, so a
		// status change right after subscribe is never lost (F4/L1/S9).
		cc.srv.wg.Add(1)
		go cc.eventWriter()
		cc.srv.subMu.Lock()
		cc.srv.subs[cc] = struct{}{}
		cc.srv.subMu.Unlock()
	})
	cc.replyOK("")
}

// handleJournalRead serves journal_read(from_cursor): it requires the `journal`
// capability negotiated and a JournalBackend, then returns the snapshot+range from
// the cursor (atomic per R-JRN.4) with the boundary cursor and full-resync flag.
func (cc *clientConn) handleJournalRead(c Control) {
	jb, ok := cc.journalBackend()
	if !ok {
		return
	}
	if !cc.allowUnsignedJournalPlaneRead() {
		return
	}
	res, err := jb.JournalReadFrom(c.Cursor)
	if err != nil {
		cc.replyError("journal_read: " + err.Error())
		return
	}
	reply := Control{
		Op:         OpJournalRead,
		EndpointID: cc.endpointID,
		Cursor:     res.Cursor,
		Journal:    res.Events,
		Roster:     res.Roster,
		FullResync: res.FullResync,
	}
	if err := cc.qualifyJournalIdentity(&reply, res.SourceID, res.HistoryGap); err != nil {
		cc.replyError(err.Error())
		return
	}
	if c.JournalMaxBytes <= 0 {
		if err := cc.writeControl(reply); err != nil {
			// WriteFrame rejects an oversized body before writing any bytes. Give an old
			// caller a small, actionable refusal instead of leaving it connected forever
			// awaiting a reply that can never arrive.
			if writeErr := cc.writeControl(Control{
				Op: OpError, EndpointID: cc.endpointID,
				Error: "journal_read response: " + err.Error(),
			}); writeErr != nil {
				cc.close()
			}
		}
		return
	}
	pages, err := journalReadPages(reply, c.JournalMaxBytes, cc.done)
	if err != nil {
		cc.replyError("journal_read: " + err.Error())
		return
	}
	for _, page := range pages {
		if err := cc.writeControl(page); err != nil {
			// A prefix is never a snapshot. Closing makes the gateway discard its local
			// aggregation and retry one new atomic read.
			cc.close()
			return
		}
	}
}

func journalReadPages(reply Control, requested int, done <-chan struct{}) ([]Control, error) {
	max := requested
	if max > wire.MaxFrame-1 {
		max = wire.MaxFrame - 1
	}
	events, roster := reply.Journal, reply.Roster
	reply.Journal, reply.Roster = nil, nil
	var pages []Control
	for ei, ri := 0, 0; ei < len(events) || ri < len(roster) || len(pages) == 0; {
		select {
		case <-done:
			return nil, context.Canceled
		default:
		}
		page := reply
		// Size conservatively with the continuation field present. The final page only
		// gets smaller when this is cleared below.
		page.JournalMore = true
		n := maxJournalPageRecords(page, events[ei:], max)
		page.Journal = events[ei : ei+n]
		ei += n
		if ei == len(events) {
			n = maxRosterPageRecords(page, roster[ri:], max)
			page.Roster = roster[ri : ri+n]
			ri += n
		}
		more := ei < len(events) || ri < len(roster)
		page.JournalMore = more
		body, err := EncodeControl(page)
		if err != nil {
			return nil, err
		}
		if len(body) > max {
			return nil, fmt.Errorf("journal page encoded to %d bytes (limit %d)", len(body), max)
		}
		if more && len(page.Journal) == 0 && len(page.Roster) == 0 {
			return nil, fmt.Errorf("one journal record exceeds page limit %d", max)
		}
		pages = append(pages, page)
	}
	return pages, nil
}

func maxJournalPageRecords(page Control, records []JournalRecord, max int) int {
	page.Journal = nil
	return maxPageRecords(page, records, max, "journal")
}

func maxRosterPageRecords(page Control, records []JournalRecord, max int) int {
	page.Roster = nil
	return maxPageRecords(page, records, max, "roster")
}

// Record sizes are additive, including escaped JSON; never re-encode the backlog to size a page.
func maxPageRecords(page Control, records []JournalRecord, max int, field string) int {
	body, err := EncodeControl(page)
	if err != nil {
		return 0
	}
	remaining := max - len(body) - len(`,"`+field+`":[]`)
	for i, record := range records {
		body, err := json.Marshal(record)
		if err != nil || len(body) > remaining {
			return i
		}
		remaining -= len(body) + 1 // reserve the comma before the next record
	}
	return len(records)
}

// handleJournalSubscribe registers a journal subscriber (journal-capable backend +
// negotiated `journal` cap) and starts its bounded-queue writer, then acks. Journal
// events stream as journal_event frames via the journal fan-out.
func (cc *clientConn) handleJournalSubscribe() {
	if cc.hasCap(CapJournalSourceIdentity) {
		cc.replyError("source-aware journal requires atomic journal_subscribe_from")
		return
	}
	if _, ok := cc.journalBackend(); !ok {
		return
	}
	// C2a: refuse a new subscription when remote control is disabled, so a still-open phone
	// cannot re-arm the journal stream after `off` (the fan-out below also stops streaming to
	// existing subscribers while off — gate at subscribe + on the next event). REMOTE-TIER ONLY
	// (finding B): the owner tier shares the KillSwitch-implementing coreAPI and is never gated.
	if cc.srv.remoteTier && cc.srv.remoteControlDisabled() {
		cc.replyErrorCode("remote control is disabled (kill switch off)", CodeKillSwitch)
		return
	}
	cc.jSubOnce.Do(func() {
		// Bound this subscribe connection's kernel send buffer (see journalSndBuf):
		// caps per-subscriber kernel memory and makes a wedged subscriber block (and
		// be evicted) after a bounded volume. Best-effort — a conn without a settable
		// buffer keeps its default.
		if uc, ok := cc.conn.(interface{ SetWriteBuffer(int) error }); ok {
			_ = uc.SetWriteBuffer(journalSndBuf)
		}
		cc.jEventQ = make(chan []byte, eventQueueCap)
		cc.srv.wg.Add(1)
		go cc.journalWriter()
		cc.srv.jsubMu.Lock()
		cc.srv.jsubs[cc] = struct{}{}
		cc.srv.jsubMu.Unlock()
	})
	cc.replyOK("")
}

// handleJournalSubscribeFrom returns one atomic roster+backlog snapshot, then
// starts the exact live source registered at that boundary. Snapshot pages are
// written before the direct source is drained, so the wire order is deterministic;
// the journal's bounded source closes on overflow and this connection closes with
// it, forcing cursor-based replay instead of a silent gap.
func (cc *clientConn) handleJournalSubscribeFrom(c Control) {
	if !cc.hasCap(CapJournal) || !cc.hasCap(CapJournalSubscribeFrom) {
		cc.replyError("atomic journal subscription capability not negotiated")
		return
	}
	jb, ok := cc.srv.d.(JournalSubscribeFromBackend)
	if !ok {
		cc.replyError("atomic journal subscription not supported by this daemon")
		return
	}
	if !cc.allowUnsignedJournalPlaneRead() {
		return
	}
	res, source, cancel, err := jb.JournalSubscribeFrom(c.Cursor)
	if err != nil {
		cc.replyError("journal_subscribe_from: " + err.Error())
		return
	}
	reply := Control{
		Op: OpJournalSubscribeFrom, EndpointID: cc.endpointID, Cursor: res.Cursor,
		Journal: res.Events, Roster: res.Roster, FullResync: res.FullResync,
	}
	if err := cc.qualifyJournalIdentity(&reply, res.SourceID, res.HistoryGap); err != nil {
		cancel()
		cc.replyError(err.Error())
		return
	}
	max := c.JournalMaxBytes
	if max <= 0 {
		max = wire.MaxFrame - 1
	}
	pages, err := journalReadPages(reply, max, cc.done)
	if err != nil {
		cancel()
		cc.replyError("journal_subscribe_from: " + err.Error())
		return
	}
	started := false
	cc.jSubOnce.Do(func() {
		started = true
		if uc, ok := cc.conn.(interface{ SetWriteBuffer(int) error }); ok {
			_ = uc.SetWriteBuffer(journalSndBuf)
		}
		cc.jEventQ = make(chan []byte, eventQueueCap)
		cc.jDirectMu.Lock()
		cc.jDirectCancel = cancel
		cc.jDirectMu.Unlock()
		cc.srv.jsubMu.Lock()
		cc.srv.jdsubs[cc] = struct{}{}
		cc.srv.jsubMu.Unlock()
		cc.srv.wg.Add(1)
		go cc.journalWriter()
	})
	if !started {
		cancel()
		cc.replyError("journal subscription already active on this connection")
		return
	}
	for _, page := range pages {
		if err := cc.writeControl(page); err != nil {
			cancel()
			cc.close()
			return
		}
	}
	cc.srv.wg.Add(1)
	go cc.journalDirectLoop(source, cancel, res.SourceID)
}

func (cc *clientConn) journalDirectLoop(source <-chan JournalRecord, cancel func(), sourceID string) {
	defer cc.srv.wg.Done()
	defer cancel()
	for {
		select {
		case <-cc.done:
			return
		case rec, ok := <-source:
			if !ok {
				cc.close()
				return
			}
			reply := Control{Op: OpJournalEvent, EndpointID: cc.endpointID, Cursor: rec.Cursor, Journal: []JournalRecord{rec}}
			if err := cc.qualifyJournalIdentity(&reply, sourceID, false); err != nil {
				cc.close()
				return
			}
			body, err := EncodeControl(reply)
			if err != nil {
				cc.close()
				return
			}
			select {
			case cc.jEventQ <- body:
			default:
				cc.close()
				return
			}
		}
	}
}

// allowUnsignedJournalPlaneRead is the kill-switch half of the gate EVERY unsigned read of
// the journal plane rides: journal_read, and -- since the Wave R6 fix-pack (finding B2) --
// interaction_history and interaction_detail.
//
// IT IS ONE FUNCTION BECAUSE IT WAS TWO PLACES AND ONE OF THEM WAS EMPTY. handleJournalRead
// had both gates; the two R6 reads cited it as their precedent in a comment and honored
// NEITHER, so with the kill switch off journal_read refused while interaction_history served
// a user_message's text verbatim and interaction_detail served a full output excerpt. Both
// are the same class of leak -- session content read by a paired device -- and `off` means
// off for all three or it means nothing.
//
// C2a: blank the journal when remote control is disabled. REMOTE-TIER ONLY (finding B): the
// owner tier shares the KillSwitch-implementing coreAPI and must never be gated.
func (cc *clientConn) allowUnsignedJournalPlaneRead() bool {
	if cc.srv.remoteTier && cc.srv.remoteControlDisabled() {
		cc.replyErrorCode("remote control is disabled (kill switch off)", CodeKillSwitch)
		return false
	}
	return true
}

// journalBackend returns the backend's JournalBackend if journal ops are available
// to this connection (negotiated `journal` cap AND a journal-capable backend),
// replying with an error refusal otherwise (R-PROT.1: an unnegotiated op is refused).
func (cc *clientConn) journalBackend() (JournalBackend, bool) {
	if !cc.hasCap(CapJournal) {
		cc.replyError("journal capability not negotiated")
		return nil, false
	}
	jb, ok := cc.srv.d.(JournalBackend)
	if !ok {
		cc.replyError("journal not supported by this daemon")
		return nil, false
	}
	return jb, true
}

// handleTerminalSubscribe serves the A7 F2 remote terminal peek: a READ-ONLY window onto a
// session's screen. It renders the session server-side (daemon.RenderTerminalView over a read-only
// tap) and streams sanitized OpTerminalSnapshot frames — the phone's ONLY terminal view. It is
// SECURITY-CRITICAL and read-only on three independent layers: (1) this handler NEVER forwards
// input; (2) RenderTerminalView only reads the stream; (3) the backend's tap is read-only
// (Input/Resize no-ops). It NEVER supersedes the local controller — the tap is a separate
// upstream subscriber, not the interactive lease/pump — so a peek cannot touch the owner's
// generation.
//
// Gate order is load-bearing. The kill switch is the FIRST gate, fail-closed: terminal content
// is more sensitive than journal metadata, so `swarm remote off` must BLANK the phone (refuse
// with CodeKillSwitch before opening any tap or streaming a frame) even for this read. Then the
// remote-gateway capability + a TerminalTapper backend are required (mirrors journalBackend()).
// A second terminal_subscribe on the same connection cancels the first (one peek per conn,
// mirroring handleAttach's one lease per conn); the render goroutine's ctx is bound to the
// connection lifetime, so a dropped conn cancels the peek and closes its tap.
func (cc *clientConn) handleTerminalSubscribe(c Control) {
	local, ok := cc.resolveSession(c)
	if !ok {
		return
	}
	// FIRST GATE (fail-closed): a disabled remote-control kill switch blanks the phone —
	// refuse before any tap is opened or a single frame is streamed (R-KS.1). A valid peek
	// must never survive `swarm remote off`. REMOTE-TIER ONLY (ADR-010 A3, mirroring the
	// journal fan-out's finding-B scoping): the owner tier shares the KillSwitch-implementing
	// coreAPI, and the switch is the REMOTE tier's master override, so it must never blank
	// the owner's own view of the owner's own machine.
	if !cc.peekGateOpen() {
		cc.replyErrorCode("remote control is disabled (kill switch off)", CodeKillSwitch)
		return
	}
	// SECOND GATE (fail-closed): the SESSION's own capability record (ADR-017 T2-c). It
	// runs AFTER the kill switch and BEFORE the tap, both deliberately: after, so the
	// master override still answers first with its own code; before, because a tap opened
	// and then closed has already read the session. It is remote-tier only, inheriting
	// peekGateOpen's scoping so the owner's view of the owner's own machine is untouched.
	if !cc.terminalWatchAllowed(local) {
		cc.replyErrorCode("terminal_subscribe: this session's capability record does not permit a terminal view", CodeCapabilityRefused)
		return
	}
	// The INCARNATION this peek is for, read from the same record the gate above just
	// consulted and BEFORE any tap is opened -- so the screen and the gate name the same
	// incarnation by construction rather than by two lookups happening to agree (T8-a).
	instance := cc.terminalWatchInstance(local)
	tt, ok := cc.terminalTapper()
	if !ok {
		return
	}
	sub, err := tt.TerminalTap(local)
	if err != nil {
		cc.replyError("terminal_subscribe: " + err.Error())
		return
	}
	cc.replyOK("")

	// One peek per connection: a second terminal_subscribe cancels the first (mirrors
	// handleAttach's one-lease-per-conn), so a connection never runs two render loops.
	// peekGen tags this peek so its render goroutine, on exit, only acts (signal/clear) if
	// it is STILL the current peek — a superseding second peek must not be disturbed.
	ctx, cancel := context.WithCancel(context.Background())
	cc.peekMu.Lock()
	prev := cc.peekCancel
	cc.peekGen++
	myGen := cc.peekGen
	cc.peekCancel = cancel
	cc.peekMu.Unlock()
	if prev != nil {
		prev()
	}

	// stillAllowed is the render loop's per-tick liveness gate: an idle REMOTE peek (no
	// output) must terminate PROMPTLY once the kill switch flips OFF, not linger until the
	// conn drops (Blocker 1a). A backend with no kill switch — and an owner-tier peek, which
	// the switch does not govern — is always allowed.
	// ADR-017 T4-b / T6-e widen it from the kill switch ALONE to the kill switch AND the
	// session's capability record, on the tick that already exists: a session degraded,
	// revoked or replaced mid-peek must stop on the loop's own clock, not at whichever
	// trigger the phone next happens to send. The phone may be gone; that is the case the
	// per-tick poll exists for.
	stillAllowed := func() bool { return cc.peekGateOpen() && cc.terminalWatchAllowed(local) }

	cc.srv.wg.Add(1)
	go func() {
		defer cc.srv.wg.Done()
		defer cancel()                     // stop the ctx-watcher below when the render loop returns
		defer func() { _ = sub.Close() }() // read-only tap released on exit (drops this peek's upstream ref)
		// Bind the render ctx to the connection lifetime: a dropped conn (or a superseding
		// second peek) cancels the loop, which returns promptly on ctx.Done().
		go func() {
			select {
			case <-cc.done:
				cancel()
			case <-ctx.Done():
			}
		}()
		// Emit the LOCAL session id (the gateway namespaces at egress). NEVER forward input
		// from this path — it is read-only.
		//
		// THE VERSIONED LOOP IS THE ONLY LOOP (ADR-017 T4-a, closing review finding 5).
		// This used to call `RenderTerminal`, which ran the same loop and then DISCARDED the
		// epoch, the revision and the reset marker and passed instance "" -- so the fields
		// T4-a/T8-a define were minted on every emission and never left the machine. A phone
		// watching a session REPLACED under the same id then read the new incarnation as a
		// seamless continuation of the old screen.
		//
		// The instance is read from the session's own capability record, which is the same
		// record the per-tick and per-emission gates re-read, so the screen and the gate name
		// the same incarnation by construction rather than by two lookups agreeing.
		daemon.RenderTerminalView(ctx, local, instance, sub, stillAllowed, func(r daemon.TerminalView) {
			// Re-check the kill switch before EVERY emission (A7 C): the FIRST gate only
			// covers subscribe time, so `swarm remote off` (or revoking the last device)
			// mid-peek must BLANK an established REMOTE peek. A disabled switch cancels the
			// render ctx — the loop returns and the deferred sub.Close releases the tap.
			// Mirrors controlGateOpen clause 1 (the switch is re-checked on every keystroke).
			if !cc.peekGateOpen() {
				cancel()
				return
			}
			// And the SESSION's capability record, re-read before every emission for the
			// same reason and on the same discipline (ADR-017 T6-e). A gate checked only
			// at subscribe time has the kill switch's own hole one field over: a session
			// degraded, revoked or replaced mid-stream keeps streaming until the phone
			// happens to send something.
			if !cc.terminalWatchAllowed(local) {
				cancel()
				return
			}
			// Clip the sanitized render to the phone-viewport bound BEFORE encoding (A7 J), so
			// a large grid (up to maxDim square, forwardResize-reachable) can never encode past
			// wire.MaxFrame -- both bodies below carry these same clipped lines, and an
			// oversized frame would fail writeFrameDeadline with wire.ErrFrameTooLarge, hitting
			// the write-error arm below: the render loop is cancelled and the peek ends (not a
			// silent drop). SnapText already sanitized
			// every line; clipping only bounds their count/width, never weakening sanitization.
			lines, cols, rows := clipPeek(r.Lines, r.Cols, r.Rows)
			// BOTH BODIES, ONE FRAME. `Terminal` is the legacy body T4 keeps on the wire
			// unchanged, so a pre-R8 gateway reads exactly what it always read; `TerminalView`
			// is the versioned one, and a gateway that understands it prefers it. Sending them
			// together is what makes the versioned fields reachable without moving a profile
			// version -- ADR-016's profile-version coordination is parked, and racing that
			// struct to ship an epoch would be the larger change, not the smaller one.
			body, err := EncodeControl(Control{
				Op:         OpTerminalSnapshot,
				EndpointID: cc.endpointID,
				Terminal: &TerminalSnapshot{
					Session: r.Session,
					Lines:   lines,
					Cols:    cols,
					Rows:    rows,
				},
				TerminalView: &TerminalViewV1{
					Session:         r.Session,
					SessionInstance: r.SessionInstance,
					ViewEpoch:       r.ViewEpoch,
					Revision:        r.Revision,
					Reset:           r.Reset,
					Cols:            cols,
					Rows:            rows,
					Lines:           lines,
					RenderedAt:      r.RenderedAt,
				},
			})
			if err != nil {
				return
			}
			// Terminate the renderer on the FIRST write error (A7 #7): a readable-but-
			// unwritable conn otherwise stalls pumpWriteTimeout per frame forever, pinning the
			// renderer and its tap. Cancelling the ctx stops the loop and releases the tap
			// within a bound (the deferred sub.Close runs when RenderTerminalView returns).
			if err := cc.writeFrameDeadline(wire.TControl, body); err != nil {
				cancel()
				return
			}
		})
		// The render loop returned (idle kill-switch termination, stream end, or a write
		// error). SIGNAL the gateway so its RunTerminal returns and reconnects instead of
		// polling the now-silent conn forever (Blocker 1b) — but ONLY if this is still the
		// current peek. A superseding second peek on this same conn has taken it over, so a
		// stale signal here would break the live newer peek; skip it in that case.
		cc.peekMu.Lock()
		current := cc.peekGen == myGen
		if current {
			cc.peekCancel = nil
		}
		cc.peekMu.Unlock()
		if current {
			cc.sendPeekEnded(local)
		}
	}()
}

// sendPeekEnded tells a peeking gateway that its terminal peek has ended (idle kill-switch
// termination, stream end, or write error), so Gateway.RunTerminal returns on the OpError
// instead of polling the silent connection forever (Blocker 1b). Best-effort and deadline-
// bounded: if the conn is already gone the write just fails, which is harmless.
func (cc *clientConn) sendPeekEnded(local string) {
	body, err := EncodeControl(Control{
		Op:         OpError,
		EndpointID: cc.endpointID,
		SessionID:  NamespacedID(cc.endpointID, local),
		Error:      "terminal peek ended",
	})
	if err != nil {
		return
	}
	_ = cc.writeFrameDeadline(wire.TControl, body)
}

// cancelPeek cancels this connection's in-flight terminal peek, if any (C1): a device_revoke
// terminates the peek's render loop (RenderTerminalView returns on ctx.Done), which releases its
// read-only tap and signals the gateway the peek ended. The CancelFunc is idempotent, so a
// concurrent conn-drop or superseding peek that also cancels is harmless.
func (cc *clientConn) cancelPeek() {
	cc.peekMu.Lock()
	cancel := cc.peekCancel
	cc.peekMu.Unlock()
	if cancel != nil {
		cancel()
	}
}

// clipPeek bounds an already-sanitized peek render to at most maxPeekRows lines of at most
// maxPeekCols runes each, returning the clipped lines and clipped dimensions so the encoded
// OpTerminalSnapshot frame -- carrying the clipped grid in BOTH its bodies since R8 (legacy
// Terminal plus versioned TerminalView), worst case ~2 x 200 x 300 x 6 B ~= 0.7 MiB -- stays
// under wire.MaxFrame's 1 MiB (A7 J); an oversized encode would surface as WriteFrame's
// wire.ErrFrameTooLarge and cancel the render loop, never a silent drop. SnapText ran upstream, so this
// only bounds line count/width — it NEVER alters sanitization. The common case (a grid within
// the bound) returns the input unchanged; only an oversized grid pays the copy/truncation.
func clipPeek(lines []string, cols, rows int) ([]string, int, int) {
	if len(lines) <= maxPeekRows && cols <= maxPeekCols {
		return lines, cols, rows // within the viewport bound: nothing to clip
	}
	if len(lines) > maxPeekRows {
		lines = lines[:maxPeekRows]
		rows = maxPeekRows
	}
	if cols > maxPeekCols {
		cols = maxPeekCols
	}
	out := make([]string, len(lines))
	for i, line := range lines {
		// A line's byte length is an upper bound on its rune count, so a short line needs no
		// rune decode; only a line wider than the cap is truncated at the rune boundary.
		if len(line) <= maxPeekCols {
			out[i] = line
			continue
		}
		if rs := []rune(line); len(rs) > maxPeekCols {
			out[i] = string(rs[:maxPeekCols])
		} else {
			out[i] = line
		}
	}
	return out, cols, rows
}

// terminalTapper returns the backend's TerminalTapper if terminal_subscribe is available to
// this connection (negotiated remote-gateway cap AND a tapping backend), replying with an
// error refusal otherwise (mirrors journalBackend()).
func (cc *clientConn) terminalTapper() (TerminalTapper, bool) {
	// The negotiated remote-gateway capability is a REMOTE-tier precondition (ADR-010 A3):
	// an owner-tier connection on the main socket already holds full daemon power by
	// ADR-004's v1 trust model, so `swarm peek` needs no capability to look at the owner's
	// own screen. The BACKEND requirement below is not authorization and stays for both
	// tiers — a daemon that cannot tap must refuse, not leave the caller waiting.
	if cc.srv.remoteTier && !cc.hasCap(CapRemoteGateway) {
		cc.replyError("remote gateway capability not negotiated")
		return nil, false
	}
	tt, ok := cc.srv.d.(TerminalTapper)
	if !ok {
		cc.replyError("terminal_subscribe not supported by this daemon")
		return nil, false
	}
	return tt, true
}

// handleDeviceList serves device_list (slice A3.1): the backend's full
// paired-device roster (R-DEV.1). It is a READ, so no requireRemoteAuthz gate
// applies — only the negotiated `pairing` capability plus a DeviceLister backend.
func (cc *clientConn) handleDeviceList() {
	dl, ok := cc.deviceLister()
	if !ok {
		return
	}
	_ = cc.writeControl(Control{Op: OpDeviceList, EndpointID: cc.endpointID, Devices: dl.ListDevices()})
}

// deviceLister returns the backend's DeviceLister if device_list is available to
// this connection (negotiated `pairing` cap AND a device-listing backend),
// replying with an error refusal otherwise (mirrors journalBackend()).
func (cc *clientConn) deviceLister() (DeviceLister, bool) {
	if !cc.hasCap(CapPairing) {
		cc.replyError("pairing capability not negotiated")
		return nil, false
	}
	dl, ok := cc.srv.d.(DeviceLister)
	if !ok {
		cc.replyError("device_list not supported by this daemon")
		return nil, false
	}
	return dl, true
}

// handlePairStart serves the owner-tier pair_start (slice A3.3-bc, ADR-007
// amendment "Pairing host: Option A"). Gate order is load-bearing: pairing is
// owner-tier only, so a remote-tier connection is refused not_authorized BEFORE the
// host is ever consulted (mirrors handleAttach's remote-tier refusal); then the
// negotiated `pairing` cap is required; then the backend must implement PairingHost.
//
// It drives the anti-MITM SAS gate fail-closed: the pairing ctx is derived from the
// CONNECTION lifetime, so a disconnect cancels it and the in-flight confirm returns
// a non-nil error (a decline) rather than hanging. BeginPairing returns the PairView
// synchronously (replied as pair_start) and runs the handshake in a background
// goroutine that calls confirm at the SAS gate (pushed as pair_pending, blocking for
// the matching pair_confirm or ctx cancel) and result at the terminal outcome
// (pushed as pair_result). Only ONE pairing is in flight per connection.
func (cc *clientConn) handlePairStart(c Control) {
	// Owner-tier only: fail closed on the remote tier before consulting the host
	// (mirrors handleAttach's remote-tier refusal).
	if cc.srv.remoteTier {
		cc.replyErrorCode("pairing is owner-tier only", CodeNotAuthorized)
		return
	}
	if !cc.hasCap(CapPairing) {
		cc.replyError("pairing capability not negotiated")
		return
	}
	host, ok := cc.srv.d.(PairingHost)
	if !ok {
		cc.replyError("pairing not supported by this daemon")
		return
	}

	ctx, cancel := context.WithCancel(context.Background())
	ps := &pairSession{confirm: make(chan bool, 1), cancel: cancel}

	cc.pairMu.Lock()
	if cc.pair != nil { // one pairing in flight per connection
		cc.pairMu.Unlock()
		cancel()
		cc.replyError("pairing already in progress")
		return
	}
	cc.pair = ps
	cc.pairMu.Unlock()

	// Fail-closed wiring: a dropped connection closes cc.done, which cancels the
	// pairing ctx so an in-flight confirm returns ctx.Err() (a decline). The
	// goroutine also exits when the pairing ends normally (result -> cancel).
	go func() {
		select {
		case <-cc.done:
			cancel()
		case <-ctx.Done():
		}
	}()

	var req PairStartReq
	if c.Pairing != nil {
		req = PairStartReq{Capability: c.Pairing.Capability, TTLSeconds: c.Pairing.TTLSeconds}
	}

	// confirm pushes the SAS gate (pair_pending) to THIS connection, then blocks for
	// the matching pair_confirm — or, if the connection drops, ctx cancel makes it
	// fail closed (false, non-nil err). Writes use the connection's thread-safe path.
	confirm := func(sas []string, deviceName string) (bool, error) {
		ps.mu.Lock()
		rvz := ps.rvz
		ps.mu.Unlock()
		_ = cc.writeControl(Control{Op: OpPairPending, EndpointID: cc.endpointID,
			Pairing: &PairingControl{SAS: sas, DeviceName: deviceName, RendezvousID: rvz}})
		select {
		case allow := <-ps.confirm:
			return allow, nil
		case <-ctx.Done():
			return false, ctx.Err()
		}
	}

	// result pushes the terminal outcome (pair_result) and ends the pairing: success
	// carries the device identity; failure carries no device and the CAUSE.
	//
	// The cause is the whole of ADR-007 B71(1). This closure used to drop r.Err on the
	// floor and push a nil Pairing, so a declined SAS, an expired window, a spent code and
	// a relay-consent abandonment arrived at the owner's terminal as one identical "not
	// paired" -- during the ceremony every tester performs first, with nothing to act on.
	// What crosses is a code from PairFailure's closed vocabulary, never r.Err's text:
	// this path parses attacker-influenced bytes, and a code carries none of them.
	result := func(r PairResult) {
		cc.clearPairing(ps)
		p := &PairingControl{}
		if r.Err == nil {
			p.DeviceID, p.Name, p.Capability = r.DeviceID, r.Name, r.Capability
		} else {
			p.Failure = string(classifyPairFailure(r.Err))
		}
		_ = cc.writeControl(Control{Op: OpPairResult, EndpointID: cc.endpointID, Pairing: p})
	}

	view, err := host.BeginPairing(ctx, req, confirm, result)
	if err != nil {
		cc.clearPairing(ps)
		cc.replyError("pair_start: " + err.Error())
		return
	}
	ps.mu.Lock()
	ps.rvz = view.RendezvousID
	ps.mu.Unlock()
	// The pair_start reply and the pair_pending push race (this goroutine vs the
	// host's background goroutine); both go through writeMu, so they are serialized
	// and the test classifies the two frames by Op.
	_ = cc.writeControl(Control{Op: OpPairStart, EndpointID: cc.endpointID,
		Pairing: &PairingControl{QR: view.QR, RendezvousID: view.RendezvousID,
			ExpiresAt: view.ExpiresAt, ShortCode: view.ShortCode}})
}

// handlePairConfirm routes a pair_confirm's decision to this connection's in-flight
// pairing's blocked confirm closure (a cap-1 channel, non-blocking send). No pairing
// in flight -> error.
func (cc *clientConn) handlePairConfirm(c Control) {
	cc.pairMu.Lock()
	ps := cc.pair
	cc.pairMu.Unlock()
	if ps == nil {
		cc.replyError("no pairing in flight")
		return
	}
	allow := c.Pairing != nil && c.Pairing.Allow
	select {
	case ps.confirm <- allow:
	default: // already decided/cancelled: drop the duplicate
	}
}

// clearPairing releases this connection's in-flight pairing slot (if ps still holds
// it) and cancels its ctx, so the connection-lifetime canceller goroutine exits.
func (cc *clientConn) clearPairing(ps *pairSession) {
	cc.pairMu.Lock()
	if cc.pair == ps {
		cc.pair = nil
	}
	cc.pairMu.Unlock()
	ps.cancel()
}

// handlePolicyQuery serves policy_query (slice A3.1): the backend's configured
// remote launch policy (allowed cwd roots, R-POL.3). It is a READ, so no
// requireRemoteAuthz gate applies — only the negotiated `policy` capability plus a
// PolicyDescriber backend.
func (cc *clientConn) handlePolicyQuery() {
	pd, ok := cc.policyDescriber()
	if !ok {
		return
	}
	pv := pd.DescribePolicy()
	_ = cc.writeControl(Control{Op: OpPolicyQuery, EndpointID: cc.endpointID, Policy: &pv})
}

// policyDescriber returns the backend's PolicyDescriber if policy_query is
// available to this connection (negotiated `policy` cap AND a policy-describing
// backend), replying with an error refusal otherwise (mirrors journalBackend()).
func (cc *clientConn) policyDescriber() (PolicyDescriber, bool) {
	if !cc.hasCap(CapPolicy) {
		cc.replyError("policy capability not negotiated")
		return nil, false
	}
	pd, ok := cc.srv.d.(PolicyDescriber)
	if !ok {
		cc.replyError("policy_query not supported by this daemon")
		return nil, false
	}
	return pd, true
}

// journalWriter drains this subscriber's bounded journal queue (pre-encoded frame
// bodies) to the socket. A wedged subscriber (one not draining its socket) blocks
// the writer on a full kernel buffer, backs its queue up to eventQueueCap, and is
// evicted by the fan-out on the next overflow; the close then unblocks this write
// with an error and the goroutine exits.
func (cc *clientConn) journalWriter() {
	defer cc.srv.wg.Done()
	for {
		select {
		case <-cc.done:
			return
		case body := <-cc.jEventQ:
			if err := cc.writeFrame(wire.TControl, body); err != nil {
				cc.close()
				return
			}
		}
	}
}

func (cc *clientConn) handleDataIn(payload []byte) {
	// Remote tier (slice A5-b): a raw input frame reaches the shim ONLY inside a live,
	// authorized control session (the four-clause gate) — this is the keystroke-injection
	// vector, so every out-of-session frame is dropped. The owner tier keeps full
	// interactive trust — the gate applies only on the remote tier, so the path below is
	// unchanged there.
	if cc.srv.remoteTier && !cc.controlGateOpen() {
		return
	}
	cc.attMu.Lock()
	local, gen := cc.attSession, cc.attGen
	cc.attMu.Unlock()
	if local == "" {
		return // no attach: stray data frame, demuxed and dropped (server survives)
	}
	cc.srv.forwardInput(cc, local, gen, payload)
}

// eventWriter drains this subscriber's bounded queue to the socket; a write error
// (including one provoked by a disconnect) tears the subscriber down. Each
// queued value is already an encoded TControl body (distribute marshals it
// once, R3.3.1), so this just frames and writes it.
func (cc *clientConn) eventWriter() {
	defer cc.srv.wg.Done()
	for {
		select {
		case <-cc.done:
			return
		case body := <-cc.eventQ:
			if err := cc.writeFrame(wire.TControl, body); err != nil {
				cc.close()
				return
			}
		}
	}
}

func (cc *clientConn) cleanup() {
	cc.jDirectMu.Lock()
	if cc.jDirectCancel != nil {
		cc.jDirectCancel()
		cc.jDirectCancel = nil
	}
	cc.jDirectMu.Unlock()
	cc.attMu.Lock()
	local := cc.attSession
	cc.attMu.Unlock()
	if local != "" {
		cc.srv.releaseLease(cc, local, 0, false, false) // client EOF releases the lease regardless of gen (P-4/L3)
	}
	cc.srv.removeConn(cc)
	cc.close()
}

func (cc *clientConn) close() {
	cc.closeOnce.Do(func() {
		close(cc.done)
		_ = cc.conn.Close()
	})
}

// resolveSession validates a session-scoped op's namespaced id: it must parse,
// belong to this endpoint, and carry a path-safe local id — else the op is
// refused before any DaemonAPI call (E6.6/E6.8).
func (cc *clientConn) resolveSession(c Control) (string, bool) {
	ep, local, ok := ParseID(c.SessionID)
	if !ok || ep != cc.endpointID || !validLocalID(local) {
		cc.replyError("invalid session id")
		return "", false
	}
	return local, true
}

func (cc *clientConn) stampView(m persist.Meta, group status.Group) *SessionView {
	view := cc.srv.stampView(cc.endpointID, m, group, cc.srv.remoteControlled(m.ID), cc.srv.supervisionPending(m.ID), cc.srv.remoteActivityAt(m.ID))
	if !cc.hasCap(CapOpenCodeObservation) {
		view.OpenCode = nil
	}
	return view
}

func (s *Server) stampView(endpointID string, m persist.Meta, group status.Group, remoteControlled, supervisionPending bool, remoteActivityAt time.Time) *SessionView {
	view := stampView(endpointID, m, group, remoteControlled, supervisionPending, remoteActivityAt)
	if s.remoteTier {
		return view
	}
	view.WorkerParentInputHash = m.WorkerParentInputHash
	view.WorkerDiscussion, view.WorkerAttempt, view.WorkerInstance = m.WorkerDiscussion, m.WorkerAttempt, m.WorkerInstance
	if m.Role == "manager" && m.Status.Process == status.ProcessExited {
		view.ManagerExitCode, view.ManagerExitSignal = m.ExitCode, m.ManagerExitSignal
	}
	if source, ok := s.d.(OwnerSessionCapabilitySource); ok {
		if caps, present := source.OwnerSessionCapabilities(m.ID, m.ShimPID, m.ShimStartTime); present && caps.Validate() == nil {
			if m.Status.Process != status.ProcessRunning || m.ResumeError != "" || caps.Provider != m.AgentType {
				caps.NativeOwnerInput = false
			}
			view.Capabilities = &caps
		}
	} else if source, ok := s.d.(SessionCapabilityLookup); ok {
		if caps, present := source.SessionCapabilities(m.ID); present && caps.Validate() == nil {
			// Only the instance-bound owner lookup can qualify a native input hint.
			caps.NativeOwnerInput = false
			view.Capabilities = &caps
		}
	}
	if source, ok := s.d.(OpenCodeObservationBackend); ok {
		if native, present := source.OpenCodeObservation(m.ID); present {
			view.OpenCode = &native
		}
	}
	if source, ok := s.d.(ContextGuardViewBackend); ok {
		if guard, present := source.ContextGuardView(m.ID); present {
			view.ContextGuard = &guard
		}
	}
	return view
}

// stampView builds one general-view row (V-4) for the given endpoint id. It is
// a free function (not just a *clientConn method) so distribute can stamp a
// SHARED view once for every subscriber on a stable endpoint id (R3.3.1)
// without needing a specific connection.
func stampView(endpointID string, m persist.Meta, group status.Group, remoteControlled, supervisionPending bool, remoteActivityAt time.Time) *SessionView {
	// The zero time means "no message in the daemon's window" and must leave the field
	// ABSENT, not present-and-zero: encoding/json does not omit a zero time.Time, so a value
	// here would put "0001-01-01T00:00:00Z" onto every row of every roster frame.
	var sentAt *time.Time
	if !remoteActivityAt.IsZero() {
		at := remoteActivityAt
		sentAt = &at
	}
	return &SessionView{
		Role: m.Role, ManagerConversationID: m.ManagerConversationID,
		RosterHidden:       m.RosterHidden,
		EndpointID:         endpointID,
		ID:                 NamespacedID(endpointID, m.ID),
		Agent:              m.AgentType,
		Name:               m.Name, // P2: carry the persisted label; "" degrades to Agent at display
		Tag:                m.Tag,
		ScheduledCompleted: m.ScheduledCompleted,
		Cwd:                m.Cwd,
		Status:             m.Status,
		Group:              group,
		GroupEnteredAt:     m.EffectiveGroupEnteredAt(),
		LastActivity:       m.LastActivity,
		CreatedAt:          m.CreatedAt,
		// Summary (V-4 one-line last-output) is derived from the session's grid by
		// the status engine (Epic 7/10), which persist.Meta does not yet carry. Left
		// "" until then rather than presented as a stale/empty live summary (F12).
		Summary: "",
		// ADR-010 D4: carry the persisted lineage onto every view, so both the list
		// snapshot and the subscribe stream show where a session came from.
		SpawnedFrom: m.SpawnedFrom,
		SpawnIntent: m.SpawnIntent,
		// The degraded-backend reason (persist.Meta.BackendPlanError): "" is healthy.
		BackendPlanError: m.BackendPlanError,
		ResumeError:      m.ResumeError,
		// nx44.7: not persisted -- the controller lease is live daemon state, sampled
		// by the caller at stamp time.
		RemoteControlled: remoteControlled,
		// The instant behind the board's words: "phone sent 09:41" (conversation surface,
		// Wave G item G.2). Sampled at stamp time exactly like RemoteControlled, and already
		// horizon-bounded by its source, so this layer holds no clock.
		RemoteActivityAt: sentAt,
		// ADR-010 Amendment 3 C5: the mode is persisted, the pending event is live
		// supervisor state sampled by the caller exactly like RemoteControlled.
		Supervision:        m.Supervision,
		SupervisionPending: supervisionPending,
	}
}

func (cc *clientConn) setAttach(local string, gen uint64) {
	cc.attMu.Lock()
	cc.attSession = local
	cc.attGen = gen
	cc.attMu.Unlock()
}

func (cc *clientConn) clearAttach(local string) {
	cc.attMu.Lock()
	if cc.attSession == local {
		cc.attSession = ""
		cc.attGen = 0
	}
	cc.attMu.Unlock()
}

// sendDetach tells the client its lease on local ended, so its Frames() channel
// closes (the "you lost the lease" signal). Best-effort and deadline-bounded, so
// a wedged superseded controller can never block the supersede path (F3).
func (cc *clientConn) sendDetach(local string) {
	body, err := EncodeControl(Control{Op: OpDetach, EndpointID: cc.endpointID, SessionID: NamespacedID(cc.endpointID, local)})
	if err != nil {
		return
	}
	_ = cc.writeFrameDeadline(wire.TControl, body)
}

func (cc *clientConn) writeControl(c Control) error {
	body, err := EncodeControl(c)
	if err != nil {
		return err
	}
	return cc.writeFrame(wire.TControl, body)
}

func (cc *clientConn) writeFrame(typ wire.Type, payload []byte) error {
	cc.writeMu.Lock()
	defer cc.writeMu.Unlock()
	return wire.WriteFrame(cc.conn, typ, payload)
}

// writeFrameBy writes one frame under an absolute deadline, then clears the
// deadline so other writers on the connection are unaffected. A shared deadline
// across a chunked snapshot bounds the whole send (not per-chunk); a wedged
// controller fails here at the deadline, so the pump/supersede/detach never block
// (F3).
func (cc *clientConn) writeFrameBy(typ wire.Type, payload []byte, deadline time.Time) error {
	cc.writeMu.Lock()
	defer cc.writeMu.Unlock()
	_ = cc.conn.SetWriteDeadline(deadline)
	err := wire.WriteFrame(cc.conn, typ, payload)
	_ = cc.conn.SetWriteDeadline(time.Time{})
	return err
}

// writeFrameDeadline writes one frame under a fresh pumpWriteTimeout (used for
// each independent live frame).
func (cc *clientConn) writeFrameDeadline(typ wire.Type, payload []byte) error {
	return cc.writeFrameBy(typ, payload, time.Now().Add(pumpWriteTimeout()))
}

// Every reply below echoes the request's operation_id (cc.opID). The REFUSAL paths matter
// as much as the success one: a phone with two ops in flight that receives an untagged
// refusal can neither retry the right op nor mark the right one failed.
func (cc *clientConn) replyError(msg string) {
	cc.logRefusal(msg)
	_ = cc.writeControl(Control{Op: OpError, EndpointID: cc.endpointID, OperationID: cc.opID, Error: msg})
}

// replyErrorCode is replyError carrying a machine-readable refusal code (R-PROT.7).
func (cc *clientConn) replyErrorCode(msg string, code ErrorCode) {
	cc.logRefusal(msg)
	_ = cc.writeControl(Control{Op: OpError, EndpointID: cc.endpointID, OperationID: cc.opID, Error: msg, ErrorCode: code})
}

// logRefusal writes a refused launch (handoffs and resumes included) to the daemon log:
// the client is often a TUI banner, which leaves no other trace (A4).
func (cc *clientConn) logRefusal(msg string) {
	if req := cc.launch; req != nil {
		log.Printf("protocol: launch refused agent=%s name=%q handoff_from=%q resume_from=%q: %s", req.Agent, req.Name, req.Options[OptionHandoffFrom], req.Options[OptionResumeFrom], msg)
	}
}

func (cc *clientConn) replyOK(sessionID string) {
	_ = cc.writeControl(Control{Op: OpOK, EndpointID: cc.endpointID, OperationID: cc.opID, SessionID: sessionID})
}

// hasCap reports whether cap was negotiated for this connection.
func (cc *clientConn) hasCap(cap string) bool {
	for _, c := range cc.caps {
		if c == cap {
			return true
		}
	}
	return false
}

// requireOperationID enforces the remote-tier rule that every remote mutating op
// carries an operation_id (R-IDP.1/A4): on the remote tier a missing operation_id is
// refused with invalid_field before any action. On the main (owner) tier it is a
// no-op. Returns false when the caller must stop (already replied).
func (cc *clientConn) requireOperationID(c Control) bool {
	if cc.srv.remoteTier && c.OperationID == "" {
		cc.replyErrorCode("remote mutating op requires operation_id", CodeInvalidField)
		return false
	}
	return true
}

// deviceAuthenticator returns the backend's DeviceAuthenticator if it implements one.
func (cc *clientConn) deviceAuthenticator() (DeviceAuthenticator, bool) {
	da, ok := cc.srv.d.(DeviceAuthenticator)
	return da, ok
}

// killSwitch returns the backend's KillSwitch if it implements one.
func (cc *clientConn) killSwitch() (KillSwitch, bool) {
	ks, ok := cc.srv.d.(KillSwitch)
	return ks, ok
}

// peekGateOpen reports whether the remote-control kill switch permits this connection's
// terminal peek — at subscribe time, on every render tick, and before every emission.
// It governs the REMOTE tier only (ADR-010 A3): `swarm remote off` is the remote tier's
// master override, and an owner-tier caller on the main socket is already authorized by
// ADR-004's filesystem trust model, so the switch must never blank the owner's own view.
// A backend that exposes no kill switch is never disabled (behavior unchanged).
func (cc *clientConn) peekGateOpen() bool {
	if !cc.srv.remoteTier {
		return true
	}
	ks, ok := cc.killSwitch()
	return !ok || ks.RemoteControlEnabled()
}

// deviceRegistrar returns the backend's DeviceRegistrar if it implements one (C1): the
// per-keystroke device-presence check controlGateOpen consults so a revoked device's live
// lease severs immediately.
func (cc *clientConn) deviceRegistrar() (DeviceRegistrar, bool) {
	reg, ok := cc.srv.d.(DeviceRegistrar)
	return reg, ok
}

// launchPolicy returns the backend's LaunchPolicy if it implements one (R-POL.3).
func (cc *clientConn) launchPolicy() (LaunchPolicy, bool) {
	lp, ok := cc.srv.d.(LaunchPolicy)
	return lp, ok
}

// requireRemoteAuthz is the single choke point for a remote mutating op (R-POL.9): it
// gates launch/kill/delete before any side effect. On the owner (main) tier it is a
// no-op — local connections keep full trust (R-POL.1). On the remote tier it enforces,
// in order: operation_id present (R-IDP.1); the backend exposes a DeviceAuthenticator
// (else FAIL CLOSED — a misassembled remote server authorizes nothing); the device
// identity fields (device_id, device_sig, expires_at) are present; and finally the
// authenticator verifies the signature over the canonical tuple AND the device's
// capability permits action. A missing structural field is invalid_field; any
// authorization failure is not_authorized. Returns false when the caller must stop
// (a refusal has already been sent). `session` is the namespaced session id, empty
// for launch (which creates a session). contentHash optionally binds op content.
func (cc *clientConn) requireRemoteAuthz(c Control, action string, session string, contentHash []byte) bool {
	if !cc.srv.remoteTier {
		return true
	}
	// Kill switch (R-KS.1): fail closed BEFORE any authz work — a valid device signature
	// must not bypass a disabled remote-control switch.
	if ks, ok := cc.killSwitch(); ok && !ks.RemoteControlEnabled() {
		cc.replyErrorCode("remote control is disabled (kill switch off)", CodeKillSwitch)
		return false
	}
	if !cc.requireOperationID(c) {
		return false
	}
	auth, ok := cc.deviceAuthenticator()
	if !ok {
		cc.replyErrorCode("remote authorization unavailable", CodeNotAuthorized)
		return false
	}
	if c.DeviceID == "" || c.DeviceSig == "" || c.ExpiresAt == nil {
		cc.replyErrorCode("remote mutating op requires device_id, device_sig, and expires_at", CodeInvalidField)
		return false
	}
	// F5: cap the device-signed validity window server-side. The authenticator still enforces
	// not-past (the daemon-authoritative expiry); here we ALSO reject an expiry beyond
	// now+maxCommandValidity, so a command signed with a far-future ExpiresAt cannot stay
	// replay-valid indefinitely. Bounds the replay window and keeps the idempotency GC TTL safe.
	if c.ExpiresAt.After(cc.srv.now().Add(maxCommandValidity)) {
		cc.replyErrorCode("expires_at is beyond the maximum command validity window", CodeInvalidField)
		return false
	}
	if err := auth.AuthorizeCommand(DeviceCommandAuth{
		DeviceID:    c.DeviceID,
		Action:      action,
		Machine:     cc.endpointID,
		Session:     session,
		OperationID: c.OperationID,
		ExpiresAt:   *c.ExpiresAt,
		ContentHash: contentHash,
		Sig:         c.DeviceSig,
	}); err != nil {
		cc.replyErrorCode("device command not authorized", CodeNotAuthorized)
		return false
	}
	return true
}

// intersectCaps returns the capabilities present in both offered and supported,
// in the server's order.
func intersectCaps(offered, supported []string) []string {
	want := make(map[string]bool, len(offered))
	for _, c := range offered {
		want[c] = true
	}
	var out []string
	for _, c := range supported {
		if want[c] {
			out = append(out, c)
		}
	}
	return out
}

func withoutCap(caps []string, denied string) []string {
	out := caps[:0]
	for _, cap := range caps {
		if cap != denied {
			out = append(out, cap)
		}
	}
	return out
}

// d8Message is the D-8 version-skew message: it names the fix command and states
// the restart is safe (loses no live sessions).
func d8Message(daemonV, clientV int) string {
	return fmt.Sprintf("daemon speaks protocol v%d, client v%d; run `swarm daemon restart` "+
		"(safe: your running sessions keep running and are reconnected — no live sessions are lost)",
		daemonV, clientV)
}

// d8ClientMessage is the client-synthesized D-8 message for a handshake the daemon
// rejected with an error op (the daemon's version is unknown and its prose is not
// trusted). It still names the fix command and states the restart is safe (F10).
func d8ClientMessage() string {
	return fmt.Sprintf("daemon rejected the protocol handshake (client speaks v%d); run `swarm daemon restart` "+
		"(safe: your running sessions keep running and are reconnected — no live sessions are lost)",
		Version)
}
