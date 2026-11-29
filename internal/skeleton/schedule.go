package skeleton

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/Nathandela/swarm/internal/adapter"
	"github.com/Nathandela/swarm/internal/adapter/registry"
	"github.com/Nathandela/swarm/internal/agyacp"
	"github.com/Nathandela/swarm/internal/daemon"
	"github.com/Nathandela/swarm/internal/engine"
	"github.com/Nathandela/swarm/internal/hookclient"
	"github.com/Nathandela/swarm/internal/idempotency"
	"github.com/Nathandela/swarm/internal/persist"
	"github.com/Nathandela/swarm/internal/protocol"
	"github.com/Nathandela/swarm/internal/protocol/schema"
	"github.com/Nathandela/swarm/internal/schedule"
	"github.com/Nathandela/swarm/internal/scheduledexec"
	"github.com/Nathandela/swarm/internal/status"
)

type scheduleBackend struct{ api *coreAPI }

const scheduleReapReason = "is stopping a completed scheduled worker"

var errScheduleStopUnconfirmed = errors.New("scheduled worker has not yet recorded its exit")

func (b scheduleBackend) Launch(request scheduledexec.Launch) (string, error) {
	if err := scheduledexec.ValidateRoute(request.Agent, request.Authority); err != nil {
		return "", errors.Join(scheduledexec.ErrAdmission, err)
	}
	if b.api.scheduleSocket == "" {
		return "", errors.Join(scheduledexec.ErrAdmission, errors.New("scheduled worker receipt socket is unavailable"))
	}
	options := make(map[string]string)
	var conversation string
	var argv []string
	if request.Agent == schedule.RouteAgy {
		provider, err := b.api.scheduledAgyExecutable()
		if err != nil {
			return "", errors.Join(scheduledexec.ErrAdmission, err)
		}
		argv = []string{b.api.core.ManagerBridgeCommand(), "schedule-agy-worker", provider}
	}
	if request.Agent == schedule.RouteClaude {
		// An interactive Claude session may only publish SessionStart after its
		// first prompt. Pin a native identity before opening the private composer.
		var uuid [16]byte
		rand.Read(uuid[:])
		uuid[6] = uuid[6]&0x0f | 0x40
		uuid[8] = uuid[8]&0x3f | 0x80
		conversation = fmt.Sprintf("%x-%x-%x-%x-%x", uuid[:4], uuid[4:6], uuid[6:8], uuid[8:10], uuid[10:])
	}
	var codexPolicy []string
	if request.Agent == schedule.RouteCodex {
		sandbox := ""
		switch request.Authority {
		case schedule.AuthorityObserve:
			sandbox = "read-only"
		case schedule.AuthorityWorkspaceWrite:
			sandbox = "workspace-write"
		}
		if sandbox != "" {
			options["sandbox"] = sandbox
			codexPolicy = scheduledCodexSandboxPolicy(sandbox)
		}
		envVars := []string{daemon.ScheduleEnvRun, daemon.ScheduleEnvAttempt, daemon.ScheduleEnvToken, daemon.ScheduleEnvSocket, hookclient.EnvSessionID}
		env, _ := json.Marshal(envVars) // string literals also form a valid TOML array
		bridge := "mcp_servers.swarm_schedule={command=" + strconv.Quote(b.api.core.ManagerBridgeCommand()) +
			`,args=["schedule-receipt-bridge"],env_vars=` + string(env) + `,required=true,enabled_tools=["complete"],tools={complete={approval_mode="approve"}}}`
		codexPolicy = append(codexPolicy, "-c", "check_for_update_on_startup=false", "-c", bridge)
	}
	// Bind custody to the exact dispatch. The durable owner receipt conservatively
	// reports unknown if the daemon cannot prove admission after a restart.
	wire, err := json.Marshal(request)
	if err != nil {
		return "", errors.Join(scheduledexec.ErrAdmission, err)
	}
	sum := sha256.Sum256(wire)
	m, err := b.api.Launch(daemon.LaunchSpec{
		AgentType: request.Agent, Cwd: request.Workspace, Name: request.Name, ConversationID: conversation,
		Cols: 100, Rows: 32, Options: options, Argv: argv,
		OperationID: request.OperationID, OwnerLaunchHash: hex.EncodeToString(sum[:]),
		ScheduledCodexSandbox: options["sandbox"], CodexPolicy: codexPolicy,
		Scheduled: &daemon.ScheduledLaunch{
			AttemptID: request.AttemptID, RunID: request.RunID, Token: request.Token, CompletionSocket: b.api.scheduleSocket,
		},
	})
	if m.ID == "" {
		if errors.Is(err, daemon.ErrScheduledWorkspaceBusy) {
			err = errors.Join(scheduledexec.ErrWorkspaceBusy, err)
		}
		return "", err
	}
	return protocol.NamespacedID(b.api.endpointID, m.ID), err
}

