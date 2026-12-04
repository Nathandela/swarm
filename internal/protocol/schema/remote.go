package schema

import (
	"encoding/json"
	"time"

	"github.com/Nathandela/swarm/internal/status"
)

// ErrorCode is the stable machine-readable refusal-reason taxonomy every
// R-POL/R-KS/R-IDP/R-REL refusal carries (plan R-PROT.7, amendment D.0-A11), so the
// phone can drive retry policy — a string-only error cannot. It rides on
// Control.error_code alongside the human-readable Error prose.
type ErrorCode string

const (
	CodePolicy     ErrorCode = "policy"
	CodeKillSwitch ErrorCode = "kill_switch"
	// CodeRateLimit is RESERVED: no daemon or gateway site produces it (agents-tracker-ksvb.9
	// verified this by grep -- every throttle in the repo lives on a different wire vocabulary).
	// internal/remote/relay/errors.go's codeQuotaExceeded is the relay's OWN connection
	// protocol, not Control.error_code. internal/protocol/pairing.go's PairFailRateLimited is
	// the closed PairFailure enum, a different wire field. And the one path that DOES see a
	// relay quota refusal -- remotegw's outbound append handling -- deliberately does NOT
	// promote it to a definitive machine-side refusal (ADR-007 B125/B127: the relay is the
	// adversary for that read, so its error code is evidence about nothing). The daemon's
	// inbound command path (internal/protocol/server.go, replyErrorCode's call sites) has no
	// rate limiter of its own to seal this from. Left in place for the day one exists:
	// ErrorCode.Transient() below, android CommandVerdict.kt's REFUSED_TRANSIENTLY/RETRY_HINT,
	// and MachineAndLaunch.kt's LaunchResult.REFUSED_TRANSIENTLY all already read it.
	CodeRateLimit     ErrorCode = "rate_limit"
	CodeStaleApproval ErrorCode = "stale_approval"
	CodeNotAuthorized ErrorCode = "not_authorized"
	CodeInvalidField  ErrorCode = "invalid_field"
	// CodeNotImplemented is the SEALED, STABLE refusal a Wave R1 semantic op (playbook
	// §6.3, ADR-017 T5) answers once it is authorized but has no real handler yet: a name
	// the daemon KNOWS (mapped in actionClass, reachable past requireRemoteAuthz) rather
	// than a name it has never heard of. Distinct from CodeNotAuthorized (the signature/
	// capability gate failed) and CodeInvalidField (a structural or body-version failure);
	// "recognised, not yet served" is a different fact from either.
	CodeNotImplemented ErrorCode = "op_not_implemented"
	// CodeStaleRevision is the stable CAS refusal for daemon-global settings. A
	// caller must re-read the current document rather than overwrite another owner
	// update with a stale revision.
	CodeStaleRevision ErrorCode = "stale_revision"
	// CodeWorktreeOwnershipUnverified is the stable owner-tier refusal when
	// deleting a session whose legacy worktree checkout lacks automated
	// ownership proof. Clients that negotiated delete-worktree-override may
	// explicitly retry with delete_worktree set to "keep" or "force".
	CodeWorktreeOwnershipUnverified ErrorCode = "worktree_ownership_unverified"
)

// Transient reports whether a refusal is worth retrying: only rate_limit is
// transient; policy / kill_switch / stale_approval / not_authorized / invalid_field
// are permanent (retrying reproduces the same refusal).
func (c ErrorCode) Transient() bool { return c == CodeRateLimit }

