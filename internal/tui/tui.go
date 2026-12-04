// Package tui is the Epic 7 client-side terminal UI: a screen router that hosts
// the general view (grouped session board), the launch, handoff and options
// forms, and an attach placeholder (attach passthrough is Epic 8). It talks to the daemon only through
// the narrow Client interface, so every unit test drives it against an in-memory
// stub — no live daemon, no socket (E7.7).
//
// The whole program is a single tea.Model (the router). The screen
// sub-models are plain structs the router dispatches to; the router is the only
// shared shell. New eagerly performs the initial List so the first paint already
// lists every session (N-1, the eager-load pin).
package tui

import (
	"context"
	"errors"
	"os"
	"strconv"
	"strings"
	"time"

	tea "charm.land/bubbletea/v2"
	"charm.land/lipgloss/v2"

	"github.com/Nathandela/swarm/internal/adapter"
	"github.com/Nathandela/swarm/internal/protocol"
	"github.com/Nathandela/swarm/internal/status"
	"github.com/Nathandela/swarm/internal/version"
)

// Client is the narrow, stub-friendly daemon surface the TUI needs. Attach is
// deliberately absent here — it is Epic 8. Every method is safe to back with an
// in-memory fake.
type Client interface {
	List() ([]protocol.SessionView, error)
	// Launch returns the new session's namespaced id and the daemon's CANONICAL
	// (sanitized/truncated) name for it; an older daemon whose reply predates naming
	// returns an empty name, and the producer falls back to the request name.
	Launch(protocol.LaunchReq) (id, name string, err error)
	Kill(id string) error
	Delete(id string) error
	// Rename changes a session's display label (v0.5). An older daemon without the op
	// returns an error, which the caller banners (skew-safe).
	Rename(id, name string) error
	// SetTag changes a session's manual grouping label; an empty tag clears it. An
	// older daemon without the op returns an error, which the caller banners.
	SetTag(id, tag string) error
	Subscribe() (<-chan protocol.Event, error)
	// SendInput types into a session through the owner-tier send_input op — the SAME
	// path `swarm send` uses, so the TUI handoff trigger and the CLI verb are one code
	// path (ADR-010 A2/D3).
	SendInput(id string, req protocol.SendInputReq) error
}

// AgentInfo describes one detected agent CLI for the launch-form picker: whether
// it is installed and within the supported version range, the reason shown when
// it is not usable (L-2), and its declarative option schema.
type AgentInfo struct {
	Name      string
	Installed bool
	InRange   bool
	Reason    string // human-readable cause when unusable (e.g. "unsupported version 3.0.0")
	Options   []adapter.OptionSpec
}

// usable reports whether the agent can actually be launched (installed and in a
// supported version range). Unusable agents are greyed and carry a hint.
func (a AgentInfo) usable() bool { return a.Installed && a.InRange }

// DetectFunc probes the machine for available agent CLIs. It is called each time
// the launch form opens so the picker reflects the current install state.
type DetectFunc func() []AgentInfo

// screen identifies which sub-model the router is currently showing.
type screen int

const (
	screenGeneral screen = iota
	screenLaunch
	screenHandoff
	screenOptions
	screenAttach
	screenLogins
	screenResume
	screenSchedules
)

// eventMsg carries one Subscribe status-change into the update loop.
type eventMsg struct {
	ev   protocol.Event
	from <-chan protocol.Event
}

// connectionLostMsg signals the Subscribe stream's channel closed: the daemon
// connection is gone for good (pump eviction, daemon crash/restart all look the
// same from here — protocol.Client closes eventsCh once its read loop dies).
// waitForEvent deliberately does not re-arm after this (agents-tracker-1uq).
//
// from is the events channel this loss was observed on (channels are comparable).
// A successful auto-upgrade swaps m.events to a fresh subscription while the OLD
// client's read loop closes its eventsCh, so its stale waitForEvent fires a
// connectionLostMsg stamped with the now-dead OLD channel. The Update handler
// ignores any loss whose from != m.events, so a pre-upgrade loss can never poison
// the live post-upgrade board regardless of arrival order (deployment-committee 3/3).
type connectionLostMsg struct{ from <-chan protocol.Event }

// repaintMsg drives the periodic re-render that refreshes the live elapsed-time
// column (see repaintTick).
type repaintMsg struct{}

// workingAnimationMsg advances the one-cell Braille glyph independently of the
// slower full-board elapsed repaint.
type workingAnimationMsg struct{}

// launchResultMsg carries the outcome of an async launch/resume so a FAILURE is
// surfaced to the user (the transient banner) instead of silently discarded (B1),
// and a SUCCESS carries the daemon-returned session id + agent so the router can
// auto-attach straight into the new session (bd agents-tracker-stc).
type launchResultMsg struct {
	generation uint64
	id         string // namespaced id of the new session on success ("" if the producer omits it)
	agent      string // the new session's agent, for the attach chrome label
	name       string // the new session's label (P2); carried into the auto-attach chrome hint
	err        error
}

// beginUpgradeMsg kicks the daemon auto-restart from Init through Update (which owns
// model mutation), so the once-per-process guard and the upgrade banner are set in one
// place (bd agents-tracker-5jl).
type beginUpgradeMsg struct{}

// daemonRestartedMsg carries the result of an auto-restart + reconnect: the fresh
// client on success, or the error to surface.
type daemonRestartedMsg struct {
	client Client
	err    error
	result *daemonReconnectedMsg
}

// detectMsg carries the result of an async agent-detection probe. Detection runs
// off the Update hot path (a Cmd from Init and again on each form open) and is
// cached on the model, so opening the launch form never blocks on a slow prober
// (the P0 field-test freeze). It updates a live form's picker in place.
//
// gen is the dispatch generation the probe was stamped with (see detectGen): an
// older slow probe landing after a newer dispatch carries a stale generation and is
// dropped, so it cannot restore stale availability (the Init/form-open ordering race).
type detectMsg struct {
	gen    uint64
	agents []AgentInfo
}

// repaintInterval is how often the general view recomputes its elapsed-time
// column. The renderer emits only when that displayed value or other content
// changes. The timer runs only on the general view — never on launch/attach.
const repaintInterval = time.Second

func repaintTick() tea.Cmd {
	return tea.Tick(repaintInterval, func(time.Time) tea.Msg { return repaintMsg{} })
}

// workingAnimationInterval is the user-selected midpoint between the Fluid and
// Balanced motion studies: ten frames complete one loop in 900 ms.
const workingAnimationInterval = 90 * time.Millisecond

func workingAnimationTick() tea.Cmd {
	return tea.Tick(workingAnimationInterval, func(time.Time) tea.Msg { return workingAnimationMsg{} })
}