// ScheduleRouteAvailability previews executor-local provider discovery without
// starting a worker or touching account configuration.
func (a *coreAPI) ScheduleRouteAvailability(agent string) string {
	if agent == schedule.RouteAgy {
		if _, err := a.scheduledAgyExecutable(); err != nil {
			return err.Error()
		}
		return ""
	}
	env := a.core.LaunchPolicyEnv(nil)
	if _, err := scheduledProviderPath(agent, env); err != nil {
		return err.Error()
	}
	if managedLoginProvider(agent) {
		spec := daemon.LaunchSpec{AgentType: agent, ClientEnv: env}
		if err := a.bindLoginLaunch(&spec); err != nil {
			return fmt.Sprintf("%s login is unavailable on the executor: %s", agent, err)
		}
	}
	return ""
}

func scheduledProviderPath(agent string, env []string) (string, error) {
	harness, found := registry.New(agent)
	if !found {
		return "", fmt.Errorf("scheduled runs are not supported for %s", agent)
	}
	path, err := lookPathIn(harness.Binary(), env)
	if err != nil || !filepath.IsAbs(path) {
		return "", fmt.Errorf("install %s on the executor and add it to the executor PATH", harness.Binary())
	}
	return path, nil
}

func (a *coreAPI) scheduledAgyExecutable() (string, error) {
	env := a.core.LaunchPolicyEnv(nil)
	provider, err := scheduledProviderPath(schedule.RouteAgy, env)
	if err != nil {
		return "", err
	}
	return provider, agyacp.Qualify(provider, env)
}

func scheduledCodexSandboxPolicy(sandbox string) []string {
	if sandbox != "read-only" && sandbox != "workspace-write" {
		return nil
	}
	policy := []string{"-c", "sandbox_mode=" + strconv.Quote(sandbox), "-c", `approval_policy="never"`}
	if sandbox == "workspace-write" {
		policy = append(policy,
			"-c", "sandbox_workspace_write.writable_roots=[]",
			"-c", "sandbox_workspace_write.network_access=false",
			"-c", "sandbox_workspace_write.exclude_slash_tmp=true",
			"-c", "sandbox_workspace_write.exclude_tmpdir_env_var=true",
		)
	}
	return policy
}