// JournalRecord is one wire-facing journal event (R-PROT.3). It mirrors the
// daemon journal's record fields the phone needs. Interaction and structured-gap
// payloads cross as Item; a capability-transition payload crosses as Capabilities.
type JournalRecord struct {
	SessionInstance string       `json:"session_instance,omitempty"`
	Role            string       `json:"role,omitempty"`
	Cursor          uint64       `json:"cursor"`
	SessionID       string       `json:"session_id"`
	Type            string       `json:"type"`
	Group           status.Group `json:"group,omitempty"`
	// Agent is the session's agent identity (persist.Meta.AgentType), carried so the
	// phone can label a session with the CLI running it. Like Group it is omitempty
	// because most record types do not carry it: the roster snapshot does, and a bare
	// event may not. An absent agent means the record does not carry one -- readers must
	// not read the empty string as an agent named "".
	Agent string `json:"agent,omitempty"`
	// Item is one unit of the phone's chat transcript (ADR-009,
	// docs/specifications/interaction-schema.md §1 and §2). It is populated when Type is
	// "interaction" or "structured_gap", where the daemon payload IS transcript content;
	// every other type's payload stays daemon-internal, except the separately validated
	// capability-transition record below. In all cases,
	// internal/skeleton/api.go's toWireJournalRecord is the sole producer of this field.
	//
	// It is carried raw. The gateway seals and forwards items and parses none of them
	// (interaction-schema.md §10), so the item's `kind` discriminator is only ever read
	// inside the AEAD-covered plaintext and never reaches SenderKeyID or EpochID
	// (IS-LAYER-2, PB-SYNC-1). An unknown kind or an unknown field costs a consumer a skip,
	// not a decode failure (IS-COMPAT-1/-2). omitempty keeps every record type that
	// predates the field byte-identical.
	//
	// Documenting it is a PROCEDURAL obligation, not a fenced one: GG-7's drift check
	// (internal/protocol/protocolmd_test.go) reflects Control, SessionView, LaunchReq and
	// TerminalSnapshot only, so no build fails on a missing row. Its row lives in
	// docs/specifications/protocol.md under "The JournalRecord message" and was written in
	// the same change as this field.
	Item json.RawMessage `json:"item,omitempty"`
	// Name is the session's user-given label (persist.Meta.Name), carried so the phone can
	// head a row with what a person called the session rather than the random local id.
	// Like Agent it is omitempty because most record types do not carry it, and because most
	// sessions are never labelled at all: an absent name means the record carries none --
	// readers must fall back to the id and must never fabricate a label (ADR-007 B135).
	//
	// A daemon predating this field simply omits the key, and the phone then renders exactly
	// what it renders today (mobile/namefacade_test.go pins that compatibility).
	Name string `json:"name,omitempty"`
	// Capabilities is the session's daemon-authored capability record (ADR-017 T2),
	// carried on ROSTER records and on the cursor-ordered "capability_transition" event.
	// A transition carries its own historical value; it is never reconstructed from a
	// current roster lookup. The phone reads this record rather than inferring support.
	//
	// It is a POINTER with omitempty because absence is wire-distinguishable ON PURPOSE
	// (T2-a): "no record" and terminal_fallback=false take ONE code path, and a reader
	// that could not tell them apart would have to guess about every pre-R8 session. A
	// daemon predating this field simply omits the key, and the phone then renders the
	// status card, which is the honest answer for a session whose machine cannot say what
	// it supports.
	Capabilities *SessionCapabilities `json:"capabilities,omitempty"`
	// TS is the daemon's own stamp of when this record was appended (journal.Record.TS),
	// carried so the Activity screen can show a time that a MACHINE clock produced
	// (phone-refit-playbook W7.4). A roster record is never appended and carries none.
	// omitzero: a zero stamp is absent on the wire, never the epoch, and every record written
	// before this field existed serialises byte-identically.
	TS time.Time `json:"ts,omitzero"`
	// StateSince is the MACHINE's stamp of when the session entered its CURRENT state
	// (persist.Meta.EffectiveGroupEnteredAt()), carried on roster records and the four
	// journalworthy transitions so an Inbox row can say how long the session has been in the
	// state it shows (W7.1). It is the session's stamp, not this record's, and it is not
	// LastActivity, which moves only at launch and exit; a record whose meta carried no
	// instant omits it, for TS's reason.
	StateSince time.Time `json:"state_since,omitzero"`
}