// rootModel is the screen router: the only tea.Model, holding the screen
// sub-models and the shared client/size state.
type rootModel struct {
	client      Client
	connections *clientLifetime
	detect      DetectFunc

	width          int
	height         int
	formNavigation formNavigation

	screen                                   screen
	general                                  generalModel
	launch                                   launchModel
	resume                                   resumeModel
	handoff                                  handoffModel
	options                                  optionsModel
	touchBack                                bool
	logins                                   loginsModel
	loginsGeneration, loginsClientGeneration uint64
	loginRunner                              LoginRunner
	reconnector                              DaemonReconnector
	reconnectGeneration                      uint64
	reconnectAttempts                        int
	reconnecting                             bool
	reconnectDialing                         bool
	rosterInvalidations                      bool
	rosterRefreshing, rosterDirty            bool
	rosterRevision                           uint64
	initialRoster                            tea.Cmd
	// optionsGeneration monotonically stamps every context-guard settings RPC. It
	// survives closing/reopening the form, so an older response cannot land in a new
	// options incarnation that happens to reuse the same local focus state.
	optionsGeneration  uint64
	managerSettingsDir string
	dispatcherList     func() ([]protocol.SessionView, error)
	dispatcherAttach   AttachRunner
	dispatcherRemove   func(string, bool) error
	linkedDispatchers  []protocol.SessionView
	attach             attachModel

	attachRunner AttachRunner // injected passthrough (nil -> Epic 7 placeholder)

	agents    []AgentInfo // cached agent detection (async; empty until the first detectMsg)
	detected  bool        // whether a detectMsg has landed (else the form shows "checking...")
	detectGen uint64      // latest dispatched detection generation; a detectMsg with an older gen is stale

	events  <-chan protocol.Event
	ticking bool // whether an elapsed repaint tick is in flight (only on the general view)
	// animatingWorking guards the faster glyph-only timer. At most one tick is in
	// flight, and it lapses off-board, after connection loss, or with no Working row.
	animatingWorking bool

	// connectionLost is PERSISTENT (unlike the transient V-5 banner): once the
	// daemon connection is lost, cached rows remain stale until a complete replacement
	// subscription and roster have been obtained, so the indicator must survive past bannerDuration
	// instead of fading while the freeze remains (agents-tracker-1uq).
	connectionLost bool

	// Build identities for the version-skew notice (E13.2): the daemon's build,
	// reported on the hello (via the optional Client.BuildVersion surface), and this
	// client's own build. A persistent notice shows while they differ (see skewNotice).
	daemonVersion string
	clientVersion string

	// Auto-restart of an outdated daemon (bd agents-tracker-5jl): when this client is
	// newer than the daemon it reached, restarter restarts the daemon and reconnects.
	// restartAttempted is the once-per-process guard against restart loops.
	restarter        DaemonRestarter
	restartAttempted bool

	// layoutStore is the durable custody of the board layout (ADR-026). Nil means
	// the pre-ADR behaviour: the grouping/ordering choice lives for one process.
	layoutStore LayoutStore
	layoutSaves *layoutSaveState

	scheduleConfig           ScheduleConfig
	scheduleEditorGeneration uint64
	schedules                scheduleModel

	pairing       *pairingModal       // open SAS-gate overlay (nil -> no pairing modal), see pairing_modal.go
	deleteWarning *deleteWarningModal // open unverified-worktree override modal (nil -> closed), see delete_warning.go
}

// Only the eager first paint uses this budget; Init awaits the same read if it is slower.
const listDialTimeout = time.Second

// New builds the router. It eagerly lists sessions (N-1: the first paint must
// already show them) under a bounded dial (a hung daemon cannot stall first paint)
// and opens the subscribe stream so Init can wire live updates. Errors from the
// client are non-fatal — the model still renders. Options (WithAttachRunner) are
// applied last; the 2-arg form used across the suite is unaffected.
func New(c Client, detect DetectFunc, opts ...Option) tea.Model {
	events, err := c.Subscribe()
	if err != nil || events == nil {
		failed := make(chan protocol.Event)
		close(failed)
		events = failed
	}
	connections := newClientLifetime(c)
	sessions, initialRoster := boundedList(connections.ctx, c, events)
	m := rootModel{
		client:              c,
		connections:         connections,
		detect:              detect,
		screen:              screenGeneral,
		general:             newGeneralModel(sessions),
		initialRoster:       initialRoster,
		rosterRefreshing:    initialRoster != nil,
		rosterInvalidations: initialRoster != nil,
		events:              events,
		layoutSaves:         &layoutSaveState{},
		ticking:             true, // Init arms the first repaint tick
		clientVersion:       version.Version,
	}
	m.animatingWorking = m.general.hasWorking()
	// The daemon's build version rides the hello handshake. The narrow tui.Client
	// interface stays free of it (Attach-style optional surface): the production
	// *protocol.Client reports it; a fake that does not simply yields no notice.
	if bv, ok := c.(interface{ BuildVersion() string }); ok {
		m.daemonVersion = bv.BuildVersion()
	}
	for _, opt := range opts {
		opt(&m)
	}
	// After the options, so the injected LayoutStore is in hand: the board must
	// already be on the restored layout when Init paints (N-1).
	m.restoreLayout()
	return m
}

// The first paint is bounded; a late snapshot still reaches Update without a new event.
func boundedList(ctx context.Context, c Client, events <-chan protocol.Event) ([]protocol.SessionView, tea.Cmd) {
	ch := make(chan rosterLoadedMsg, 1)
	go func() {
		s, err := c.List()
		if err != nil {
			s = nil
		} else if s == nil {
			s = []protocol.SessionView{}
		}
		ch <- rosterLoadedMsg{from: events, sessions: s}
	}()
	select {
	case loaded := <-ch:
		if loaded.sessions != nil {
			return loaded.sessions, nil
		}
		return nil, func() tea.Msg { return loaded }
	case <-time.After(listDialTimeout):
		return nil, func() tea.Msg {
			select {
			case loaded := <-ch:
				return loaded
			case <-ctx.Done():
				return nil
			}
		}
	}
}

// Init wires the Subscribe stream and kicks the first agent-detection probe. The
// probe runs asynchronously (detectCmd) so a slow prober never delays first paint
// or the launch form; its result is cached via detectMsg (V-2/L1).
func (m rootModel) Init() tea.Cmd {
	cmds := []tea.Cmd{waitForEvent(m.events), repaintTick(), detectCmd(m.detect, m.detectGen), m.initialRoster}
	if m.dispatcherList != nil {
		cmds = append(cmds, m.loadDispatchers)
	}
	if m.animatingWorking {
		cmds = append(cmds, workingAnimationTick())
	}
	if m.shouldAutoUpgrade() {
		// An older daemon than this client: kick the auto-restart through Update, which
		// owns model mutation (the banner + once-per-process guard live there).
		cmds = append(cmds, func() tea.Msg { return beginUpgradeMsg{} })
	}
	return tea.Batch(cmds...)
}