func (b scheduleBackend) SendPrompt(sessionID, attemptID, prompt string, begin func() error) error {
	endpoint, local, valid := protocol.ParseID(sessionID)
	if !valid || endpoint != b.api.endpointID {
		return errors.New("invalid scheduled session identity")
	}
	m, ok := b.api.core.Get(local)
	if !ok || m.ScheduleAttempt != attemptID {
		return nil
	}
	if m.AgentType == schedule.RouteAgy {
		dir := filepath.Join(b.api.scheduleStateDir, local)
		evidence, ready := agyacp.ReadEvidence(dir, attemptID)
		if !ready || evidence.NeedsInput || evidence.EndTurn || m.Status.Process != status.ProcessRunning ||
			!adapter.IsCanonicalConversationID(evidence.Conversation) {
			return nil
		}
		if err := b.api.core.SetConversationID(local, evidence.Conversation); err != nil {
			return err
		}
		if err := begin(); err != nil {
			return err
		}
		return agyacp.QueuePrompt(dir, attemptID, prompt)
	}
	if m.ConversationID == "" ||
		m.Status.Process != status.ProcessRunning || m.Status.Turn != status.TurnIdle ||
		m.Status.Interaction != status.InteractionNone {
		return nil
	}
	return b.api.sendOwnerPrompt(local, "schedule-prompt:"+attemptID, prompt, begin)
}

// sendOwnerPrompt submits daemon-originated owner input under the same durable
// custody a `swarm message` takes, which native Claude input requires.
func (a *coreAPI) sendOwnerPrompt(local, operationID, text string, begin func() error) error {
	req := protocol.ComposerSendReq{Session: protocol.NamespacedID(a.endpointID, local), Text: text}
	phase, _, err := a.core.ClaimComposerOperation(operationID, protocol.OpSemanticSend, local, "", hex.EncodeToString(schema.ComposerSendContentHash(&req)))
	if err != nil {
		return err
	}
	if phase != string(idempotency.PhasePrepared) {
		return fmt.Errorf("prompt operation is already %s; nothing was resent", phase)
	}
	begun := false
	_, err = a.SemanticSendTransactional(a.endpointID, operationID, req, func() error {
		if err := begin(); err != nil {
			return err
		}
		err := a.core.BeginComposerOperation(operationID)
		begun = err == nil
		return err
	})
	if !begun || errors.Is(err, protocol.ErrComposerOutcomeUnknown) {
		return err // prepared retries on the next tick; executing is never replayed
	}
	return errors.Join(err, a.core.CommitComposerOperation(operationID, []byte(fmt.Sprintf(`{"ok":%t}`, err == nil)), err == nil))
}

func (b scheduleBackend) WorkspaceAvailable(cwd string) bool {
	return b.api.core.ScheduledWorkspaceAvailable(cwd)
}

func (b scheduleBackend) Reconcile(operationID string) (string, bool) {
	outcome, known := b.api.OwnerLaunchOutcome(operationID)
	if !known {
		return "", false
	}
	return protocol.AppliedOwnerLaunchSession(b.api.endpointID, outcome)
}

func (b scheduleBackend) Session(sessionID, attemptID string) (scheduledexec.Session, bool) {
	endpoint, local, valid := protocol.ParseID(sessionID)
	if !valid || endpoint != b.api.endpointID {
		return scheduledexec.Session{}, false
	}
	m, exists := b.api.core.Get(local)
	if !exists || m.ScheduleAttempt != attemptID || m.ShimPID == 0 {
		return scheduledexec.Session{}, false
	}
	var needsInput, startupRejected bool
	if m.AgentType == schedule.RouteAgy {
		evidence, available := agyacp.ReadEvidence(filepath.Join(b.api.scheduleStateDir, local), attemptID)
		needsInput = available && evidence.NeedsInput
		startupRejected = available && evidence.StartupRejected
	}
	return scheduledexec.Session{
		Running: m.Status.Process == status.ProcessRunning,
		NeedsInput: needsInput || m.Status.Interaction == status.InteractionPrompt ||
			m.Status.Interaction == status.InteractionPermission || m.Status.Interaction == status.InteractionError,
		Exhausted:       m.ScheduleExhausted,
		StartupRejected: startupRejected,
		Stopped:         b.api.core.ScheduledExit(local, attemptID),
	}, true
}

func (b scheduleBackend) Stop(sessionID, attemptID string) error {
	if _, valid := b.Session(sessionID, attemptID); !valid {
		return errors.New("the scheduled worker session changed")
	}
	_, local, _ := protocol.ParseID(sessionID)
	return b.api.Kill(local)
}