// Canonical action strings signed over the remote command tuple (D4/R-POL.9). They
// are a wire contract: the phone-core signs the SAME string the daemon authorizes
// against, so they must never drift. Each maps to a capability action class in the
// authenticator (launch/kill/delete are all control-class).
const (
	ActionLaunch       = "launch"
	ActionKill         = "kill"
	ActionDelete       = "delete"
	ActionApprove      = "approve"
	ActionDeviceRevoke = "device_revoke"
	ActionTakeControl  = "take_control"

	// ActionTerminalWatch / ActionTerminalUnwatch start/stop a server-rendered terminal
	// peek for a session (A7 F2 wiring). Unlike the mutating actions above they are a
	// READ: the phone seals an UNSIGNED RemoteCommand carrying only the action + target
	// session, and the gateway routes it to its TerminalWatcher WITHOUT forwarding to the
	// daemon's device authenticator. The daemon still gates the peek itself (cap
	// remote-gateway + the kill switch, re-checked per snapshot in handleTerminalSubscribe),
	// so no device signature is required to merely ask the gateway to open the read.
	ActionTerminalWatch   = "terminal_watch"
	ActionTerminalUnwatch = "terminal_unwatch"

	// ActionTerminalRenew renews a live watch's HORIZON (ADR-017 amendment T4-b). It joins
	// the two reads above VERBATIM -- UNSIGNED, no actionClass entry, routed by the gateway
	// to its TerminalWatcher and never forwarded to the daemon's device authenticator --
	// because it is strictly WEAKER than the watch it renews: it never starts a peek, it
	// only extends one the capability gate already permitted.
	//
	// It exists because Watch/Unwatch/Close were the whole lifecycle, so a phone that
	// simply STOPPED READING left the machine rendering full screens, sealing them and
	// appending them against the shared 8-appends/s budget indefinitely, and building a
	// backlog the phone then replayed. The renewal is the only evidence the machine has
	// that anyone is still looking.
	ActionTerminalRenew = "terminal_renew"

	// ActionTerminalInput / ActionTerminalControlKeepalive are ADR-017 T6's two UNSIGNED
	// frame kinds, and they are exactly two: the exception to full-body signatures is held
	// to two body types and one live generation, which is what keeps it an exception
	// rather than a policy.
	//
	// They join journal_resync's class VERBATIM -- UNSIGNED, no actionClass entry, sealed
	// under the epoch content key and forwarded to the daemon as a plain op -- because
	// what authorises them is not a per-frame signature but the E2EE frame's authenticated
	// sender and sequence PLUS the confirmed control generation the daemon re-evaluates on
	// every frame (T6-e). ADR-007's 2026-07-24 Decision 1 is the same exception, and this
	// is deliberately the same one rather than a second.
	ActionTerminalInput            = "terminal_input"
	ActionTerminalControlKeepalive = "terminal_control_keepalive"

	// ActionJournalResync asks the gateway to republish an atomic roster+events snapshot
	// so the phone can repair a stale journal channel (PB-SYNC-2). Like the two reads
	// above and UNLIKE ActionPushPrefs it is UNSIGNED and is NOT forwarded to the daemon's
	// device authenticator, and that is PB-SYNC-5's decision rather than an omission.
	//
	// A device-SIGNED resync walks into a trap the spec names: actionClass
	// (internal/skeleton/deviceauth.go) is a CLOSED switch that fails closed on an
	// unmapped action, the only fitting existing class is ActionControl -- which would make
	// a READ REPAIR require the control tier -- and device capability is pinned at
	// enrollment and never read from the wire, so an observe-tier device could never
	// resync its own view at all. Sealing under the epoch content key is already proof the
	// asker is the paired device; the gate that matters is the DAEMON's, which serves
	// journal_read on the negotiated `journal` capability plus the kill switch
	// (PB-SYNC-4). This constant therefore has NO actionClass mapping, exactly as
	// terminal_watch and terminal_unwatch have none.
	ActionJournalResync = "journal_resync"

	// ActionInteractionHistory / ActionInteractionDetail are Mirror M3.1/M3.3's two reads
	// (ADR-014). They join journal_resync's class VERBATIM -- UNSIGNED, no actionClass
	// entry, forwarded to the daemon as a plain op and gated THERE on the negotiated
	// `journal` capability and the kill switch, exactly as handleJournalRead is. They ride
	// bodies (before_item/limit, item_id) which the gateway carries but never reads, and
	// which the gateway REFUSES to forward stripped: a bodyless history read would reach
	// the daemon as a page request naming no item and surface as some other refusal for a
	// frame that merely lost its payload (launch/approve/session_launch/composer_send's
	// rule, inherited by the two reads).
	ActionInteractionHistory = "interaction_history"
	ActionInteractionDetail  = "interaction_detail"

	// ActionPushPrefs sets the machine-side push preference for the signing device
	// (PB-PUSH-8): which categories of transition may wake it. Unlike the reads above it
	// IS signed and IS forwarded to the daemon's device authenticator -- the gateway holds
	// no device key, so a locally-decided preference would let anyone who can inject a
	// plaintext-shaped mailbox frame silence the owner's notifications. Its capability
	// class is READ (skeleton/deviceauth.go): it cannot start, stop or type into anything,
	// and a control-class mapping would leave a read-only paired phone receiving
	// notifications it has no way to silence. ADR-007 B20 records the consequence that the
	// capability check therefore cannot refuse this verb; the SIGNATURE is its gate.
	ActionPushPrefs = "push_prefs"

	// The R1 "refusal-ops" semantic vocabulary (playbook §6.3, ADR-017 T5, ADR-007 B144):
	// six signed actions landing as refusal-only daemon handlers ahead of their real
	// business logic. Each is MAPPED in actionClass (internal/skeleton/deviceauth.go) --
	// a name the daemon KNOWS but has not yet built a handler for -- rather than left
	// unmapped, so it stays distinguishable from a name the daemon has never heard of.
	//
	// terminal_input and terminal_control_keepalive are DELIBERATELY EXCLUDED from this
	// set and from actionClass (ADR-017 T6): they ride only the E2EE frame's
	// authenticated sender/sequence and a confirmed control generation, never a
	// per-frame signature, the same exception the existing lease input frame already
	// takes.
	//
	// push_prefs's "push-pairing shapes" sibling (push_address/submit_capability/
	// machine_revoke_capability/wake_key, ADR-015 P7) is OUT OF SCOPE here: it lives
	// inside the pairing exchange transcript, before any device-signing key exists, not
	// on this signed-command path at all.
	ActionSessionLaunch        = "session_launch"
	ActionComposerSend         = "composer_send"
	ActionOperationStatus      = "operation_status"
	ActionTurnInterrupt        = "turn_interrupt"
	ActionTerminalControlBegin = "terminal_control_begin"
	ActionTerminalControlEnd   = "terminal_control_end"
)