// detectCmd probes for agent CLIs off the Update hot path and delivers the result
// as a detectMsg stamped with gen (the generation captured at dispatch), so a stale
// probe can be recognized and dropped when it resolves after a newer one. A nil
// detector yields no command.
func detectCmd(detect DetectFunc, gen uint64) tea.Cmd {
	if detect == nil {
		return nil
	}
	return func() tea.Msg { return detectMsg{gen: gen, agents: detect()} }
}

// waitForEvent reads one event from the stream. A nil channel (no subscription)
// yields no command. A closed channel (the connection is gone for good) yields
// connectionLostMsg instead of a bare nil, so Update can surface it (agents-
// tracker-1uq) rather than the caller silently hanging or looping forever.
func waitForEvent(ch <-chan protocol.Event) tea.Cmd {
	if ch == nil {
		return nil
	}
	return func() tea.Msg {
		ev, ok := <-ch
		if !ok {
			return connectionLostMsg{from: ch}
		}
		return eventMsg{ev: ev, from: ch}
	}
}

func (m rootModel) Update(msg tea.Msg) (tea.Model, tea.Cmd) {
	if m.connections == nil {
		m.connections = newClientLifetime(m.client)
	}
	if generation, ok := clientResultGeneration(msg); ok {
		if generation != m.reconnectGeneration {
			return m, nil
		}
		m.rosterRevision++
	}
	shape := m.boardShape()
	menu, menuKey := m.general.more, m.moreSelectionKey()
	anchor := m.general.anchor()
	next, cmd := m.update(msg)
	updated := next.(rootModel)
	switch msg.(type) {
	case tea.KeyPressMsg, tea.MouseClickMsg, tea.MouseReleaseMsg, tea.MouseWheelMsg, tea.MouseMotionMsg:
	default:
		if menu != nil && updated.general.more == menu {
			updated.restoreMoreSelection(menuKey)
		}
	}
	if _, resize := msg.(tea.WindowSizeMsg); resize {
		updated.general.restoreAnchor(anchor)
		if updated.general.more != nil {
			updated.revealMore()
		}
	}
	updated.syncBoardGeometry(shape)
	return updated, stampClientResults(tea.Batch(cmd, updated.armWorkingAnimation()), updated.reconnectGeneration)
}