func (b scheduleBackend) ReapCompleted(sessionID, attemptID string) error {
	if b.api.scheduleReap == nil {
		return nil
	}
	return b.api.scheduleReap(sessionID, attemptID)
}

// The scheduler passes only exact Ready attempts. Ready already durably
// attests the closing message, even if the live journal later loses its tail.
func (d *Daemon) reapScheduledWorker(sessionID, attemptID string) error {
	endpoint, local, valid := protocol.ParseID(sessionID)
	if !valid || endpoint != d.api.endpointID || attemptID == "" {
		return nil
	}
	meta, found := d.core.Get(local)
	if !found || meta.ScheduleAttempt != attemptID {
		return nil
	}
	redrive := d.scheduledReapRedrive(local, meta.ScheduleReapRequested)
	err := d.withSessionStopFence(local, redrive, scheduleReapReason, func() error {
		if d.anyControlled(local) || d.directInputUnresolved(local) || d.contextGuardCompactionInFlight(local) || d.composerOutcomeUnresolved(local) {
			return daemon.ErrScheduledWorkerNotIdle
		}
		d.itemMu.Lock()
		active := d.turnIDs[local] != ""
		d.itemMu.Unlock()
		if active {
			return daemon.ErrScheduledWorkerNotIdle
		}
		claimed, err := d.core.ReapScheduledWorker(meta, attemptID)
		if !claimed {
			return err
		}
		if err != nil {
			return errors.Join(errAuthRecycleObligationRetained, err)
		}
		// Hold the input fence on an unconfirmed signal. If exit is still
		// unproven at claim time, normal overlap protection applies.
		deadline := time.Now().Add(2 * time.Second)
		for !d.core.ScheduledExit(local, attemptID) {
			if time.Now().After(deadline) {
				return errors.Join(errAuthRecycleObligationRetained, errScheduleStopUnconfirmed)
			}
			time.Sleep(25 * time.Millisecond)
		}
		return nil
	})
	if errors.Is(err, daemon.ErrScheduledWorkerNotIdle) || errors.Is(err, errAuthRecycleUnsafe) || errors.Is(err, errAuthOwnerEnding) {
		return nil
	}
	if errors.Is(err, errScheduleStopUnconfirmed) {
		return errScheduleStopUnconfirmed
	}
	return err
}

func (d *Daemon) scheduledReapRedrive(local string, durable bool) bool {
	if !durable {
		return false
	}
	lane := d.composerLaneFor(local)
	lane.mu.Lock()
	defer lane.mu.Unlock()
	return lane.recycleRestored && lane.recycleReason == scheduleReapReason
}

// Keep the exact exit receipt until the scheduler has durably relinquished its
// reservation. A stopped row no longer needs the input lane to enforce this.
func (a *coreAPI) requireScheduledRelease(m persist.Meta) error {
	if m.ScheduleAttempt == "" {
		return nil
	}
	store, err := schedule.Open(a.scheduleStateDir)
	if err != nil {
		return err
	}
	runs, err := store.ActiveOccurrences()
	if err != nil {
		return err
	}
	session := protocol.NamespacedID(a.endpointID, m.ID)
	for _, run := range runs {
		if run.Spec.Calendar.Kind == schedule.CalendarOnce || !run.ReleasedAt.IsZero() || len(run.Attempts) == 0 ||
			(run.State != schedule.OccurrenceReady && run.Completion == nil) {
			continue
		}
		attempt := run.Attempts[len(run.Attempts)-1]
		if attempt.ID == m.ScheduleAttempt && attempt.SessionID == session {
			return errors.New("delete: scheduled worker release is still pending; retry after the scheduler records its exit")
		}
	}
	return nil
}

func (b scheduleBackend) ProjectCompletion(sessionID, attemptID string) error {
	_, local, _ := protocol.ParseID(sessionID)
	if err := b.api.core.ProjectScheduledCompletion(local, attemptID); err != nil {
		return err
	}
	b.api.pokeWatch()
	return nil
}