// OperationSessionSentinel is LaunchSessionSentinel's sibling for the wider R1
// semantic-op vocabulary: the canonical Session value signed over an op that names no
// session instance (session_launch, which creates one; operation_status, which names
// none). crypto.Command.Canonical refuses an empty Session, so every signed action needs
// a non-empty value even when it targets nothing yet. Distinct from LaunchSessionSentinel
// so the two wire shapes' signed tuples can never be conflated, and contains no "/" so it
// can never collide with a namespaced session id.
const OperationSessionSentinel = "@op"

// PushPrefs is the machine-authoritative record of which push categories may wake the
// paired device (PB-PUSH-8, PB-PUSH-10). The two toggles are exactly PB-APP-7's coarse
// categories: NeedsInput covers a transition into needs_input, Finished covers one into
// ready_for_review or completed.
//
// Version is a device-supplied monotonic counter, not a timestamp: the relay is the
// declared adversary and may reorder or replay what it retains, so a preference frame
// from before the user turned pushes off must not turn them back on. The machine refuses
// any update whose Version does not strictly exceed the stored one. Version 0 is reserved
// for the never-configured bootstrap record, so the phone's first real update always wins.
type PushPrefs struct {
	Version    uint64 `json:"version"`
	NeedsInput bool   `json:"needs_input"`
	Finished   bool   `json:"finished"`
}