func (m rootModel) update(msg tea.Msg) (tea.Model, tea.Cmd) {
	switch msg := msg.(type) {
	case tea.WindowSizeMsg:
		m.width, m.height = msg.Width, msg.Height
		m.general.width = msg.Width
		m.launch.width = msg.Width
		m.resume.directory.width = msg.Width
		m.handoff.width = msg.Width
		m.attach.width = msg.Width
		m.schedules.mouseTarget = ""
		return m, nil

	case eventMsg:
		if msg.from != nil && msg.from != m.events {
			return m, nil
		}
		if m.rosterInvalidations {
			next, refresh := m.refreshRoster()
			return next, tea.Batch(refresh, waitForEvent(m.events))
		}
		// A status change updates the affected row in place and, on a transition
		// into needs_input/ready_for_review, prints a notification banner (V-5).
		// Re-arm the stream so the next event is delivered too.
		banner := m.general.apply(msg.ev.Session)
		return m, tea.Batch(banner, waitForEvent(m.events), m.armWorkingAnimation())

	case connectionLostMsg:
		// Stale-source guard (deployment-committee 3/3): ignore a loss reported on a
		// channel that is no longer our subscription. After a successful auto-upgrade
		// m.events points at the fresh stream while the OLD client's read loop closes
		// its eventsCh, firing this message stamped with the dead OLD channel. Acting
		// on it would freeze a perfectly live board. A genuine loss on the CURRENT
		// channel still matches and sets the state below (the 1uq behavior).
		if msg.from != m.events {
			return m, nil
		}
		if m.connectionLost {
			return m, nil
		}
		// Set the persistent stale indicator until recovery completes (see
		// generalStatus) so it survives past the transient banner's bannerDuration —
		// a 4s banner would fade while the roster stays frozen, looking like false
		// liveness. The transient banner still fires too, for immediacy. waitForEvent
		// is deliberately NOT re-armed here, and the next repaintMsg halts its own
		// tick (see repaintMsg case) — there is nothing left to wait on or refresh
		// (agents-tracker-1uq).
		m.connectionLost = true
		m.rosterRefreshing, m.rosterDirty = false, false
		m.invalidateOptionsConnection()
		m.loginsGeneration++
		m.logins.generation = m.loginsGeneration
		m.logins.busy = false
		m.logins.attached = false
		m.logins.job.VerificationURL, m.logins.job.UserCode, m.logins.job.LoginSocket = "", "", ""
		if m.reconnector != nil {
			m.reconnectGeneration++
			m.reconnectAttempts = 0
			m.reconnecting = true
			return m, tea.Batch(m.general.setBanner("connection to daemon lost - reconnecting"), reconnectDelay(m.reconnectGeneration, 0))
		}
		return m, m.general.setBanner("connection to daemon lost - restart swarm to reconnect")

	case resumeResultMsg:
		if msg.result.err != nil {
			if msg.source.ScheduledCompleted {
				return m, m.general.setBanner("Unable to reopen scheduled conversation: " + msg.result.err.Error())
			}
			reason := msg.source.ResumeError
			if reason == "" {
				reason = "launch failed: " + msg.result.err.Error()
			}
			return m.openResume(msg.source, reason), nil
		}
		// The wrapper already passed the connection-generation gate.
		return m.update(msg.result)

	case launchResultMsg:
		// A launch/resume failed: surface the reason on the general board's banner
		// (B1 — never a silent failure) and stay on the board.
		if msg.err != nil {
			return m, m.general.setBanner("launch failed: " + msg.err.Error())
		}
		// Success: auto-attach straight into the new session (bd agents-tracker-stc),
		// reusing the exact attach path Enter uses on a running row (the session is
		// freshly launched, so read-write). A result with no id (a producer that does
		// not carry it) stays on the board — the pre-stc behavior.
		if msg.id != "" {
			s := protocol.SessionView{ID: msg.id, Agent: msg.agent, Name: msg.name}
			if m.attachRunner != nil {
				m.screen = screenAttach
				return m, runAttach(m.attachRunner, s, false, m.touchBack, m.general.sessionRing(s))
			}
			m.attach = attachModel{session: s, hasSession: true, width: m.width}
			m.screen = screenAttach
		}
		return m, nil

	case beginUpgradeMsg:
		// The hello revealed an older daemon than this client (bd agents-tracker-5jl):
		// auto-restart it instead of asking the user. Guard once per process against
		// restart loops. Banner the upgrade, then fire the restart+reconnect command.
		if m.restartAttempted || m.restarter == nil {
			return m, nil
		}
		m.restartAttempted = true
		m.reconnectGeneration++
		m.connectionLost, m.reconnecting, m.reconnectDialing = true, false, false
		banner := m.general.setBanner("upgrading daemon " + m.daemonVersion + " -> " + m.clientVersion + "...")
		return m, tea.Batch(banner, restartDaemonCmd(m.restarter, m.connections, m.reconnectGeneration))

	case daemonRestartedMsg:
		result := msg.result
		if result != nil && result.generation != m.reconnectGeneration {
			m.connections.discard(result.owned)
			return m, nil
		}
		if result == nil {
			m.reconnectGeneration++
			prepared := prepareDaemonConnection(m.connections, m.reconnectGeneration, msg.client, msg.err)
			result = &prepared
		}
		m.connectionLost, m.reconnecting, m.reconnectDialing = true, true, false
		next, cmd := m.applyDaemonReconnected(*result)
		m = next.(rootModel)
		if result.err != nil {
			return m, tea.Batch(cmd, m.general.setBanner("daemon upgrade failed: "+result.err.Error()))
		}
		return m, tea.Batch(cmd, m.general.notifyBanner("daemon upgraded"))

	case daemonReconnectTickMsg:
		return m.reconnectDaemon(msg)

	case daemonReconnectedMsg:
		return m.applyDaemonReconnected(msg)
	case dispatcherPoll:
		return m, m.loadDispatchers
	case dispatcherRows:
		return m.applyDispatcherRows(msg)
	case rosterLoadedMsg:
		return m.applyRoster(msg)

	case loginsReplyMsg:
		return m.applyLoginsReply(msg)

	case loginsPollMsg:
		if m.screen != screenLogins || msg.generation != m.logins.generation || msg.clientGeneration != m.loginsClientGeneration || m.logins.busy || m.connectionLost {
			return m, nil
		}
		if m.logins.attached {
			return m, loginPoll(m.logins.generation, m.loginsClientGeneration)
		}
		if m.logins.job.ID != "" {
			return m.beginLoginsRequest(protocol.LoginsReq{Action: "status", JobID: m.logins.job.ID})
		}
		return m.beginLoginsRequest(protocol.LoginsReq{Action: "list"})

	case loginRunnerDoneMsg:
		return m.applyLoginRunnerDone(msg)

	case detectMsg:
		// Drop a stale probe: one dispatched before the latest generation that only
		// now resolved. Applying it would restore stale availability over the newer
		// result (the Init/form-open ordering race — item 6).
		if msg.gen != m.detectGen {
			return m, nil
		}
		// Cache the probe result. If the launch form is open, refresh its picker in
		// place so agent availability greys/ungreys live without discarding the form.
		m.agents = msg.agents
		m.detected = true
		switch m.screen {
		case screenLaunch:
			m.launch.refreshAgents(msg.agents)
		case screenHandoff:
			m.handoff.refreshAgents(msg.agents)
		}
		return m, nil

	case scheduleOpenResultMsg:
		return m.applyScheduledChat(msg)

	case scheduleTranscriptMsg:
		return m.applyScheduleTranscript(msg)

	case schedulePreflightTick:
		return m.startSchedulePreflight(msg)

	case schedulePreflightResult:
		return m.finishSchedulePreflight(msg)

	case scheduleResultMsg:
		return m.applyScheduleResult(msg)

	case contextGuardSettingsLoadedMsg:
		return m.applyContextGuardSettingsLoaded(msg)

	case contextGuardSettingsSavedMsg:
		return m.applyContextGuardSettingsSaved(msg)

	case tea.PasteMsg:
		// Bracketed paste routes into the launch form's focused text field, or into the
		// general board's inline rename buffer when a rename is open (newlines stripped
		// for these single-line fields); elsewhere it is ignored. Modal overlays own all
		// input, including paste, so none may leak into the form underneath them.
		if m.pairing != nil || m.deleteWarning != nil || m.screen == screenHandoff && m.handoff.confirmPending() {
			return m, nil
		}
		switch {
		case m.screen == screenSchedules:
			return m.pasteSchedule(msg.Content)
		case m.screen == screenLogins && m.logins.mode == "label":
			m.logins.label.paste(msg.Content)
		case m.screen == screenOptions && m.options.focus == optionsFocusManagerPrompt:
			m.pasteManagerPrompt(msg.Content)
		case m.screen == screenLaunch:
			// Creation requires consecutive Enter presses. Pasting into any launch
			// field is an edit action and therefore invalidates an armed path.
			m.launch.createCwd = ""
			m.launch.paste(msg.Content)
		case m.screen == screenResume && !m.resume.busy:
			m.resume.pasteDirectory(msg.Content)
		case m.screen == screenHandoff:
			m.handoff.paste(msg.Content)
		case m.screen == screenGeneral && m.general.editing:
			m.general.pasteEdit(msg.Content)
		}
		return m, nil

	case attachDoneMsg:
		// The passthrough returned (detached / session ended / error); come back to
		// the general board and re-arm its repaint tick. A FAILURE (e.g. the attach
		// dial failing) is surfaced on the banner rather than silently dropping the
		// user back on the board (agents-tracker-1uq; both branches implemented the
		// identical behavior independently).
		if msg.last != "" {
			// The user cycled sessions with Ctrl+P / Ctrl+N: the board comes back on the
			// session they were last in, not the one the attach started from.
			m.general.restoreSel(msg.last)
			m.general.revealFocus()
		}
		if m.schedules.returnFromAttach {
			m.schedules.returnFromAttach = false
			m.screen = screenSchedules
			if msg.err != nil {
				m.schedules.errorText = "Attach failed: " + msg.err.Error()
				return m, nil
			}
			return m.scheduleHistory(m.schedules.run.ID)
		}
		cmd := m.enterGeneral()
		if msg.err != nil {
			return m, tea.Batch(cmd, m.general.setBanner("attach failed: "+msg.err.Error()))
		}
		return m, cmd

	case deleteDoneMsg:
		// A delete succeeded: drop the row immediately (optimistic removal — the later
		// daemon event is then a no-op) and acknowledge it, so the board never looks
		// stale. An unverified legacy worktree refusal opens an explicit warning prompt
		// when the daemon negotiated the override capability; any other failure banners.
		if msg.err != nil {
			if msg.policy == "" && errors.Is(msg.err, protocol.ErrWorktreeOwnershipUnverified) && canOverrideWorktreeDelete(m.client) {
				if s, ok := m.general.sessionByID(msg.id); ok && s.Status.Process != status.ProcessRunning && !m.isLinkedDispatcher(s) {
					if m.general.confirm && m.general.confirmID == msg.id {
						m.general.confirm = false
						m.general.confirmID = ""
					}
					m.deleteWarning = newDeleteWarningModal(s, msg.err.Error())
					m.formNavigation = formNavigation{}
					m.general.openID = ""
					return m, nil
				}
			}
			return m, m.general.setBanner("delete failed: " + msg.err.Error())
		}
		m.general.remove(msg.id)
		m.general.tombstone(msg.id) // a late buffered event must not resurrect the row (item 6)
		if m.general.confirm && m.general.confirmID == msg.id {
			m.general.confirm = false
			m.general.confirmID = ""
		}
		if m.deleteWarning != nil && m.deleteWarning.id == msg.id {
			m.deleteWarning = nil
			m.formNavigation = formNavigation{}
		}
		if m.general.editing && m.general.editID == msg.id {
			m.general.closeEdit()
		}
		if msg.policy == protocol.DeleteWorktreeKeep {
			return m, m.general.notifyBanner("session deleted (worktree kept)")
		}
		return m, m.general.notifyBanner("session deleted")

	case killDoneMsg:
		// A kill failure is surfaced; a success is a no-op here — the daemon event
		// transitions the (still-listed) row to completed.
		if msg.err != nil {
			return m, m.general.setBanner("kill failed: " + msg.err.Error())
		}
		return m, nil

	case handoffDoneMsg:
		// A refused source instruction (no such session, a daemon that predates
		// send_input) is surfaced rather than silently swallowed. On success the
		// complete handoff workflow has been submitted and the source owns supervision.
		if msg.err != nil {
			return m, m.general.setBanner("handoff failed: " + msg.err.Error())
		}
		return m, nil

	case renameDoneMsg:
		// A rename failed (an older daemon's skew refusal, or a rejected id): surface
		// it on the banner rather than silently swallowing it. On success, update the
		// row's label immediately (optimistic); the daemon's roster event re-applies
		// the same name so all clients converge through the normal event path.
		if msg.err != nil {
			return m, m.general.setBanner("rename failed: " + msg.err.Error())
		}
		m.general.applyName(msg.id, msg.name)
		return m, nil

	case tagDoneMsg:
		if msg.err != nil {
			return m, m.general.setBanner("tag failed: " + msg.err.Error())
		}
		m.general.applyTag(msg.id, msg.tag)
		if msg.tag == "" {
			return m, m.general.notifyBanner("session tag cleared")
		}
		return m, m.general.notifyBanner("session tagged " + msg.tag)

	case layoutSavedMsg:
		// Durable custody is best-effort: the layout is already applied, so a failed
		// write is reported and nothing is rolled back (ADR-026).
		if msg.err != nil {
			return m, m.general.setBanner("layout not saved: " + msg.err.Error())
		}
		return m, nil

	case bannerExpireMsg:
		// Change the layout in Update so mouse hit-tests retain the displayed rows
		// until expiry is handled. An older banner's tick cannot clear a newer one.
		if !time.Now().Before(m.general.bannerExpiry) {
			m.general.bannerMandatory = false
			m.general.bannerText = ""
		}
		return m, nil

	case repaintMsg:
		if m.connectionLost {
			// The roster is stale until recovery — halt the
			// timer meanwhile so the elapsed-time column stops advancing over data
			// that will never update again (false liveness, agents-tracker-1uq).
			m.ticking = false
			return m, nil
		}
		if m.screen != screenGeneral {
			// The live elapsed column only shows on the general view, so let the
			// timer lapse elsewhere (N-3: no idle repaints on the launch/attach
			// screens). It restarts on return to the general view (enterGeneral).
			m.ticking = false
			return m, nil
		}
		// Recompute elapsed values; Bubble Tea's renderer emits only if a displayed
		// bucket changed. Runs at repaintInterval and only on the general view.
		return m, repaintTick()

	case workingAnimationMsg:
		if !m.shouldAnimateWorking() {
			m.animatingWorking = false
			return m, nil
		}
		// Unlike the elapsed repaint, the glyph changes the frame content itself.
		// Let Bubble Tea emit its tiny cell diff; a full-screen clear here would turn
		// smooth 90 ms motion into visible flicker.
		m.general.spinnerFrame++
		m.animatingWorking = true
		return m, workingAnimationTick()

	case pairPendingMsg:
		// The daemon pushed a pair_pending (SAS gate): open the pairing-confirm
		// modal over whatever screen is showing. It stays up until answered (A4).
		m.pairing = &pairingModal{sas: msg.SAS, deviceName: msg.DeviceName}
		m.formNavigation = formNavigation{}
		m.general.openID = ""
		return m, nil

	case tea.MouseClickMsg, tea.MouseReleaseMsg, tea.MouseWheelMsg, tea.MouseMotionMsg:
		if m.screen == screenSchedules && m.pairing == nil && m.deleteWarning == nil {
			return m.updateScheduleMouse(msg.(tea.MouseMsg))
		}
		// ADR-029: only the board in plain navigation takes the mouse. A report that
		// reaches any other state (already in flight when it opened) is dropped there.
		return m.updateBoardMouse(msg.(tea.MouseMsg))

	case tea.KeyPressMsg:
		m.general.gesture = boardGesture{}
		m.general.openID = ""
		if m.guardFormInput(msg) {
			return m, nil
		}
		// The SAS gate is modal: while it is open it owns every keypress so a
		// y/n/enter/esc can never leak through to the board beneath it.
		if m.pairing != nil {
			if m.connectionLost && msg.Code != tea.KeyEsc && msg.Text != "n" {
				return m, nil
			}
			return m.updatePairing(msg)
		}
		if m.deleteWarning != nil {
			if m.connectionLost && msg.Code != tea.KeyEsc && msg.Text != "n" {
				return m, nil
			}
			return m.updateDeleteWarning(msg)
		}
		if m.screen == screenSchedules {
			return m.updateSchedule(msg)
		}
		if m.connectionLost && m.screen != screenGeneral && m.screen != screenLogins && msg.Code != tea.KeyEsc && (m.screen != screenHandoff || !m.handoff.confirmPending() || msg.Text != "n") {
			if m.screen == screenOptions || msg.Code == tea.KeyEnter || m.screen == screenHandoff && m.handoff.confirmPending() {
				return m, nil
			}
		}
		switch m.screen {
		case screenGeneral:
			return m.updateGeneral(msg)
		case screenLaunch:
			return m.updateLaunch(msg)
		case screenResume:
			return m.updateResume(msg)
		case screenHandoff:
			return m.updateHandoff(msg)
		case screenOptions:
			return m.updateOptions(msg)
		case screenLogins:
			return m.updateLogins(msg)
		case screenAttach:
			return m.updateAttach(msg)
		}
	}
	return m, nil
}