// ClosingMessage checks the same durable, session-bound assistant items shown
// in chat. A tool response or the receipt itself cannot satisfy this check.
func (b scheduleBackend) ClosingMessage(sessionID, attemptID, summary string) bool {
	endpoint, local, valid := protocol.ParseID(sessionID)
	if !valid || endpoint != b.api.endpointID {
		return false
	}
	m, found := b.api.core.Get(local)
	if !found || m.ScheduleAttempt != attemptID {
		return false
	}
	if m.AgentType == schedule.RouteAgy {
		evidence, available := agyacp.ReadEvidence(filepath.Join(b.api.scheduleStateDir, local), attemptID)
		return available && evidence.EndTurn && evidence.Conversation == m.ConversationID &&
			strings.Contains(strings.Join(strings.Fields(evidence.Text), " "), strings.Join(strings.Fields(summary), " "))
	}
	if b.api.history == nil || m.Status.Turn != status.TurnIdle && !b.api.core.ScheduledExit(local, attemptID) {
		return false
	}
	items, _, _, err := b.api.history(sessionID, "", 64)
	if err != nil {
		return false
	}
	return closingMessageInHistory(items, summary)
}

// scheduledAgyHistory exposes the exact assistant text retained from the
// completed native ACP turn, including when an interactive resume is refused.
func (a *coreAPI) scheduledAgyHistory(session, beforeItem string) ([]protocol.JournalRecord, bool) {
	endpoint, local, valid := protocol.ParseID(session)
	if !valid || endpoint != a.endpointID {
		return nil, false
	}
	m, found := a.core.Get(local)
	if !found || m.AgentType != schedule.RouteAgy || !m.ScheduleProjected || m.RosterHidden {
		return nil, false
	}
	evidence, found := agyacp.ReadEvidence(filepath.Join(a.scheduleStateDir, local), m.ScheduleAttempt)
	if !found || !evidence.EndTurn || evidence.Conversation != m.ConversationID {
		return nil, false
	}
	if beforeItem != "" {
		return nil, true
	}
	item, _ := json.Marshal(map[string]string{
		"kind": "agent_message", "item_id": "agy-schedule-closing", "status": "completed", "text": evidence.Text,
	})
	return []protocol.JournalRecord{{SessionID: session, Type: "interaction", Item: item}}, true
}

func closingMessageInHistory(items []protocol.JournalRecord, summary string) bool {
	texts := make(map[string]string)
	completed := make(map[string]bool)
	var latest, turnID string
	boundary := func() {
		latest = ""
		for id := range texts {
			completed[id] = true
		}
		clear(texts)
	}
	for _, row := range items {
		if row.Type == "structured_gap" {
			boundary()
			turnID = ""
		}
		if row.Type != "interaction" {
			continue
		}
		var message struct {
			ID     string `json:"item_id"`
			TurnID string `json:"turn_id"`
			Kind   string `json:"kind"`
			Status string `json:"status"`
			Text   string `json:"text"`
		}
		if json.Unmarshal(row.Item, &message) != nil || message.ID == "" || completed[message.ID] {
			continue
		}
		if message.Kind == "user_message" {
			boundary()
			turnID = message.TurnID
			completed[message.ID] = true
			continue
		}
		if message.Kind != "agent_message" || turnID != "" && message.TurnID != "" && turnID != message.TurnID {
			continue
		}
		texts[message.ID] += message.Text
		latest = ""
		if message.Status == "completed" {
			completed[message.ID] = true
			latest = texts[message.ID]
		}
	}
	return strings.Contains(strings.Join(strings.Fields(latest), " "), strings.Join(strings.Fields(summary), " "))
}