// LaunchSessionSentinel is the canonical Session value signed over a launch command
// (D4/R-POL.9): a launch has no target session yet, but the signed tuple requires a
// non-empty Session, so both the phone-core (signer) and the daemon (verifier) use this
// reserved value. It contains no "/" so it can never collide with a namespaced session
// id (endpoint/local).
const LaunchSessionSentinel = "@launch"

// DeviceCommandAuth is the authenticated context of one remote mutating op, passed
// to the DeviceAuthenticator (R-POL.9). Its fields are exactly the canonical command
// tuple (D4) plus the detached signature: the authenticator reconstructs the signing
// input from them, verifies the signature against the device's pinned command-signing
// key, and checks the device's capability permits Action — returning nil only if both
// hold.
type DeviceCommandAuth struct {
	DeviceID    string    // registry lookup key; never trusted alone (A1)
	Action      string    // canonical action string (also selects the capability class)
	Machine     string    // endpoint id
	Session     string    // namespaced session id ("" for launch, which creates one)
	OperationID string    // idempotency identity; single-use, binds the signature
	ExpiresAt   time.Time // daemon-authoritative expiry; a past value is refused
	ContentHash []byte    // optional 32-byte hash binding op content (e.g. a launch spec)
	Sig         string    // detached Ed25519 signature (device_sig) over the tuple
}