func (m rootModel) View() tea.View {
	var content string
	switch {
	case m.hasActiveForm():
		content = m.composeActiveForm()
	case m.screen == screenSchedules && m.pairing == nil && m.deleteWarning == nil:
		content = m.scheduleView()
	case m.screen == screenAttach:
		// The attach placeholder keeps its own minimal body; the real passthrough
		// owns the terminal (internal/attach) and draws its own chrome bar (A-5).
		content = m.attach.view()
	default:
		content = m.boardView()
	}
	// The board is a full-screen alternate-screen app (ADR-006): it stays off the
	// terminal scrollback and gives the status bar a fixed bottom row. In
	// charm.land/bubbletea/v2 the alternate screen is requested through the View
	// (there is no WithAltScreen program option), so it is set here, not in cmd.
	v := tea.NewView(content)
	v.AltScreen = true
	// Like AltScreen, the tab title travels on the View in v2: the renderer emits
	// the OSC only when it changes, clears it on quit, and re-asserts it from the
	// cached View when the terminal is restored after an attach (agents-tracker-gcf6).
	// During an attach the child agent's own title passes through and owns the tab.
	v.WindowTitle = "swarm"
	// Mouse reports are asked for per frame, and only while the board is in plain
	// navigation (ADR-029 D1). The renderer turns tracking off when the attach runner
	// releases the terminal and re-applies it on restore, so an attached agent never
	// receives a report swarm requested.
	if m.boardTakesMouse() || m.screen == screenSchedules && m.pairing == nil && m.deleteWarning == nil {
		v.MouseMode = tea.MouseModeCellMotion
	}
	return v
}