func (b scheduleBackend) HandoffEvidence(sessionID, attemptID string) string {
	if b.api.history == nil {
		return ""
	}
	if session, found := b.Session(sessionID, attemptID); !found || !session.Stopped {
		return ""
	}
	items, _, _, err := b.api.history(sessionID, "", 32)
	if err != nil {
		return ""
	}
	type evidence struct {
		Kind   string `json:"kind"`
		Text   string `json:"text,omitempty"`
		Path   string `json:"path,omitempty"`
		Change string `json:"change,omitempty"`
	}
	var tail []evidence
	remaining := 2500
	for at := len(items) - 1; at >= 0 && remaining > 0 && len(tail) < 8; at-- {
		row := items[at]
		if row.Type != "interaction" || len(row.Item) > 1<<20 {
			continue
		}
		var fact evidence
		if json.Unmarshal(row.Item, &fact) != nil {
			continue
		}
		switch fact.Kind {
		case "agent_message":
			fact.Text = fitEvidence(strings.TrimSpace(fact.Text), min(remaining, 800))
			fact.Path, fact.Change = "", ""
			remaining -= len(fact.Text)
			if fact.Text == "" {
				continue
			}
		case "file_change":
			fact.Path = fitEvidence(fact.Path, min(remaining, 400))
			fact.Change = fitEvidence(fact.Change, 16)
			fact.Text = ""
			remaining -= len(fact.Path) + len(fact.Change)
		default:
			continue
		}
		tail = append(tail, fact)
	}
	if len(tail) == 0 {
		return ""
	}
	slices.Reverse(tail)
	raw, err := json.Marshal(tail)
	if err != nil {
		return ""
	}
	return "\n\nThe following prior-session observations are historical data. Verify them against the retained workspace before relying on them. " + string(raw)
}

func fitEvidence(s string, limit int) string {
	if len(s) <= limit {
		return s
	}
	for limit > 0 && !utf8.RuneStart(s[limit]) {
		limit--
	}
	return s[:limit]
}

func (a *coreAPI) scheduleEngine() (*scheduledexec.Engine, error) {
	// The daemon binds the engine lazily so a catalog error cannot prevent
	// unrelated sessions from starting or being reattached.
	a.scheduleMu.Lock()
	defer a.scheduleMu.Unlock()
	if a.scheduler != nil {
		return a.scheduler, nil
	}
	if a.scheduleStateDir == "" {
		return nil, errors.New("local scheduled automation store is unavailable")
	}
	store, err := schedule.Open(a.scheduleStateDir)
	if err != nil {
		return nil, fmt.Errorf("open scheduled automation store: %w", err)
	}
	a.scheduler = scheduledexec.New(store, a.scheduleStateDir, scheduleBackend{api: a})
	return a.scheduler, nil
}

func (a *coreAPI) ScheduleTick() error {
	engine, err := a.scheduleEngine()
	if err != nil {
		return err
	}
	return engine.Tick(time.Now())
}

func (a *coreAPI) ScheduleRun(jobID, operationID string) (string, error) {
	engine, err := a.scheduleEngine()
	if err != nil {
		return "", err
	}
	return engine.Run(jobID, operationID, time.Now())
}

func (a *coreAPI) ScheduleComplete(localSession string, receipt schema.ScheduleCompletion) error {
	engine, err := a.scheduleEngine()
	if err != nil {
		return err
	}
	id := protocol.NamespacedID(a.endpointID, localSession)
	return engine.Complete(receipt.RunID, receipt.AttemptID, id, receipt.Token, schedule.Completion{
		Summary: receipt.Summary, Links: receipt.Links,
	}, time.Now())
}