// RemoteCommand is the plaintext a phone seals into a command envelope for the
// untrusted relay: the signed command tuple plus, for a launch, the LaunchReq spec
// it is bound to. DeviceCommandAuth is embedded (its fields inline in the JSON, no
// tags), and Launch is omitempty, so this wrapper is byte-compatible with a bare
// DeviceCommandAuth envelope in BOTH directions -- a bare-auth envelope decodes here
// with Launch nil, and a RemoteCommand decodes as a plain DeviceCommandAuth ignoring
// the extra field. The launch spec is NOT part of the signed tuple; it is bound
// instead by ContentHash = protocol.LaunchContentHash(spec), which the daemon recomputes from
// the forwarded spec, so a gateway that alters the spec breaks the signature.
type RemoteCommand struct {
	DeviceCommandAuth
	// PushPrefs is the push_prefs body (PB-PUSH-8). It is deliberately NOT bound by
	// ContentHash the way a launch spec is, and the difference is load-bearing: a launch
	// spec is forwarded through the gateway IN CLEARTEXT (Control.Launch), so the hash is
	// what stops the gateway altering it, whereas a preference body never leaves the
	// gateway -- it arrives sealed under the epoch content key, which the relay cannot
	// forge, and the gateway is itself the custodian that decides delivery. A hash it
	// recomputed against its own file would protect nothing it could not simply overwrite.
	PushPrefs *PushPrefs `json:"push_prefs,omitempty"`
	// Approve is the approve body (IS-LIFE-4): the ApproveReq the gateway reconstructs
	// Control.Approve from. It is the ONE wire field this spec adds, and it adds no signed
	// action -- ActionApprove already exists.
	//
	// It is bound to the signature the way a launch spec is, and only in part. ContentHash is
	// the digest of the INTERACTION CONTENT the phone echoes verbatim (IS-APR-2, ADR-007 D7),
	// so a gateway that swaps the hash to redirect the approval breaks the signature. The
	// remaining fields are not covered, and do not need to be: agent_instance, interaction_id
	// and expires_at are checked against the daemon's own stored binding tuple, so altering
	// any of them yields CodeStaleApproval rather than a misapplied decision. The DECISION is
	// deliberately unsigned (IS-LIFE-4) -- the signed tuple has one content slot and D7 spends
	// it on the content -- riding instead inside the epoch-sealed frame, unforgeable by the
	// relay and alterable only by the gateway, which is the documented D4/D5 owner-uid
	// residual and not a new one.
	NativeDecision *NativeDecisionReq `json:"native_decision,omitempty"`
	Approve        *ApproveReq        `json:"approve,omitempty"`
	Launch         *LaunchReq         `json:"launch,omitempty"`
	GateToken      string             `json:"gate_token,omitempty"`  // take_control: one-shot gate token; the gateway reconstructs Control.GateToken from it. Bound into the signature via ContentHash=SHA256(GateToken), not carried in the signed tuple.
	TTLSeconds     int                `json:"ttl_seconds,omitempty"` // take_control: caller-requested control-session lifetime (seconds), clamped server-side. Not signed (cosmetic like Cols/Rows).
	// ResyncCursor is journal_resync's from-cursor: the boundary the phone's session cache
	// currently stands at. The gateway's journal_read(from) answers with the complete roster
	// as-of a new boundary plus the events in between, which is exactly JournalReseed's
	// {Roster, Events, Cursor} -- so without it the gateway must read from 0 and re-send
	// every event the machine has ever journalled to repair one hole.
	//
	// Not signed, like TTLSeconds, and it does not need to be: the frame is sealed under the
	// epoch content key, which the relay cannot forge, and the worst a wrong value can do is
	// make the reseed carry more or fewer events than needed -- the roster it replaces the
	// cache with is complete either way.
	ResyncCursor uint64 `json:"resync_cursor,omitempty"`
	// RosterOnly distinguishes an authoritative roster refresh from PB-SYNC-2's full
	// journal repair. The gateway still reads one atomic daemon snapshot, but publishes
	// only its roster at ResyncCursor, leaving every later backlog event admissible on the
	// phone. Additive + omitempty keeps ordinary resync frames byte-compatible.
	RosterOnly bool `json:"roster_only,omitempty"`
	// DiscardedBacklog is the explicit recovery proof attached to a roster-only refresh
	// after the phone has successfully discarded its own stale relay mailbox generation
	// and durably adopted the relay's replacement cursor. It tells the gateway to publish
	// the bounded roster reseed at the daemon snapshot's FINAL cursor, so the next live
	// journal record is contiguous with the phone's new authoritative boundary. A healthy
	// roster refresh omits it and keeps ResyncCursor, preserving unread backlog.
	//
	// The bit is meaningful only with RosterOnly. It is sealed under the epoch content key
	// with the rest of RemoteCommand, so the relay cannot invent destructive recovery.
	DiscardedBacklog bool `json:"discarded_backlog,omitempty"`
	// DiscardRecoveryToken is the opaque durable recovery generation the phone created
	// BEFORE asking the relay to delete anything. A supporting gateway echoes it only on
	// the authoritative fast-forward JournalReseed that answers this command. The phone
	// clears its pending recovery only when that exact echo commits contiguously.
	DiscardRecoveryToken string `json:"discard_recovery_token,omitempty"`
	// SessionLaunch is the session_launch body (Wave R5): the phone's confirmed preset
	// selection. It rides beside the signed tuple under launch's own rule -- the body is
	// bound into the signature via ContentHash = SessionLaunchContentHash(SessionLaunch),
	// which the daemon recomputes from the forwarded body, so a gateway that alters the
	// preset id, revision or prompt breaks the signature.
	SessionLaunch *SessionLaunchReq `json:"session_launch,omitempty"`
	// TerminalControlBegin is the terminal_control_begin body (ADR-017 T6). It rides
	// beside the signed tuple under launch's own rule -- bound into the signature via
	// ContentHash = TerminalControlBeginContentHash(it), recomputed daemon-side, so a
	// gateway that re-points a valid begin at another session, another INCARNATION or
	// another profile breaks the signature.
	TerminalControlBegin *TerminalControlBeginReq `json:"terminal_control_begin,omitempty"`
	// TerminalInput is the terminal_input body (ADR-017 T6): one UNSIGNED raw-input frame.
	// It carries no content hash because the op carries no device signature at all --
	// sealing under the epoch content key is already proof the asker is the paired device,
	// and the authority that matters is the generation, which the daemon re-evaluates per
	// frame alongside the kill switch, the device registration and the capability record.
	TerminalInput *TerminalInputReq `json:"terminal_input,omitempty"`
	// ControlGeneration rides terminal_control_keepalive, which has no body of its own:
	// the generation IS the frame.
	ControlGeneration string `json:"control_generation,omitempty"`
	// SubjectOperationID is operation_status's query subject (the asked-about op), copied
	// by the gateway onto Control.SubjectOperationID. It IS bound into the signature
	// (round-2 fix-pack, MAJOR 2): ContentHash = OperationStatusContentHash(subject),
	// recomputed daemon-side from this forwarded field, so a gateway that re-points a
	// valid signature at another operation id breaks it. The earlier reading ("the worst
	// a swapped subject yields is the honest outcome of a different op this device
	// already owns the ids of") was wrong across devices: operation_status is READ class,
	// so ANY paired tier could read back another operation's namespaced session id.
	SubjectOperationID string `json:"subject_operation_id,omitempty"`
	// ComposerSend is the composer_send body (Wave R6, IS-LIFE-5): the structured message
	// the phone authored, riding beside the signed tuple under launch's own rule -- the
	// body is bound into the signature via ContentHash = ComposerSendContentHash(it),
	// which the daemon recomputes from the forwarded body, so a gateway that alters the
	// text or re-points expected_turn breaks the signature.
	ComposerSend *ComposerSendReq `json:"composer_send,omitempty"`
	// TurnInterrupt is the turn_interrupt body (Wave R6 review fix-pack B7). The op was
	// bodyless until finding B7 proved a Stop with no turn coordinate lands the cancel
	// sequence in whatever turn is current when it ARRIVES. The body is bound into the
	// signature via ContentHash = TurnInterruptContentHash(it), recomputed daemon-side,
	// on composer_send's exact pattern.
	TurnInterrupt *TurnInterruptReq `json:"turn_interrupt,omitempty"`
	// History and Detail are the two UNSIGNED M3 read bodies (ADR-014). They carry no
	// signature binding because the ops carry no device signature at all -- sealing under
	// the epoch content key is already proof the asker is the paired device, and the
	// daemon gates them on the negotiated journal capability and the kill switch
	// (handleInteractionHistory / handleInteractionDetail), exactly as journal_read is.
	History *InteractionHistoryReq `json:"interaction_history,omitempty"`
	Detail  *InteractionDetailReq  `json:"interaction_detail,omitempty"`
	// BodyVersion binds this command to the R1 profile version the phone selected
	// (RemoteProfileV1.AcceptedBodyVersions, ADR-017 T5 / playbook §6.3: "every durable
	// semantic mutation binds the selected profile ... signs a canonical hash of its full
	// body"). It rides UNCHANGED from here through the gateway to Control.BodyVersion --
	// the gateway is a blind conduit and does not alter it. NOT YET content-hash bound (a
	// compromised gateway could alter it in flight); that gap closes as each R1 op's real
	// body lands and folds BodyVersion into ContentHash. There is no body version 0: an
	// absent value is refused identically to a wrong one.
	BodyVersion int `json:"body_version,omitempty"`
}