// generalStatus is the context-key line for the general board — or, during a pending
// kill/delete confirm, that sub-state's keys. Promoted from the old inline footer
// (general.view) to the persistent bottom bar (A-5, ADR-006). A lost connection
// (agents-tracker-1uq) takes priority until subscription and roster recovery complete.
func (m rootModel) generalStatus() string {
	if m.connectionLost {
		if m.reconnecting {
			return "daemon connection lost · reconnecting"
		}
		return "daemon connection lost - restart swarm"
	}
	if m.general.editing {
		if m.general.editTag {
			return "edit tag · type  ←→ move  " + lineEditFastHint + "  ⏎ save  esc cancel"
		}
		return "type  ←→ move  " + lineEditFastHint + "  ⏎ save  esc cancel"
	}
	if m.general.confirm {
		return "y / ctrl+x confirm · n / esc cancel"
	}
	return "↑↓ move · ⏎ attach (ctrl+q returns) · o options · t tag · e rename · n new · h handoff · ^x kill · esc quit"
}

// DaemonRestarter restarts the daemon and returns a freshly-connected client to the
// replacement (which reports its new build version via BuildVersion). It is the
// client-side reuse of `swarm daemon restart` (cmd/swarm wires daemon.Restart +
// protocol.Dial). A nil restarter disables auto-upgrade — the notice/no-op path.
type DaemonRestarter func() (Client, error)

// WithDaemonRestarter injects the auto-restart seam used when this client is newer
// than the daemon it reached (bd agents-tracker-5jl). Without it the client only shows
// the passive notice (and only for the direction it can self-heal — see classifySkew).
func WithDaemonRestarter(r DaemonRestarter) Option {
	return func(m *rootModel) { m.restarter = r }
}

// restartDaemonCmd runs the injected restart+reconnect off the update loop and reports
// its outcome as a daemonRestartedMsg.
func restartDaemonCmd(r DaemonRestarter, lifetime *clientLifetime, generation uint64) tea.Cmd {
	return func() tea.Msg {
		c, err := r()
		prepared := prepareDaemonConnection(lifetime, generation, c, err)
		return daemonRestartedMsg{client: prepared.client, err: prepared.err, result: &prepared}
	}
}

// shouldAutoUpgrade reports whether Init should auto-restart the daemon: a restarter is
// injected, no restart has been attempted this process (the loop guard), and the daemon
// is OLDER than this client (the direction the client can self-heal — see classifySkew).
func (m rootModel) shouldAutoUpgrade() bool {
	return m.restarter != nil && !m.restartAttempted && classifySkew(m.daemonVersion, m.clientVersion) == skewUpgrade
}

// skew classifies a daemon/client build-version pair into the reconciliation action.
type skew int

const (
	skewNone    skew = iota // builds match, or either is a dev/empty build (always mismatch)
	skewNotify              // daemon NEWER than client: passive notice (the client cannot self-heal)
	skewUpgrade             // daemon OLDER than client: auto-restart to reconcile (bd agents-tracker-5jl)
)

// classifySkew compares the daemon and client build versions. It suppresses when either
// side is a dev/unstamped build or no daemon version was reported (those always
// mismatch). Otherwise the direction decides: a client newer than the daemon can restart
// the daemon into its own (newer) build, so it auto-upgrades; a daemon newer than the
// client is a state the client cannot fix by restarting, so it only warns.
func classifySkew(daemonVer, clientVer string) skew {
	if daemonVer == "" || clientVer == "" || daemonVer == "dev" || clientVer == "dev" {
		return skewNone
	}
	switch compareSemver(daemonVer, clientVer) {
	case 0:
		return skewNone
	case 1:
		return skewNotify // daemon newer
	default:
		return skewUpgrade // daemon older
	}
}

// skewNotice returns the persistent version-skew notice line, or "" when there is
// nothing to warn about. It is now kept ONLY for the downgrade direction (daemon NEWER
// than client): the client-newer direction auto-restarts the daemon (bd
// agents-tracker-5jl), so it no longer nudges the manual restart there.
func skewNotice(daemonVer, clientVer string) string {
	if classifySkew(daemonVer, clientVer) != skewNotify {
		return ""
	}
	return "daemon " + daemonVer + " differs from swarm " + clientVer + " - run: swarm daemon restart"
}

// compareSemver compares two version strings by SemVer precedence, returning -1, 0, or
// +1. A leading "v" and any build ("+...") metadata are ignored. The dotted-numeric core
// is compared first; when the cores are equal a version WITH a pre-release ("-...") sorts
// BEFORE the same version without one (0.4.0-rc.1 < 0.4.0), and two pre-releases compare
// by their suffix string (rc.1 < rc.2). This is what lets a client on the final build
// recognize an rc daemon as OLDER and auto-upgrade it. A non-numeric core component
// compares as 0. Pure and total.
func compareSemver(a, b string) int {
	aCore, aPre := splitSemver(a)
	bCore, bPre := splitSemver(b)
	an := semverParts(aCore)
	bn := semverParts(bCore)
	for i := 0; i < len(an) || i < len(bn); i++ {
		var av, bv int
		if i < len(an) {
			av = an[i]
		}
		if i < len(bn) {
			bv = bn[i]
		}
		switch {
		case av < bv:
			return -1
		case av > bv:
			return 1
		}
	}
	// Numeric cores are equal: apply SemVer pre-release precedence.
	switch {
	case aPre == "" && bPre == "":
		return 0
	case aPre == "": // a is the release, b a pre-release of it -> a is greater
		return 1
	case bPre == "":
		return -1
	default:
		return strings.Compare(aPre, bPre)
	}
}