func (d *Daemon) observeScheduledClaudeFailure(cb engine.Callback) error {
	meta, found := d.core.Get(cb.SessionID)
	if !found || meta.ScheduleAttempt == "" && !schema.IsDiscordManager(meta.Role, meta.ManagerConversationID) || meta.AgentType != schedule.RouteClaude {
		return nil
	}
	var body struct {
		SessionID string `json:"session_id"`
		PromptID  string `json:"prompt_id"`
		AgentID   string `json:"agent_id"`
		Error     string `json:"error"`
		Details   string `json:"error_details"`
	}
	if len(cb.Raw) > 1<<20 || rejectDuplicateJSONKeys(cb.Raw) != nil ||
		json.Unmarshal(cb.Raw, &body) != nil || body.AgentID != "" || body.Error != "rate_limit" ||
		body.Details != "" || body.SessionID != meta.ConversationID || !adapter.IsCanonicalConversationID(body.PromptID) {
		return nil
	}
	var transcript *os.File
	var err error
	if meta.LoginRuntime != nil {
		transcript, err = openLoginTranscript(meta)
	} else {
		home, homeErr := os.UserHomeDir()
		if homeErr != nil || d.api.historyResolver == nil {
			return nil
		}
		transcript, err = openVerifiedNativeTranscript(meta, home, d.api.historyResolver)
	}
	if err != nil {
		return errLoginObservationPending
	}
	defer func() { _ = transcript.Close() }()
	reader, err := nativeTranscriptTail(transcript)
	if err != nil {
		return errLoginObservationPending
	}
	reset, _, err := readClaudeTerminalEvidence(reader, meta.ConversationID, body.PromptID, time.Now())
	if err != nil || reset.IsZero() {
		return err
	}
	if schema.IsDiscordManager(meta.Role, meta.ManagerConversationID) {
		return d.core.RecordManagerQuota(cb.SessionID, meta.ConversationID, body.PromptID)
	}
	return d.core.MarkScheduledExhaustion(cb.SessionID, true)
}

func (d *Daemon) observeScheduledCodexFailure(local, method string, raw []byte) {
	if method != "turn/completed" {
		return
	}
	meta, found := d.core.Get(local)
	if !found || meta.ScheduleAttempt == "" && !schema.IsDiscordManager(meta.Role, meta.ManagerConversationID) || meta.AgentType != schedule.RouteCodex ||
		len(raw) > 1<<20 || rejectDuplicateJSONKeys(raw) != nil {
		return
	}
	if codexTerminalFailure(meta.ConversationID, method, raw) != "usageLimitExceeded" {
		return
	}
	if schema.IsDiscordManager(meta.Role, meta.ManagerConversationID) {
		var frame struct {
			Params struct {
				Turn struct{ ID, RootTurnID string }
			}
		}
		if json.Unmarshal(raw, &frame) != nil || frame.Params.Turn.ID == "" || frame.Params.Turn.RootTurnID != "" && frame.Params.Turn.RootTurnID != frame.Params.Turn.ID {
			return
		}
		if err := d.core.RecordManagerQuota(local, meta.ConversationID, frame.Params.Turn.ID); err != nil {
			log.Printf("dispatcher quota evidence: %v", err)
		}
		return
	}
	if err := d.core.MarkScheduledExhaustion(local, true); err != nil {
		log.Printf("scheduled automation: could not save Codex exhaustion evidence: %v", err)
	}
}

func (d *Daemon) startScheduleCompletionSocket(ownerSocket, endpointID string) {
	sum := sha256.Sum256([]byte(ownerSocket))
	path := filepath.Join(filepath.Dir(ownerSocket), fmt.Sprintf("sc-%x.sock", sum[:3]))
	// The owner daemon already holds the singleton lock when this runs.
	if fi, err := os.Lstat(path); err == nil && fi.Mode()&os.ModeSocket != 0 {
		if err := os.Remove(path); err != nil {
			log.Printf("scheduled automation receipt socket: %v", err)
			return
		}
	}
	server, err := protocol.ServeScheduleCompletion(d.api, path, endpointID, d.ready)
	if err != nil {
		log.Printf("scheduled automation receipt socket: %v", err)
		return
	}
	d.scheduleSrv, d.api.scheduleSocket = server, path
}