// splitSemver trims a leading "v" and any build metadata, then splits a version into its
// numeric core and its pre-release suffix (everything after the first "-").
func splitSemver(v string) (core, pre string) {
	v = strings.TrimPrefix(strings.TrimSpace(v), "v")
	if i := strings.IndexByte(v, '+'); i >= 0 {
		v = v[:i] // drop build metadata (never part of precedence)
	}
	if i := strings.IndexByte(v, '-'); i >= 0 {
		return v[:i], v[i+1:]
	}
	return v, ""
}

// semverParts splits a version core (already stripped of its "v" prefix and any
// pre-release/build suffix by splitSemver) into its dotted numeric components, stopping
// at the first non-numeric component.
func semverParts(core string) []int {
	var parts []int
	for _, seg := range strings.Split(core, ".") {
		n, err := strconv.Atoi(seg)
		if err != nil {
			break
		}
		parts = append(parts, n)
	}
	return parts
}

// statusStrip renders the bottom key-hint and build-version strip within width.
func (m rootModel) statusStrip(status string) string {
	if m.connectionLost {
		status = m.generalStatus()
	}
	// Clamp the status text to the terminal width (less its 2-cell indent) so the bar
	// can never wrap onto a second row and break the fixed-height board contract. The
	// PLAIN text is clamped before styling, so an ANSI escape is never cut mid-sequence.
	if m.width > 2 {
		status = clampCells(status, m.width-2)
	}
	bar := "  " + styleDim.Render(status)
	// The build version rides the right end of the same row (agents-tracker-2c50), dim
	// like the keys, flush with the terminal's edge, and dropped rather than squeezed
	// when the row cannot hold both with a gap: the keys are what the row is for. Bare
	// ("0.13.3"): the word swarm already heads the board, and the full keymap plus
	// "swarm 0.13.3" is one cell over a 120-column terminal.
	if ver := m.clientVersion; ver != "" && m.width > 0 {
		if gap := m.width - 2 - lipgloss.Width(status) - lipgloss.Width(ver); gap >= 3 {
			bar += strings.Repeat(" ", gap) + styleDim.Render(ver)
		}
	}
	return bar
}

// composeBoard anchors a one-line status bar on the bottom row of a full-screen
// board: the body fills the rows above it — padded with blank rows, or clipped if it
// would overflow — and the dim bar occupies the final row. A version-skew notice, when
// present, takes the row directly above the bar (persistent, distinct from a session
// row). Before the first WindowSizeMsg (height unknown) the tail simply follows the body.
func (m rootModel) composeBoard(body, status string) string {
	bar := m.statusStrip(status)

	// The version-skew notice reserves its own row above the bar, clamped and styled the
	// same way so it likewise cannot wrap.
	notice := skewNotice(m.daemonVersion, m.clientVersion)
	var noticeRow string
	if notice != "" {
		if m.width > 2 {
			notice = clampCells(notice, m.width-2)
		}
		noticeRow = "  " + styleTitle.Render(notice)
	}

	if m.height <= 0 {
		// Height unknown (before the first WindowSizeMsg): the tail simply follows the body.
		out := body
		if noticeRow != "" {
			out += "\n" + noticeRow
		}
		return out + "\n" + bar
	}

	// Build the tail within the height budget, dropping the notice FIRST when there is not
	// room for both it and the bar, so the composed board never exceeds m.height. The
	// status bar is the last-resort row (kept whenever height >= 1); the body fills what
	// remains above it.
	tail := []string{bar}
	if m.boardShowsNotice() {
		tail = []string{noticeRow, bar}
	}
	target := m.boardBodyRows()
	lines := strings.Split(body, "\n")
	if len(lines) > target {
		lines = lines[:target]
	} else {
		lines = append(lines, make([]string, target-len(lines))...)
	}
	return strings.Join(append(lines, tail...), "\n")
}

// boardShowsNotice reports whether composeBoard gives the version-skew notice its
// own row above the bar. It needs height >= 3 so it never evicts the entire body:
// below that the notice is dropped FIRST (policy: notice, then body; the bar is the
// last resort).
func (m rootModel) boardShowsNotice() bool {
	return skewNotice(m.daemonVersion, m.clientVersion) != "" && m.height >= 3
}

// boardBodyRows is how many screen rows composeBoard gives the body: everything
// above the status bar and, when it shows, the notice. The body's lines past it are
// clipped off the screen, so the mouse hit-test bounds clicks by it too (ADR-029).
// Meaningful only once the height is known.
func (m rootModel) boardBodyRows() int {
	tail := 1
	if m.boardShowsNotice() {
		tail = 2
	}
	return max(0, m.height-tail)
}

// enterGeneral switches to the general view and restarts any elapsed/animation
// timer that lapsed off-board. Both guards keep at most one tick of each kind in
// flight across repeated screen switches.
func (m *rootModel) enterGeneral() tea.Cmd {
	m.screen = screenGeneral
	var cmds []tea.Cmd
	if !m.ticking {
		m.ticking = true
		cmds = append(cmds, repaintTick())
	}
	if cmd := m.armWorkingAnimation(); cmd != nil {
		cmds = append(cmds, cmd)
	}
	return tea.Batch(cmds...)
}

// shouldAnimateWorking is the lifecycle policy for the fast timer. A disconnected
// roster must not imply live work, and an idle/off-board model has no visible glyph.
func (m rootModel) shouldAnimateWorking() bool {
	return !m.connectionLost && m.screen == screenGeneral && !m.hasActiveForm() && m.boardUsable() && m.general.visibleWorking()
}

// armWorkingAnimation schedules the first tick of a chain when needed. It never
// clears an in-flight guard: if the board briefly leaves and returns before that
// tick lands, the existing tick resumes the chain without creating a duplicate.
func (m *rootModel) armWorkingAnimation() tea.Cmd {
	if !m.shouldAnimateWorking() || m.animatingWorking {
		return nil
	}
	m.animatingWorking = true
	return workingAnimationTick()
}

// ---------------------------------------------------------------------------
// Shared styling + formatting helpers.
// ---------------------------------------------------------------------------

// Terminal palette. These are the semantic Slate tokens shared with the mobile
// app and Brandbook v1; palette_test.go joins every value back to both sources.
// Colors degrade to plain text without a TTY, so layout tests — which strip
// ANSI — never see them.
//
// Every Style below is a package-level var (R4.1.1): general.go/launch.go's
// render paths reuse these instead of constructing a fresh lipgloss.NewStyle()
// on every render. styleGroup*/styleGroupHeader* mirror groupStyle/
// groupHeaderStyle's switch so a per-group color+bold combination is built once
// at init, not once per row per frame.
var (
	colAccent     = lipgloss.Color("#8eb4e6") // --p-hero
	colNeedsInput = lipgloss.Color("#8eb4e6") // --p-att: needs you / live
	colWorking    = lipgloss.Color("#6fc3bc") // --p-work
	colReview     = lipgloss.Color("#8cc49a") // --p-ok
	colCompleted  = lipgloss.Color("#66718a") // --p-ink3
	colError      = lipgloss.Color("#e5736b") // --p-err: failure / deny

	styleTitle  = lipgloss.NewStyle().Foreground(colAccent).Bold(true)
	styleDim    = lipgloss.NewStyle().Foreground(colCompleted)
	styleAgent  = lipgloss.NewStyle().Bold(true)
	styleAccent = lipgloss.NewStyle().Foreground(colAccent)
	styleError  = lipgloss.NewStyle().Foreground(colError)

	styleGroupNeedsInput = lipgloss.NewStyle().Foreground(colNeedsInput)
	styleGroupWorking    = lipgloss.NewStyle().Foreground(colWorking)
	styleGroupReview     = lipgloss.NewStyle().Foreground(colReview)
	styleGroupCompleted  = styleDim

	styleGroupHeaderNeedsInput = styleGroupNeedsInput.Bold(true)
	styleGroupHeaderWorking    = styleGroupWorking.Bold(true)
	styleGroupHeaderReview     = styleGroupReview.Bold(true)
	styleGroupHeaderCompleted  = styleGroupCompleted.Bold(true)
)

// groupStyle returns the pre-built plain per-group color style (mirrors the
// group->color mapping formerly in groupColor, now folded in here directly).
func groupStyle(g status.Group) lipgloss.Style {
	switch g {
	case status.GroupNeedsInput:
		return styleGroupNeedsInput
	case status.GroupWorking:
		return styleGroupWorking
	case status.GroupReadyForReview:
		return styleGroupReview
	default:
		return styleGroupCompleted
	}
}

// groupHeaderStyle returns the pre-built bold per-group header style.
func groupHeaderStyle(g status.Group) lipgloss.Style {
	switch g {
	case status.GroupNeedsInput:
		return styleGroupHeaderNeedsInput
	case status.GroupWorking:
		return styleGroupHeaderWorking
	case status.GroupReadyForReview:
		return styleGroupHeaderReview
	default:
		return styleGroupHeaderCompleted
	}
}

// groupHeader is the UPPERCASE section label for a group (fixed vocabulary).
func groupHeader(g status.Group) string {
	switch g {
	case status.GroupNeedsInput:
		return "NEEDS INPUT"
	case status.GroupWorking:
		return "WORKING"
	case status.GroupReadyForReview:
		return "READY FOR REVIEW"
	default:
		return "COMPLETED"
	}
}

var workingIconFrames = [...]string{"⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"}

// groupIcon is the leading glyph shown on each row of a group. Only Working is
// animated; its Braille orbit advances on the existing one-second repaint.
func groupIcon(g status.Group, frame uint64) string {
	switch g {
	case status.GroupNeedsInput:
		return "●"
	case status.GroupWorking:
		return workingIconFrames[frame%uint64(len(workingIconFrames))]
	case status.GroupReadyForReview:
		return "✓"
	default:
		return "─"
	}
}

// statusToken is the per-row status word: the group name, lowercased with the
// underscore rendered as a space ("needs_input" -> "needs input").
func attentionToken(s protocol.SessionView) string {
	if s.Group == status.GroupNeedsInput {
		switch s.Status.Interaction {
		case status.InteractionPermission:
			return "approval"
		case status.InteractionPrompt:
			return "question"
		case status.InteractionError:
			return "error"
		}
	}
	return statusToken(s.Group)
}

func statusToken(g status.Group) string {
	return strings.ReplaceAll(string(g), "_", " ")
}

// padRight pads s with spaces to a minimum display width; it never truncates, so
// callers can rely on the original text surviving intact.
// displayName is the identity shown for a session: its user-provided label when set,
// else the bare agent name. The fallback keeps the identity column non-blank when a
// session carries no name — an older, name-unaware daemon, or one launched before the
// field existed (P2 / version-skew safety).
func displayName(s protocol.SessionView) string {
	if s.Name != "" {
		return s.Name
	}
	return s.Agent
}

func padRight(s string, n int) string {
	if w := lipgloss.Width(s); w < n {
		return s + strings.Repeat(" ", n-w)
	}
	return s
}

// clampCells truncates s to at most n display cells (rune/width-aware), never
// splitting a wide rune. It operates on plain (un-styled) text, so callers must clamp
// before applying ANSI styling to avoid cutting an escape sequence mid-stream.
func clampCells(s string, n int) string {
	if n <= 0 {
		return ""
	}
	if lipgloss.Width(s) <= n {
		return s
	}
	var b strings.Builder
	w := 0
	for _, r := range s {
		rw := lipgloss.Width(string(r))
		if w+rw > n {
			break
		}
		b.WriteString(string(r))
		w += rw
	}
	return b.String()
}

// userHome resolves the current user's home directory, or "" if it cannot be
// determined. Used for the "~" cwd column and for launch-form tilde expansion.
func userHome() string {
	h, err := os.UserHomeDir()
	if err != nil {
		return ""
	}
	return h
}

// shortenCwd replaces a leading home directory with "~" (V-4 cwd column).
func shortenCwd(cwd string) string {
	home := userHome()
	if home == "" {
		return cwd
	}
	if cwd == home {
		return "~"
	}
	if strings.HasPrefix(cwd, home+"/") {
		return "~" + cwd[len(home):]
	}
	return cwd
}

// compactElapsed renders a duration as a single compact token: seconds, minutes,
// hours, or days ("41s", "12m", "1h", "3d").
func compactElapsed(d time.Duration) string {
	if d < 0 {
		d = 0
	}
	switch {
	case d < time.Minute:
		return itoa(int(d.Seconds())) + "s"
	case d < time.Hour:
		return itoa(int(d.Minutes())) + "m"
	case d < 24*time.Hour:
		return itoa(int(d.Hours())) + "h"
	default:
		days := int(d.Hours() / 24)
		// colElapsed includes one separator cell. Capping at four digits keeps even
		// schema-v0 sessions with a zero LastActivity inside the five-cell token.
		if days > 9999 {
			days = 9999
		}
		return itoa(days) + "d"
	}
}

// itoa is a tiny non-negative int formatter (avoids importing strconv widely).
func itoa(n int) string {
	if n == 0 {
		return "0"
	}
	var b [20]byte
	i := len(b)
	for n > 0 {
		i--
		b[i] = byte('0' + n%10)
		n /= 10
	}
	return string(b[i:])
}
