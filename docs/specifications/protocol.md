# Client ⇄ Daemon Protocol (Epic 6)

This is the normative, field-level specification of the **client ⇄ daemon control
surface** — the low-reversibility wire contract (ADR-002) that the TUI (Epic 7)
and the attach path (Epic 8) consume. It is versioned; CI diffs this document's
field set against the Go message structs in `internal/protocol/schema` (the GG-7 drift
check), so this file and the code move together.

Implementation: `internal/protocol` (`types.go`, `codec.go`, `client.go`,
`server.go`, `fromdaemon.go`).

## Protocol version

The protocol **version** is `1` (`protocol.Version`). The version is exchanged in
the hello handshake. A client and daemon that disagree on the version are
incompatible: the client's `Dial` fails with `ErrIncompatibleVersion`, whose
message names `swarm daemon restart` and states that the restart is safe and
loses no live sessions (D-8).

## Framing

Every message rides inside the shared G1 frame envelope (`internal/wire`): a
4-byte big-endian length, a 1-byte type tag, then the payload. The same envelope
carries the client socket and the daemon⇄shim socket (G1). Four frame types are
used:

| Frame type    | Direction        | Payload                                             |
| ------------- | ---------------- | --------------------------------------------------- |
| `TControl`    | both             | a JSON-encoded `Control` message (see below)        |
| `TSnapshot`   | daemon → client  | opaque snapshot bytes, one or more per attach (S10) |
| `TDataOut`    | daemon → client  | opaque live terminal-output bytes                   |
| `TDataIn`     | client → daemon  | opaque terminal-input bytes (controller only)       |

Control frames carry JSON; the three data-plane frame types carry opaque binary
and are never JSON-decoded. The planes demux purely by frame type. A control
payload larger than the envelope cap (`wire.MaxFrame`) is rejected before any
allocation. A malformed control payload is answered with an `error` op — the
server never crashes on bad input.

### Snapshot chunking (ADR-002 amendment)

A full grid snapshot can exceed `wire.MaxFrame` (with `maxDim = 1000`, a styled
snapshot is far over 1 MiB). The snapshot is therefore delivered as a **sequence
of one or more `TSnapshot` frames** carrying raw, ordered chunk bytes. The `lease`
control that precedes them carries `snapshot_len`, the snapshot's total byte
length; the client concatenates `TSnapshot` payloads until it has that many bytes,
and only then does it have the whole snapshot (which `Attachment.Snapshot()`
returns). A snapshot that fits in one frame is sent as a single raw `TSnapshot`
frame (the common case), so the ordering guarantee is unchanged: the `lease`, then
the snapshot (as chunks), then the live `TDataOut` stream, with no interleaving.

The opaque VT version-1 JSON may additionally carry `mouse`, a bounded optional
object with `tracking` and `encoding` bit masks and a `known` boolean. It is captured
atomically with the grid. New shims explicitly represent known-off state; an absent
object means unknown, including snapshots from older shims. Unknown fields remain
ignorable by older readers, so this optional projection does not bump the protocol,
shim wire or VT snapshot version. The opt-in attached `[swarm]` control declines
capture without known supported state; see [ADR-035](../adr/ADR-035-mobile-terminal-navigation.md#attached-swarm-button-amendment--2026-10-27).

## The `Control` message

`Control` is the single JSON envelope for every control-plane message. Keys are
`snake_case`. Which fields are meaningful depends on `op`. Every message carries
`endpoint_id`; a session-scoped op additionally carries a namespaced `session_id`.

| JSON key           | Go type         | Meaning                                                                   |
| ------------------ | --------------- | ------------------------------------------------------------------------- |
| `op`               | string          | the operation (see the op vocabulary below); always present              |
| `endpoint_id`      | string          | the connection's endpoint id (F-1); always present after the handshake    |
| `session_id`       | string          | namespaced session id `<endpoint_id>/<local>` for session-scoped ops      |
| `protocol_version` | int             | protocol version, carried on `hello`                                      |
| `build_version`    | string          | build version (`internal/version.Version`), carried on `hello` (E13.2)   |
| `capabilities`     | []string        | offered (client) / negotiated (daemon) capabilities, carried on `hello`   |
| `generation`       | uint64          | controller lease generation, carried on `lease` and `resize`             |
| `snapshot_len`     | int             | total snapshot byte length, carried on `lease` for chunk reassembly       |
| `cols`             | int             | terminal columns, carried on `resize` (and inside `launch`)               |
| `rows`             | int             | terminal rows, carried on `resize` (and inside `launch`)                  |
| `name`             | string          | new session label, carried on `rename`; sanitized + length-capped server-side (P2) |
| `tag`              | string          | manual grouping label, carried on `set_tag`; empty clears it              |
| `launch`           | `*LaunchReq`    | the launch request, carried on `launch`                                   |
| `schedule_workspace` | string | absolute directory in a workspace check request or the conflicting provider directory in its reply |
| `schedule_agent` | string | scheduled agent identifier in a route check request and reply |
| `schedule_unavailable` | string | reason the requested scheduled agent is unavailable on this host |
| `schedule_id`      | string          | local job ID on `schedule_run`. The reply carries the occurrence ID and echoes `operation_id`. |
| `schedule_completion` | object      | local worker receipt on `schedule_complete`; carries run and attempt IDs, credential, summary and artifact links |
| `sessions`         | `[]SessionView` | the session roster, carried on the `list` reply                           |
| `session`          | `*SessionView`  | one session view, carried on the `launch` reply and on `event`            |
| `resume_error`     | string          | persisted reason an exact provider conversation continuation failed; surfaced on the owner roster so the source remains diagnosable |
| `error`            | string          | human-readable error text, carried on `error`                            |
| `operation_id`     | string            | idempotency key of a remote mutating op (`<device_id>:<client-ULID>`, R-IDP) or a capability-gated owner operation |
| `interaction_id`   | string            | the agent interaction being approved, distinct from `operation_id` (A6)      |
| `device_id`        | string            | pairing device id; never trusted alone, always paired with `device_sig` (A1) |
| `device_sig`       | string            | detached Ed25519 signature over the canonical op tuple (D4)                  |
| `cursor`           | uint64            | journal cursor, carried on `journal_read` / `journal_event` (R-PROT.3)       |
| `journal_max_bytes`| int               | opt-in maximum encoded response-page size for `journal_read`; omitted keeps the legacy single reply |
| `journal_more`     | bool              | a bounded journal response has another page in the same atomic result |
| `journal_source_id` | string          | durable journal namespace, a canonical lowercase UUIDv4 carried on source-aware journal replies and events |
| `journal_history_gap` | bool          | a source-aware reply or event contains session notification history without an exact session instance, requiring reconciliation |
| `issued_at`        | time              | daemon-authoritative issue time (pointer; the key is omitted when zero)      |
| `expires_at`       | time              | daemon-authoritative expiry (pointer; the key is omitted when zero)          |
| `approve`          | `*ApproveReq`     | remote approval of an agent interaction (A6)                                 |
| `error_code`       | `ErrorCode`       | machine-readable refusal reason, carried alongside `error` (R-PROT.7)        |
| `journal`          | `[]JournalRecord` | journal records, carried on `journal_read` / `journal_event` (R-PROT.3)      |
| `roster`           | `[]JournalRecord` | live sessions as-of `cursor` on a `journal_read` snapshot (R-JRN.4)          |
| `full_resync`      | bool              | set when the caller's `cursor` fell below the retained journal floor (R-JRN.6) |
| `devices`          | `[]DeviceView`    | paired-device roster, carried on the `device_list` reply (R-DEV.1)           |
| `policy`           | `*PolicyView`     | remote launch policy (allowed cwd roots), carried on the `policy_query` reply (R-POL.3) |
| `target_device_id` | string            | device_revoke: the device to REVOKE, distinct from the caller `device_id` (A3.2) |
| `pairing`          | `*PairingControl` | owner-tier pairing payload, carried on `pair_start`/`pair_pending`/`pair_confirm`/`pair_result` (A3.3-a) |
| `ttl_seconds`      | int               | `take_control`: caller-requested control-session lifetime (seconds), clamped server-side (A5-b) |
| `gate_token`       | string            | `take_control`: one-shot gate token bound into the device signature via `content_hash` and made single-use (A5-c) |
| `remote_control`   | `*bool`           | `remote_set_control`: the DESIRED remote-control master state (true=on, false=manual off), owner-tier only (A4) |
| `context_guard_settings` | `*ContextGuardSettings` | daemon-global context-guard settings reply, carried on `context_guard_get` / `context_guard_set` (ADR-023) |
| `context_guard_set` | `*ContextGuardSettingsSetReq` | owner CAS request body for `context_guard_set`, carrying expected revision and auto-compact policy (ADR-023) |
| `logins_request` | `*LoginsReq` | owner-local native provider-login operation request, carried on `login_manage`; contains no credential input |
| `logins_result` | `*LoginsReply` | saved native-login summaries, provider switch state and live sign-in jobs, carried on the `login_manage` reply |
| `tag`              | string              | `set_tag`: manual grouping label (empty clears it) |
| `delete_worktree`  | string              | `delete` (owner-tier, negotiated `delete-worktree-override` capability): explicit override for a legacy worktree whose ownership could not be verified automatically — `"keep"` deletes the session and leaves the checkout on disk; `"force"` removes the checkout after re-running hard safety guards. Omitted enforces strict verification |
| `terminal`         | `*TerminalSnapshot` | server-rendered terminal snapshot, carried on `terminal_snapshot` (A7 slice B) |
| `send_input`       | `*SendInputReq`     | `send_input`: one owner-tier steering message for `session_id`, owner-tier only (ADR-010 A2) |
| `body_version`     | int                 | R1 refusal-ops (`session_launch`/`composer_send`/`operation_status`/`turn_interrupt`/`terminal_control_begin`/`terminal_control_end`): the profile version the phone bound this op to (`RemoteProfileV1.accepted_body_versions`); there is no version `0` (Wave R1 skeleton, playbook §6.3) |
| `session_launch`   | `*SessionLaunchReq` | Wave R5 `session_launch` body: the phone's confirmed machine-authored preset selection (`preset_id`, `preset_revision`, `initial_prompt`, cosmetic `cols`/`rows`), bound into the device signature via `SessionLaunchContentHash` (ADR-007 B144(b)) |
| `presets`          | `[]LaunchPresetView` | Wave R5 `launch_presets` reply: exactly the machine-authored preset list — empty custody answers empty, never an invented default (ADR-007 B135) |
| `preset_policy_revision` | string        | Wave R5 `launch_presets` reply: the revision of the preset policy that produced `presets`, the staleness coordinate operators correlate `stale_preset` refusals against |
| `subject_operation_id` | string          | Wave R5 `operation_status`: the operation being ASKED ABOUT — distinct from the query's own `operation_id` exactly as `interaction_id` is (ADR-007 D7) |
| `operation_outcome` | `*OperationOutcomeView` | Wave R5 `operation_status` reply: `applied` (authoritative, with the session id), `outcome_unknown` (honest undecidability), or `unknown_operation` (no record; never invented). An applied owner launch can also return `failed_manager_instance` when the supervisor verifies that the exact manager stopped before accepting native input. |
| `device_capability` | string              | Wave R5 `launch_presets` reply (round-2): the SIGNING device's own registry-pinned tier (`full`/`read_only`/`read_approve`) — the phone's only honest wire source for its tier-denied launch state; empty when the backend has no capability seam (absent fact, never invented) |
| `composer_send`    | `*ComposerSendReq`  | Wave R6 `composer_send` body (Mirror M2.4, IS-LIFE-5), amended for ordered sends: the phone's structured message under the wire name `composer_send`, carrying `session` / required `session_instance` / advisory `expected_turn` / `text`, bound into the device signature via `ComposerSendContentHash` so a gateway cannot re-point a valid signature at different text, context, or a replacement session incarnation (ADR-009 (8)) |
| `semantic_receipt` | `*SemanticMessageReceipt` | owner-only `semantic_status` result: operation/session/incarnation, submission state, exact native session/message/generation/creation coordinates and observed agent/model/variant/selection basis where qualified; absent native coordinates are not invented |
| `worker_mail` | `*WorkerMailReq` | Local supervisor request to send a worker note, inspect its receipt or retrieve its answer. Scope the authenticated worker to its exact session and launch attempt. |
| `worker_mail_receipt` | `*WorkerMailReceipt` | Correlated note ID, state and optional answer. Queued confirms durable supervisor acceptance. |
| `semantic_target_instance` | string | Physically verified incarnation returned to an owner resolving a semantic message target. |
| `manager_runtime_request` | `*ManagerRuntimeReq` | Owner-only current native manager proof request, carrying required `session_instance` |
| `manager_runtime` | `*ManagerRuntimeStatus` | Derived exact binding, native turn, explicit readiness and private bridge references |
| `manager_call` | `*ManagerCallReq` | Owner-only exact tool name, canonical argument hash and native host metadata resolution request |
| `manager_call_proof` | `*ManagerCallProof` | Authenticated native input/turn/call join; model-provided identifiers never populate this reply |
| `manager_input_status_request` | `*ManagerAdmission` | Owner-only historical outcome read by exact binding and existing input nonce; performs no admission |
| `manager_interrupt_request` | `*ManagerInterruptReq` | Owner-only interrupt or status read bound to an exact manager runtime, admission nonce and native turn |
| `manager_interrupt` | `*ManagerInterruptReceipt` | Original durable operation ID and exact native turn observation |
| `manager_retire_request` | `*ManagerRetireReq` | Exact manager binding, controller generation, checkpoint digest and last observed native turn |
| `manager_retire` | `*ManagerRetireReceipt` | Retirement operation ID and observed stop state |
| `replacement` | string | Optional reason for replacing an exact manager incarnation. The supervisor verifies custody loss or provider exhaustion before stopping the old writer. |
| `provider_exhausted` | bool | Optional manager runtime observation that the current provider cannot continue because its quota is exhausted. |
| `checkpoint` | string | Lowercase SHA-256 digest of the controller’s durable quiescent checkpoint in `manager_retire_request` |
| `manager_input_status` | `*ManagerNativeTurn` | Retained exact input outcome, independent of whichever native turn is current |
| `native_decision` | `*NativeDecisionReq` | Negotiated `native-requests-v1` decision: exact worker/native request identity, content hash, expiry and permission/question answer; the complete body is signed through `NativeDecisionContentHash`. |
| `native_decision_receipt` | `*NativeDecisionReceipt` | Correlated native decision processing receipt, including admitted/rejected/uncertain state and actual native side-effect scope. |
| `native_requests` | `*NativeRequestsReq` | Owner-only, negotiated native pending-request read; no selectors lists bounded summaries, exact request/native-session selectors return one full authoritative card. |
| `native_requests_result` | `*NativeRequestsReply` | Owner native request summaries or one full bound request card; unknown scope or clipped details never issue write authority. |
| `turn_interrupt`   | `*TurnInterruptReq` | Wave R6 `turn_interrupt` body, added by the review fix-pack (finding B7): the semantic Stop's subject under the wire name `turn_interrupt`, carrying `session` / `expected_turn`, bound into the device signature via `TurnInterruptContentHash` so a gateway cannot re-point a valid Stop at a different turn. `expected_turn` is REQUIRED and non-empty — the op was BODYLESS when it landed, and a Stop with no turn coordinate typed the cancel sequence into whatever turn was current on arrival, including one the owner had just started at the terminal |
| `interaction_history` | `*InteractionHistoryReq` | Unsigned paged read carrying `session` / `before_item` / `limit`; optional `native` / `native_cursor` select imported native history. The ordinary reply uses `journal`; native pages use `native_history`. |
| `native_history` | `*NativeHistoryPage` | Native history reply: version `v:2`, imported replacement `items`, exact opaque `next_cursor`, `floor` and stable native `scope`; separate from journal cursors and live authority. |
| `interaction_detail` | `*InteractionDetailReq` | Wave R6 `interaction_detail` body (Mirror M3.3, IS-CAP-2): the unsigned detail read under the wire name `interaction_detail`, carrying `session` / `item_id`; the reply is exactly one `journal` record whose `item` is the FULL pre-truncation body, or the sealed `unavailable` refusal outside retention (IS-CAP-3) |
| `history_floor`    | bool                | Wave R6 `interaction_history` reply: nothing older than the returned page is retained, so the phone renders a retention floor instead of offering "load earlier" forever (Mirror M3.1) |
| `terminal_control_begin` | `*TerminalControlBeginReq` | Wave R8 `terminal_control_begin` compatibility body (ADR-017 T6; no production Android caller): the SIGNED request that mints one non-transferable control generation over a `terminal_fallback` session, under the wire name `terminal_control_begin`, carrying `session` / `session_instance` / `profile` / `expires_at`, bound into the device signature via `TerminalControlBeginContentHash` so a gateway cannot re-point a valid begin at another session, another incarnation or another profile. The session instance is REQUIRED: a generation that binds no incarnation authorises raw bytes into the PTY that replaced the one the user was reading |
| `terminal_input`   | `*TerminalInputReq` | Wave R8 `terminal_input` body (ADR-017 T6): ONE unsigned raw-input frame under the wire name `terminal_input`, carrying `session` / `session_instance` / `control_generation` / `bytes`. It rides the E2EE frame's authenticated sender and sequence plus the CONFIRMED generation rather than its own signature — the sole exception to full-body signatures, held to exactly two body types with `terminal_control_keepalive`. Every frame re-evaluates the kill switch, device registration, the session capability record and generation liveness (T6-e); a refused frame is DROPPED and never buffered (T6-f) |
| `terminal_view`    | `*TerminalViewV1`   | Wave R8 (ADR-017 T4/T4-a/T8-a): the VERSIONED compatibility snapshot, carried under the wire name `terminal_view` on the SAME `terminal_snapshot` op as the legacy `terminal` body. Both ride one frame: a gateway that predates it ignores the key and reads `terminal` exactly as before, and one that understands it prefers this body. Its incarnation fields prevent a compatibility consumer from reading a replaced session under the same id as a seamless continuation; production Android never subscribes to or renders this body |
| `control_generation` | string            | Wave R8 (ADR-017 T6): the minted control generation. It rides the `terminal_control_begin` REPLY and every `terminal_control_keepalive`. It is NOT a control lease — a generation and a lease have different lifetimes, different ceremonies and different authority, and the input path never reaches the lease plane (OPEN-C4) |

The owner-only `semantic_send` operation reuses `composer_send` and body version 1. It requires the negotiated `semantic-send` capability and the transactional durable owner composer seam; it never uses the legacy terminal `send_input` operation. The remote socket refuses it before custody or provider access, and phone signature/action vocabulary is unchanged. Owner messages retain source `owner` and their operation ID without recording phone presence. A delegated Discord worker follow-up binds the exact native parent manager conversation through `worker_manager_conversation`, independently of the Discord discussion ID. This field is available only on the owner semantic route.

Its operation ID is `semantic:<Unix milliseconds>:<32 lowercase hex nonce>`. Mutation retries are accepted only within one hour, with at most 30 seconds of future clock skew. This horizon is shorter than terminal receipt retention, so an expired receipt cannot make an old mutation fresh. An executing or outcome-unknown semantic operation survives ordinary TTL compaction; capacity refuses new effects rather than evicting that guard. Successful submission is distinct from model completion. A legacy OpenCode HTTP 204 is scheduling acknowledgement only; native admission requires a matching native user message.

The owner-only, negotiated `semantic_target` operation resolves one exact namespaced session against the supervisor’s stored incarnation and live shim identity. The CLI uses the returned `semantic_target_instance` for the subsequent `semantic_send`. Resolution reads no roster hints and performs no input submission. It can briefly wait for a retained native backend to reconnect. The subsequent send checks the incarnation and provider route again. Older supervisors can supply the incarnation through a bounded roster refresh.

The owner-only, negotiated `semantic_status` operation reads an existing operation using `session_id` and `operation_id`, including after its mutation replay horizon. It performs no provider submission. Its `semantic_receipt` distinguishes unknown/prepared/uncertain/rejected/submitted/admitted/running and qualified terminal execution states. Native identifiers, model selection and outcome source are evidence fields; an admitted or completed execution does not certify task correctness. The remote socket refuses this read before accessing private operation custody.

The owner-only `owner_launch` operation requires negotiated `owner-launch` capability and a backend with durable owner reservations. It reuses `launch` and `operation_id`; its success is an ordinary `launch` reply naming the same operation ID and original session. Clients persist the exact request and a `launch:<Unix milliseconds>:<32 lowercase hex nonce>` operation ID before dispatch. Mutations accept one hour of age and at most 30 seconds of future clock skew; a client without the capability refuses and never substitutes legacy `launch`. The remote socket refuses this operation before reservation or launch; remote signatures and policy remain separate.

The owner reservation binds SHA-256 of the complete JSON `LaunchReq`, including owner environment, resume options, dimensions, prompt and lineage. Map keys encode deterministically and array order remains significant. A conflicting payload is refused. Exact replay reconciles before mutable source/runtime validation, returns the original usable session, and never re-drives a missing, lost or uncertain reservation. An existing conversation selected by resume/adoption receives its own durable operation binding. Unresolved owner reservations survive TTL compaction; store capacity refuses new effects rather than evicting them. A reply lost after launch can therefore be recovered without creating a replacement worker.

The additive `owner-bound-resume` capability extends `owner_launch` with the
`resume_source_instance` precondition for a linked worker or parked manager
resume. The requested source must have exited. The assembly checks its incarnation and
the core revalidates its shim identity, provider conversation and exit state
under the launch reservation lock. A changed precondition returns
`stale_instance` without reserving a new effect. Clients must negotiate this
capability before sending the field. The old owner and signed remote launch
routes cannot use it. Reliable launch status remains available by operation ID.

A correlated `manager_launch_prerequisite` refusal means native manager runtime
qualification failed before account preparation and no reservation exists.
The client can retry the same prepared intent after selecting a supported CLI.
An absent response, generic refusal or known reservation grants no permission
to retry an executing intent.

The owner-only `owner_launch_status` read requires the same capability. It accepts `subject_operation_id` without a mutation age limit and echoes that exact subject with `operation_outcome`: `applied` plus original namespaced session ID, `outcome_unknown`, or `unknown_operation`. The read launches nothing. Existing signed remote `operation_status` also excludes owner-launch custody and returns `unknown_operation` for an owner launch ID. An unknown/expired result never proves an earlier effect did not happen and never authorizes a new operation ID. Legacy owner `launch` remains available without a durable operation ID; nonempty owner operation IDs require the new route. No wire fields or protocol-major change are required.

A Discord manager using the native VM CLI negotiates `manager-native-cli` and sets the owner launch manager field `native_cli` to true. Manager runtime status reports the actual launched mode. Omission preserves enrolled manager behavior.

Manager launch is an additive owner-only extension to `owner_launch`, requiring both `owner-launch` and `manager-launch` capabilities. A manager-bearing request on legacy `launch`, an unnegotiated connection, or the signed remote socket is refused before launch; existing remote launch hashes intentionally remain unchanged. The manager object and every exact reference participate in the owner launch hash. An older owner-launch server cannot silently create an ordinary worker because the client refuses without the new capability.

| JSON key | Type | Meaning |
|---|---|---|
| `manager` | `*ManagerLaunchReq` | Optional launch-only request for a native Codex or Claude manager; absent preserves ordinary launch behavior |
| `conversation_id` | string | Stable voice-manager conversation identity, nonempty, at most 128 bytes, without control characters or surrounding whitespace; distinct from the provider-native conversation/thread ID |
| `native_cli` | bool | Optional mode on owner manager launch and manager runtime status. Enables the VM’s ordinary CLI and provider permission settings. |
| `bridge_socket` | string | Canonical absolute path to the existing owner-private service Unix socket, mode 0600 beneath an owner-owned 0700 directory |
| `auth_file` | string | Canonical absolute path to an owner-owned, single-link private regular authentication-reference file, mode 0600, 1–4096 bytes; the credential is never copied into argv or wire fields |
| `role` | string | Roster role stamped from typed launch metadata; `manager` for manager sessions, absent for ordinary workers; names grant no role |
| `manager_conversation_id` | string | The roster's persisted voice-manager conversation identity, independent of the native provider conversation ID |
| `manager_exit_code` | integer | Owner roster only. Recorded exit code of an exited manager, omitted if unavailable. |
| `manager_exit_signal` | integer | Owner roster only. Signal number corroborated by the manager exit record, omitted if unavailable. |
| `failed_manager_instance` | string | Owner `list` reply only. Exact incarnation of a lost Discord dispatcher whose startup ended before it could accept native input, omitted without verified proof. |

The additive `manager-provenance` capability is owner-only and requires a qualified native source. `manager_runtime` derives role, session incarnation, native process and observer generations, selected login identity and bridge references from current server custody. `manager_resolve_call` resolves a native host tool invocation against the same binding with a cancellable wait bounded to one second. `manager_input_status` reads a retained admission by nonce without submitting or replaying input. Remote connections cannot negotiate or use these operations. Unsupported native versions, lost feeds, child/direct-terminal calls, changed accounts/processes and ambiguous or externally steered turns refuse proof.

| JSON key | Type | Meaning |
|---|---|---|
| `binding` | `ManagerRuntimeBinding` | Exact `session`, `session_instance`, `conversation_id`, `provider`, `native_session_id`, `native_generation`, `observation_generation` and `login_epoch`; all coordinates are required and revalidated |
| `provider` | string | Qualified native provider: `claude` or `codex` |
| `native_session_id` | string | Actual native conversation/thread identity |
| `turn` | `ManagerNativeTurn` | Current native turn projection, independent of historical input outcomes |
| `text` | string | Human message text; manager admission identity remains separate |
| `expected_turn` | string | Advisory send or required interrupt subject. The manager retirement request carries the exact last observed native turn in this field. |
| `origin` | `*MessageOrigin` | Optional native routing lineage; never substitutes for manager admission or native proof |
| `native_message_id` | string | Exact native stored user-message identity when observed |
| `native_created_at_ms` | int64 | Qualified native admission creation timestamp, otherwise absent |
| `agent` | string | Observed provider agent selection |
| `model` | string | Observed native model selection |
| `variant` | string | Observed native model variant |
| `selection_basis` | string | Evidence source for observed model selection |
| `selection_message_id` | string | Native message supplying that model selection |
| `outcome_source` | string | Qualified observation source for a semantic receipt's execution outcome |
| `native_generation` | string | Actual owning native process generation; reconnect does not fabricate preserved evidence |
| `observation_generation` | string | Exact authenticated observer epoch: current Codex feed ID or retained Claude broker/guard scope; changed observation requires explicit reconciliation even when the physical process survives |
| `login_epoch` | string | Server-derived managed runtime epoch or selected native account digest; caller text cannot create an identity |
| `worker_mail` | `*WorkerMailReq` | Owner-only request on the bound supervisor. The worker sends its scoped proof, original ID and action (message, reply or receipt). The supervisor verifies the current shim and derives the destination and attempt. File-bearing completion notes also negotiate `dispatcher-worker-mail-files` and carry at most ten local paths inside the worker checkout. The supervisor stages up to 8 MiB total. The receipt returns ordered file IDs, names, types, sizes and digests. |
| `worker_mail_receipt` | `*WorkerMailReceipt` | Exact note ID, state and optional answer. Accepted IDs remain queryable after the native submission window. |
| `dispatcher_proof` | string | Owner launch only. Proof of the live native dispatcher that issued an ordinary spawn, used to bind a child before execution. |
| `worker_discussion` | string | Supervisor-bound logical worker discussion on the owner roster. |
| `worker_attempt` | string | Stable attempt from the launch operation. |
| `worker_instance` | string | Worker incarnation recorded before native execution. |
| `worker_bridge` | string | Requires the negotiated owner capability `teammate-worker-bridge`. Carries the local discussion socket and per-launch bearer secret for messages to the parent manager. Keep this value private. |
| `worker_manager_conversation` | string | Owner-only semantic send to a discussion worker. Binds the durable operation digest to the delegated worker’s native parent manager conversation. The Discord discussion ID is carried separately in origin. |
| `manager_admission` | `*ManagerAdmission` | Optional owner `semantic_send` admission; requires `manager-provenance`, typed manager role and exact binding; participates in the semantic content hash |
| `nonce` | string | One-use 256-bit lowercase hexadecimal input identity, separate from human text and operation ID |
| `expected_external_input` | uint64 | Native external-input counter compared at admission/write boundary; stale baselines cannot submit unsolicited manager input |
| `rejection_code` | string | Optional durable semantic refusal code. An exact `manager_direct_input_unresolved` rejection without a native input or turn proves the unfinished terminal input prevented submission. |
| `native_input_id` | string | Exact admitted nonce, retained in semantic receipt and historical outcome |
| `native_turn_id` | string | Exact native main-turn identifier, retained separately from the input nonce |
| `native_call_id` | string | Exact host-native tool call identifier joined to native observations |
| `state` | string | Historical input state: prepared, admitted, running, completed, rejected or unknown; missing proof remains unknown |
| `reason` | string | Qualified native completion outcome; completion does not certify task correctness or readiness |
| `externally_steered` | bool | Authoritative external activity invalidated that turn's voice authority, including same-turn manual steering |
| `external_input` | uint64 | Current monotonic observed external activity counter for this generation |
| `ready_for_input` | bool | Explicit current native idle/continuation evidence; never inferred from the last completion reason |
| `tool_name` | string | Native Swarm tool name without MCP server prefix |
| `arguments_hash` | string | SHA-256 of semantic canonical JSON object: sorted keys, precise JSON numbers, no duplicate keys or invalid Unicode |
| `host_meta` | raw JSON object | Host-provided MCP metadata, separate from model arguments; Claude joins `claudecode/toolUseId`, Codex joins `callId` plus exact thread/session/turn metadata; Codex `itemId` is not its call ID |
| `main` | bool | True only for an exact active main turn with one admitted voice input and no disqualifying external steering |

Runtime `bridge_socket` and `auth_file` are private server-derived references checked before controller adoption; they are absent from device projections and the public roster. Input admission and call resolution revalidate binding and account/process custody. Historical receipts cannot reconstruct native permissions after a lost feed or restart. Evidence tables are bounded; exhausted or conflicting custody fails closed instead of evicting unresolved authority or permitting replay.

An owner runtime lookup can return `manager_direct_input_unresolved` for the exact Discord manager incarnation. A terminal draft can survive while the board shows idle. Automatic Discord input waits for resolution and preserves the draft.

Any of the three manager proof reads can return `manager_custody_lost` in `error_code`. This reports lost native custody for the selected manager session and requires explicit fresh-session replacement. Clients retain the original operation and admission receipts for reconciliation and preserve the typed error when the daemon closes after sending its reply. An ordinary `unavailable` response reports missing evidence for that read.

The owner-only `manager-interrupt` capability exposes `manager_interrupt` and
its read-only `manager_interrupt_status`. The operation ID derives from the
exact binding, native input ID and native turn ID. The daemon persists the
request before provider I/O and reconciles a dispatched operation without
resending it. `unknown` means the daemon found no record. `prepared` means
the operation has not reached provider I/O. `pending` reports that the exact
turn is still running. `uncertain` reports unavailable evidence. `interrupted` reports a retained
terminal abort for the selected turn. `ended` reports another terminal
disposition. These observations describe what happened to the turn and carry
no attribution for who stopped it. A Claude broker acceptance or a Codex RPC
acknowledgement alone cannot settle the receipt.

The owner-only `manager-retire` capability exposes `manager_retire` and the
read-only `manager_retire_status`. The request binds the manager runtime,
controller `generation`, SHA-256 `checkpoint`, and `expected_turn` to one
operation ID. Retirement takes the session lifecycle and input fences before
rechecking controller leases, native readiness and the exact turn. The daemon
persists the checkpoint with the source incarnation before signalling its
shim. `unknown` means there is no matching claim. `uncertain` means the claim
is durable and the original exit is still unproven. `retired` requires both
the original shim's exit report and confirmation that its physical incarnation
is gone. For a Discord dispatcher, a status read can also return `deleted`
when the supervisor verifies explicit removal of the exact session incarnation.
The supervisor retains this evidence outside the session directory. For sessions
deleted before v0.29.16, `deleted_parked` reports a matching exit and explicit
deletion in the retained journal. Only a connector that had already confirmed
a quiescent retirement can use this older evidence to recover its discussion. Status reads never signal a process. A repeated effect request can
redrive the same unresolved claim after rechecking the durable input embargo,
physical process, account, leases and fresh native readiness. The additional
owner-only `manager-retire-cancel` capability exposes `manager_retire_cancel`
with the same checkpoint and operation ID. A `cancelled` receipt confirms
a durable fence against delayed requests for that exact operation. A claimed
retirement retains its existing receipt and must be reconciled to exact exit.

To resume that history, send an `owner_launch` with the same manager bridge
binding, `resume_from`, `resume_source_instance`, and the manager's
`retire_operation_id`. The daemon checks the matching retired instance,
native history, and account before granting one reliable launch operation
custody of the source. Replaying that launch uses its original operation ID.
A different launch operation cannot reuse the retired source.

Manager MCP configuration uses the trusted Swarm executable selected by the daemon, never a `PATH` lookup. Its argv is `voice mcp --socket <bridge_socket> --auth-file <auth_file> --conversation <conversation_id>`. Claude receives per-invocation JSON through `--mcp-config`, keeps ordinary hooks/settings/native tools and qualified native broker enrollment even when Discord is disabled, and uses provider permissions in VM mode. Enrolled managers request unrestricted native permissions. Codex receives the corresponding stdio MCP config and, only in enrolled mode, full-access policy at the shim-owned app-server that actually owns tools. Its TUI attaches to that same backend and creates/resumes the native thread normally; no second thread is started. An unavailable backend or absent/mismatched attach handshake refuses manager standalone fallback. Native organization/provider policy still applies.

Private session metadata retains the manager role, conversation identity and nonsecret bridge references. An already-running native conversation is selected only when its manager binding matches exactly. Resuming a typed manager requires an explicit current manager configuration for that same conversation; an ordinary resume cannot silently drop its bridge or native enrollment. None of these additions modifies global CLI configuration, provider credential stores or ordinary worker defaults.

Unattended auth recovery and CLI refresh defer typed managers before issuing a stop or restart claim: they cannot renew the voice controller's authority. Managed account changes preflight the affected fleet before stopping any member or preparing credentials, and recheck restored switch journals before further effects. The hold names controller reconciliation as the recovery action; CLI refresh reports a blocked record. A detected native account change also retains an input quarantine in the manager's status. Typed input dispatch requires the current native identity or managed runtime epoch; preserving a process does not renew its old controller grant. Reconcile or end the manager through voice control before a fresh typed manager launch/account change. Explicit human native-terminal turns and unrelated providers/workers keep their existing behavior.

Unmanaged Claude managers use a manager-only account/org digest from the selected native `.claude.json`: `HOME/.claude.json` by default, or `CLAUDE_CONFIG_DIR/.claude.json` for an explicit canonical owner-controlled configuration directory. The nonsecret selector is retained privately as `ManagerClaudeConfigDir` and restored only for that manager's native process. Missing/unknown explicit identity never falls back to HOME. The digest is stamped at launch and revalidated at typed input/native bridge admission; token refresh does not change account identity. This adds no global Claude worker `AuthProbe` and copies no native credential store. Managed managers retain the existing validated runtime identity/epoch gate.

Unsupported manager credential/backend substitutions are refused before environment filtering can erase evidence, including API-key/token overrides and unqualified alternate backend/profile selectors. The native Codex default account and qualified Claude native account paths do not require a new model API key. Only genuinely disabled empty/false flags are accepted; ambiguous selector sets refuse. Safe provider-specific refusal markers survive private request/daemon-environment custody without retaining the unsupported credential values. Ordinary worker environment policy remains unchanged.

The rows below `error` are the **remote-tier additive fields** (R-PROT.2/.3/.7,
amendments D.0-A1/A3/A6/A11): every one is `omitempty`, so a control message that
uses none of them serializes byte-identically to the pre-remote shape. The nested
`ApproveReq` (approval), `DeviceView` (paired device), `PolicyView` (launch
policy), and `PairingControl` (pairing payload) shapes are documented at the field
level in `internal/protocol` and are not repeated as wire tables here.
`JournalRecord` is the exception, below: it is the phone's whole view of the
machine, roster and transcript alike. `send_input`
(`ADR-010-inter-session-orchestration.md` A2 — cited by filename because two ADRs
carry the number 010, see `docs/adr/README.md`) is the one **owner-tier** addition
in that block and follows the same rule: `omitempty`, and its `SendInputReq` payload
is described in its op section below rather than as a second wire table.

## The `JournalRecord` message

`JournalRecord` is one wire-facing journal event, carried in `Control.journal`
(`journal_read` / `journal_event`) and in `Control.roster` (the snapshot half of a
`journal_read`, R-JRN.4). It mirrors the daemon journal's record fields the phone
needs; the daemon-internal payload is not carried wholesale. There are **two explicit payload projections**:
`interaction` / `structured_gap` payload becomes `item`, while a validated
`capability_transition payload` becomes `capabilities`. No other daemon payload crosses this wire type.

| Field        | Go type           | Meaning                                                                 |
| ------------ | ----------------- | ----------------------------------------------------------------------- |
| `cursor`     | uint64            | the record's monotonic journal cursor; ordering is this and nothing else. Deliberately unset (`0`) on a roster record, which is a set member and not a point in the stream (PB-SYNC-8) |
| `session_id` | string            | namespaced session id the record is about; absent on a session-neutral record (`presence`) |
| `session_instance` | string    | exact session incarnation captured for this record or roster snapshot, when available and negotiated through `journal-source-identity` |
| `role`       | string            | persisted session role captured for this record or roster snapshot, when available and negotiated through `journal-source-identity` |
| `type`       | string            | `session_state` \| `group_transition` \| `launched` \| `exited` \| `lost` \| `deleted` \| `presence` \| `roster` \| `interaction` \| `structured_gap` \| `capability_transition` |
| `group`      | `status.Group`    | the server-derived display group; carried on `group_transition` and on a roster record, absent elsewhere |
| `agent`      | string            | the session's agent identity (`claude`, `codex`, …). Its ABSENCE IS MEANINGFUL: a record with no agent carries none, and `""` is never an agent by that name |
| `item`       | `json.RawMessage` | the transcript payload, carried when `type` is `interaction` or `structured_gap`. The latter is the durable visible history-tear marker. Opaque on the wire: the gateway forwards it and parses no item (§10). |
| `capabilities` | `SessionCapabilities` | the full validated record on roster rows and `capability_transition`. A transition is the exact state at its cursor, decoded from that event's payload rather than from the current roster. |
| `ts`         | `time.Time`       | the daemon's own stamp of when the record was appended (`journal.Record.TS`); omitted when zero (`omitzero`). A roster record is never appended and carries none. The phone shows it as a time and never manufactures one from `cursor` (phone-refit-playbook W7.4) |
| `state_since` | `time.Time`      | the machine's stamp of when the session entered its CURRENT state (`persist.Meta.EffectiveGroupEnteredAt()`, never `LastActivity`, which moves only at launch and exit) — carried on roster records and the four journalworthy transitions; omitted when zero. It is the SESSION's stamp, not this record's (W7.1) |

Every field but `cursor`, `session_id` and `type` is `omitempty`, so a record type
that predates one of them serializes byte-identically to what earlier builds wrote.

A client that negotiates `journal-source-identity` uses `journal_subscribe_from`
to bind the initial backlog and roster snapshot to its live notifications.
Every page of the same reply carries the same journal source, cursor and gap
state. A cursor is usable only with its source ID. A new source or a history gap
requires a reconciled snapshot before notification-driven actions can resume.
The source-aware client closes the subscription on an invalid or changed source
or a live identity gap. Historical session identities come from the record
itself or validated event-time capabilities. A current roster entry cannot
supply the incarnation of an older record. Peers without this capability
receive the existing journal wire shape.

`structured_gap` is the durable, transcript-visible history boundary of ADR-017 T2 rule 2
(`internal/journal.TypeStructuredGap`, `internal/daemon.StructuredGapEvent`). Its body crosses
as `item`, so retained and future items can continue behind an explicit missing range.

`capability_transition` is a separate ordinary cursor-ordered event. Its payload is one
complete, validated `SessionCapabilities` record. The machine publishes a false transition
when a live sink/history failure withdraws chat and a true transition only after the exact
current instance's sink is freshly re-proven. Both shapes keep `terminal_fallback` and
`terminal_control` false. The phone consumes but ignores malformed, unknown-instance,
replaced-instance, or launch-fact-changing transitions; a transition never establishes a row
or session-instance authority by itself.

This table's header column reads **`Field`**, not `JSON key`, and that is
deliberate rather than a style slip: GG-7's bidirectional drift check
(`internal/protocol/protocolmd_bidi_test.go`) collects the rows of every table
headed `JSON key` and asserts set equality against the json tags of the four
reflected wire types — `Control`, `SessionView`, `LaunchReq` and
`TerminalSnapshot`. `JournalRecord` is not one of them (`interaction-schema.md` §1
says so and relies on it), so rows like `type` and `item` — real fields of a type
the check does not reflect — would fail its reverse direction. Keeping this table
in step with `internal/protocol/schema.JournalRecord` is therefore a **procedural**
obligation, carried by those fields' Go doc comments; changing the header would not
extend the check to this type, only break it.

## The `SessionView` message

`SessionView` is one general-view row (V-4), stamped for the receiving client. The
status **group** is precomputed daemon-side via `status.Derive` (E6.9); the client
displays it and never re-derives it. The three raw status dimensions travel
alongside the group.

| JSON key        | Go type         | Meaning                                                       |
| --------------- | --------------- | ------------------------------------------------------------- |
| `endpoint_id`   | string          | the receiving connection's endpoint id                        |
| `id`            | string          | namespaced session id `<endpoint_id>/<local>`                 |
| `agent`         | string          | agent type (e.g. `claude`, `codex`)                           |
| `name`          | string          | user-provided session label; empty/absent falls back to `agent` (P2) |
| `scheduled_completed` | bool | the session finalized a scheduled occurrence and retains its automation tag |
| `tag`           | string          | user-assigned grouping label; empty/absent means untagged            |
| `cwd`           | string          | the session's working directory                               |
| `status`        | `status.Status` | the three raw dimensions (process, turn, interaction)         |
| `group`         | `status.Group`  | the daemon-computed display group (E6.9)                      |
| `group_entered_at` | time          | when the session entered `group`; used for newest-first ordering within that group |
| `last_activity` | time            | timestamp of the session's last activity                      |
| `created_at`    | time            | session creation timestamp                                    |
| `summary`       | string          | V-4 one-line last-output summary                              |
| `roster_hidden` | bool | ended attempt archived from the visible roster; raw metadata and files remain available by ID |
| `supersedes` | array of strings | namespaced historical resume attempt IDs to remove from the visible roster; persisted history remains available by ID |
| `superseded_by` | string | namespaced visible successor for a historical attempt event; roster clients remove/ignore this event row, while session-scoped consumers retain its original ID and status |
| `spawned_from`  | string          | local id of the session that spawned this one; absent when none (ADR-010 D4) |
| `worker_discussion` | string | Logical discussion recorded at an authenticated ordinary worker launch. |
| `worker_attempt` | string | Stable launch operation associated with that worker. |
| `worker_instance` | string | Physical worker incarnation recorded before native execution. |
| `worker_parent_input_hash` | string | SHA-256 of the running native dispatcher input observed by the supervisor when the worker launch began. Absent when the parent turn cannot be attributed, including for older launches. |
| `spawn_intent`  | string          | how the spawn was meant: `handoff` or `delegate`; absent when none |
| `backend_plan_error` | string     | the persisted reason this session launched with no backend although its adapter declared one (the agent's PTY runs; nothing serves the attach channel); absent on a healthy session and on rows from an older daemon (lifecycle R1) |
| `remote_controlled` | bool        | a paired device currently holds this session's controller lease (R1.3.7); absent when false |
| `remote_activity_at` | `*time.Time` | when a paired device last delivered a message to this session, carried only while that instant is inside the daemon's activity horizon; absent when no message is in the window. The board row's words -- `phone sent 09:41` -- are drawn from this instant, so the row states an event and never a presence claim (conversation surface, Wave G item G.2) |
| `supervision`   | string          | the persisted supervision mode of a handoff child: `passive`, `manual` or `none` (ADR-010 Amendment 3 C1); absent when none |
| `supervision_pending` | bool      | an attention event of this handoff child awaits its source; live supervisor state, sampled like `remote_controlled` (ADR-010 Amendment 3 C5); absent when false |
| `capabilities`  | `*SessionCapabilities` | daemon-authored per-session capability record (ADR-017 T2), absent on an older daemon or a session not yet stamped -- see "The `SessionCapabilities` record" below. Shares its wire name with `Control.capabilities` (the hello negotiated-capability list); the two are unrelated fields of unrelated messages that happen to share a name, and the GG-7 drift check treats the key as documented once it has one row |
| `opencode` | `*OpenCodeObservationView` | bounded native root, current descendants, pending request summaries, input outcomes and provenance; owner tier only with negotiated `opencode-observation`; absent on legacy and remote connections |
| `context_guard` | `*ContextGuardView` | optional owner-tier-only live guard projection for exactly supported sessions: integer `usage_percent`, `support`, `phase`, optional stable `last_result`, and optional stable `error_code`; absent for remote-tier rosters and never carries raw provider data (ADR-023) |

The optional `opencode` observation has version `v:1` and a maximum encoded size of
16 KiB. Counts describe the retained native projection; `truncated` marks clipped
text or omitted rows. Descendants describe verified **current activity and
requests**, not the complete historical child tree. `busy_known`,
`root_busy_known`, and `current_scope_known` distinguish authority from an unknown
connection. Input `outcome_source` distinguishes live, imported, and reconciled
facts; an imported completion is not a newly completed turn. Text summaries remove
terminal controls. Raw native request authorization objects, provider errors, and
credentials are not included. This read capability grants no mutation authority
and does not advertise structured chat.

## The `LaunchReq` message

`LaunchReq` is a client's request to launch a session, carried in `Control.launch`.
Every field is **re-validated server-side** (E6.6) before it reaches the daemon:
the agent name must be non-empty and bounded; `cwd` must be an existing directory
(L-3); each option value is length-capped; `cols`/`rows` must be in range; and the
`env` is passed through the launch-environment allowlist (S-6) so injection vectors
and unrelated secrets are dropped.

| JSON key         | Go type             | Meaning                                                    |
| ---------------- | ------------------- | ---------------------------------------------------------- |
| `resume_source_instance` | string | Exact source incarnation for `owner-bound-resume`, with `options.resume_from`. Requires an exited worker or corroborated parked manager and forbids worktree creation, relocation and an initial prompt. |
| `retire_operation_id` | string | Original `manager-retire` operation ID in the nested `manager` launch body, required when resuming a parked manager. |
| `agent`          | string              | agent type to launch                                       |
| `name`           | string              | optional session label; sanitized + length-capped server-side (P2) |
| `tag`            | string              | optional manual grouping label given at creation, sanitized exactly as `set_tag`'s (blank is untagged) and stamped into the reservation meta |
| `cwd`            | string              | working directory (must exist and be a directory)          |
| `options`        | map[string]string   | declarative adapter options (each value length-capped)     |
| `env`            | []string            | `KEY=VALUE` launch env (allowlist-filtered server-side)    |
| `cols`           | int                 | initial terminal columns                                   |
| `rows`           | int                 | initial terminal rows                                      |
| `initial_prompt` | string              | optional initial prompt text                               |
| `worktree`       | bool                | opt into launch-time git-worktree isolation (Epic 12)      |
| `spawned_from`   | string              | optional local id of the spawning session, carried verbatim into meta (ADR-010 D4) |
| `dispatcher_proof` | string | Local dispatcher credential used by the owner supervisor to authenticate the parent when binding a delegated worker. |
| `spawn_intent`   | string              | optional spawn intent, one of `handoff` or `delegate`; refused without a `spawned_from` |
| `supervision`    | string              | optional supervision mode, one of `passive`, `manual` or `none` (ADR-010 Amendment 3 C1); refused unless `spawn_intent` is `handoff` |

Two option keys are reserved for resume orchestration. `resume_from` names an
ended/lost swarm source session and creates a new row linked through
`Meta.ResumedFrom`. `resume_conversation_id` adopts a provider-native conversation
that is not yet represented in swarm. The latter is accepted only on the owner
tier when `external-resume` was negotiated during `hello`; it is refused with
`capability_refused` otherwise and with `policy` on the remote tier. The assembly
validates the canonical identity, composes the adapter's resume argv, persists the
identity with the launch, and reuses an existing row with the same provider and
identity. The two resume keys are mutually exclusive.

A `resume_from` launch inherits the SOURCE's persisted launch options beneath the
request's own (request keys win), so a resumed session keeps its `model` and
`sandbox` without the client restating them (ADR-024 side-fix). The reserved
orchestration keys — `resume_from`, `handoff_from`, `resume_conversation_id`,
`worktree` and the dev-only `script` — never chain: in particular a resumed
session is NEVER re-isolated into a fresh worktree, whatever the source opted
into. The new session is seeded with the source's conversation identity before
launch, and a source that already has a RUNNING resumed child yields that child
instead of a duplicate (one live resume per source; the same launch replayed
returns the same session). A remote preset therefore observes options on the
resumed session beyond those the preset itself named — they are the source's own
persisted options, same trust domain, never client-supplied at resume time.

A third option key is reserved for the hands-off handoff (ADR-010 Amendment 4).
`handoff_from` carries the NAMESPACED id of the SOURCE session whose conversation
the new session is told to go and read; the source is never signalled, stopped or
asked to cooperate. It is accepted only on the owner tier when `hands-off-handoff`
was negotiated during `hello`; it is refused with `capability_refused` otherwise
and with `policy` on the remote tier, in both cases with no daemon side effect.
`handoff_from`, `resume_from` and `resume_conversation_id` are three different
answers to where a session comes from, so all three are mutually exclusive;
pairing `handoff_from` with either resume key is refused `invalid_field` naming
both keys, and the resume pair's own exclusion is the one stated above. Unlike
the two resume keys, `handoff_from` distinguishes PRESENT-BUT-EMPTY from ABSENT
and fails closed on the former: an empty value is refused `invalid_field`, while
a key that was never set is an ordinary launch requiring no capability. ADR-010
Amendment 4 E7 is the reason -- no refusal in this flow may degrade to a bare,
context-free launch, and reading an empty source id as "absent" would reach one
past the capability gate. The assembly
resolves the source, its conversation identity and its transcript path, and
composes the successor's prompt daemon-side; nothing about the handoff reaches
`SessionView` or any other roster, list or event message.

> AMENDED BY ADR-007 B144 (2026-08-15): `LaunchReq` above is the owner-tier form's request — free
> `cwd`, `options`, `env`. B144's preset model arrives with the R1/R5 skeleton as a **separate**
> remote-tier op, `session_launch(machine, operation_id, profile, preset_id, preset_revision,
> initial_prompt?, expires_at)`: on the remote tier a preset id, resolved daemon-side against a
> signed preset revision, replaces free `cwd`/`options`/`env` — never argv or environment supplied
> by the phone. This paragraph is a pointer, not a field addition; `session_launch`'s
> refusal-only skeleton (its op name, the shared mutating-op device-auth fields, and
> `body_version`) is documented below under "Control-op vocabulary"; the preset-body table
> (`profile`, `preset_id`, `preset_revision`, `initial_prompt`, `expires_at`) lands with the
> commit that implements the real handler (GG-7).

## The `TerminalSnapshot` message

`TerminalSnapshot` is one **server-rendered, sanitized terminal snapshot** (A7
renderer slice B), carried in `Control.terminal` on a `terminal_snapshot` op. The
daemon renders the session's VT grid to plain text — every control byte already
stripped — so only sanitized text crosses the daemon → gateway socket and the raw
hostile PTY bytes never reach the network-facing sidecar. The phone displays
`lines` as-is.

| JSON key    | Go type    | Meaning                                            |
| ----------- | ---------- | -------------------------------------------------- |
| `session`   | string     | namespaced session id the snapshot is for          |
| `lines`     | []string   | sanitized plain-text grid rows, top to bottom      |
| `cols`      | int        | grid width the snapshot was rendered at            |
| `rows`      | int        | grid height the snapshot was rendered at           |

## The `TerminalViewV1` message

`TerminalViewV1` is ADR-017 T4's read path: one **full coalesced snapshot** of a
`terminal_fallback` session's sanitized screen, carried in `Control.terminal_view` on a
`terminal_snapshot` op beside the legacy `TerminalSnapshot` body. There is no patch
language and no delta — a slow observer drops superseded snapshots and receives the newest
COMPLETE revision, which is what the gateway's coalescer already does and what T4 makes a
wire contract. A watch grants NO INPUT AUTHORITY; nothing in this body carries or implies
one.

> ANDROID SURFACE AMENDMENT (ADR-017, 2026-08-30): this remains a supported machine/wire
> compatibility body, but no production Android route subscribes to it or renders it. Android opens
> every session in the normal transcript and pinned composer shell; unavailable states are expressed
> inline there.

**Why both `view_epoch` and `revision` (amendment T4-a).** The daemon's render loop is PER
INVOCATION and the gateway's watcher re-runs it after every transport hiccup with a fresh
emulator. A bare revision restarted at 1 while the phone holds revision N makes the phone's
only sane rule — "drop anything not strictly greater" — discard every snapshot of the second
run, with no error on either side: the user reads a plausible, frozen screen. So the epoch is
minted per render-loop start and the revision is monotonic WITHIN it, and the phone's rule is:
differing epoch = hard reset that discards prior state; same epoch = strictly greater revision
only.

**On the sealed mailbox these fields are additive.** The phone's `terminal_snapshot` plaintext
carries `session` / `lines` / `cols` / `rows` unchanged and the five below as `omitempty`
siblings (`rendered_at` as a pointer, because a zero time is not omitted), so a frame carrying
none of them serializes byte-identically to the shape that wire has always had. A machine that
predates the closing round sends none, and the phone reads zero — which means "this machine
does not version its views", never a fabricated epoch.

| JSON key           | Go type   | Meaning                                                                 |
| ------------------ | --------- | ----------------------------------------------------------------------- |
| `session`          | string    | namespaced session id the view is for                                    |
| `session_instance` | string    | which INCARNATION this screen belongs to (T8-a); how a phone tells a replacement from a continuation |
| `view_epoch`       | uint64    | minted per render-loop START, process-globally increasing (T4-a)         |
| `revision`         | uint64    | strictly increasing WITHIN one epoch                                     |
| `reset`            | bool      | true on the FIRST snapshot of every epoch, on every path; the phone adopts a marked frame UNCONDITIONALLY, because the epoch counter is per daemon PROCESS and a restarted daemon re-mints epoch 1 under a phone holding a higher revision (ADR-017 D0) |
| `cols`             | int       | grid width the view was rendered at                                      |
| `rows`             | int       | grid height the view was rendered at                                     |
| `lines`            | []string  | machine-sanitized rows, one string per grid row (`vt.SnapText`)          |
| `rendered_at`      | time.Time | the MACHINE's clock: T4-b's staleness is derived from the snapshot's own age, never from arrival time — a replayed backlog arrives all at once and a held relay delivers old content at a new instant |

## The `SessionCapabilities` record

`SessionCapabilities` is the daemon-authored, per-session-instance capability record of
ADR-017 T2 / playbook §6.2, carried on roster rows and on the ordered
`capability_transition` event. Provider/adapter facts and terminal authority are immutable
for the life of the instance. `structured_chat` may move true→false on an explicit gap/sink
failure and false→true only after the exact current message sink is freshly re-proven; both
changes are observable without reconnecting.

This table's header reads **`Field`**, not `JSON key`, for the reason `JournalRecord`'s
does (see that section): `SessionCapabilities` is not one of the four types GG-7's
bidirectional check reflects, so a `JSON key`-headed table here would fail the check's
reverse direction. Keeping it in step with `internal/protocol/schema.SessionCapabilities`
is a procedural obligation carried by that type's Go doc comments.

| Field               | Go type | Meaning                                                              |
| -------------------- | ------- | --------------------------------------------------------------------- |
| `provider`           | string  | adapter identity: `claude`, `codex`, `opencode`, `agy`, ...            |
| `native_owner_input` | bool | Optional retained native owner `semantic_send` sink hint on owner roster rows: current Codex backend/thread, qualified enrolled Claude, or existing OpenCode native composer. A bounded daemon worker refreshes snapshots; roster/event fanout reads memory only. Cold/expired/false means temporarily unavailable. Snapshots expire within one second and match the exact session/physical incarnation. This never grants phone composer or raw fallback; the send revalidates the native sink. |
| `provider_version`    | string  | the DETECTED version of the installed CLI, never a configured/assumed one |
| `adapter_revision`    | string  | the revision of the Swarm adapter that produced the record            |
| `structured_chat`     | bool    | true only when every T3 complete-chat row passes against `provider_version` |
| `terminal_fallback`   | bool    | whether the machine/wire terminal view is supported for compatibility consumers; it never selects an Android surface |
| `interrupt`           | bool    | whether a semantic interrupt reaches the session's current turn       |

## The `ReconcileRecord` message

`ReconcileRecord` is the machine → phone reconcile record (PB-SYNC-7): the wire carrier of
the three rollback authorities PB-STATE-4 names, plus the sealed `RemoteProfileV1`
(ADR-017 T5, below). It rides the existing machine → phone sealed mailbox stream as an
ordinary plaintext with a `"kind":"reconcile"` discriminator (`internal/remotegw` seals
it, `internal/phonecore` demuxes it) -- no new mailbox frame kind, `internal/remote/crypto`
untouched. No field carries `omitempty`: a legitimately-zero or -empty authority must stay
distinguishable on the wire from a producer that never published the field.

This table's header reads **`Field`**, not `JSON key`, for `JournalRecord`'s reason:
`ReconcileRecord` is not one of the four GG-7-reflected types.

| Field                 | Go type            | Meaning                                                              |
| ---------------------- | ------------------- | ----------------------------------------------------------------------- |
| `machine`              | string              | endpoint id the authorities belong to                                 |
| `epoch_id`              | uint32              | epoch the content key (and both seq buckets) belong to                |
| `inbound_high_water`    | uint64              | the gateway's durable inbound accepted high-water (PB-GW-1)           |
| `journal_ceiling`       | uint64              | highest seq issued on the shared journal/terminal bucket               |
| `reply_ceiling`         | uint64              | highest seq issued on the command-reply bucket                        |
| `grant_epoch`           | uint32              | the daemon's grant-issuance epoch                                     |
| `grant_seq`             | uint64              | the daemon's grant-issuance seq                                       |
| `issued_at`             | int64               | unix millis, the same value the envelope header carries               |
| `profile`               | `RemoteProfileV1`   | the machine's sealed remote semantic profile (ADR-017 T5), below      |

## The `RemoteProfileV1` record

The asynchronous E2EE mailbox has no local `hello`, so `RemoteProfileV1` is the sealed,
machine-authored substitute: it names the accepted action/body versions, the
interaction-schema version, the `TerminalView` version and the session-capability record
version the machine currently accepts. It is nested, verbatim, under `ReconcileRecord.profile`
above -- one shared struct further R1 (and later) decision records may also add fields to,
with the profile *version* as the compatibility unit (ADR-017 T5). No field carries
`omitempty`, for the same reason as `ReconcileRecord`'s own fields.

This table's header reads **`Field`**, not `JSON key`, for `JournalRecord`'s reason:
`RemoteProfileV1` is not one of the four GG-7-reflected types.

| Field                        | Go type          | Meaning                                                        |
| ----------------------------- | ----------------- | ------------------------------------------------------------------ |
| `version`                     | int               | the profile version -- the compatibility unit companion ADRs add fields under |
| `accepted_actions`            | []string          | semantic op names the machine currently accepts                |
| `accepted_body_versions`      | map[string]int    | per-action accepted body version                                |
| `interaction_schema_version`  | int               | the `interaction-schema.md` version the machine speaks          |
| `terminal_view_version`       | int               | the `TerminalViewV1` version (ADR-017 T4) the machine speaks     |
| `capability_record_version`   | int               | the `SessionCapabilities` record version (ADR-017 T2) the machine speaks |
| `relay_tls_policy`            | string            | ADR-016 W1: `webpki` or `pinned_spki`, the machine's authoritative relay TLS policy; independent of the pin field below, never derived from it |
| `relay_host`                  | string            | ADR-016 W1/W4: the hostname the machine itself dials, checked by the phone's migration probe against the relay URL it already holds |
| `relay_spki_pin`              | []byte            | ADR-016 W1/W9: the SHA-256 SPKI pin, retained and republished across policy changes; consulted only when the effective policy is `pinned_spki` (ADR-016 W3) |

## Control-op vocabulary

All op values are lowercase snake_case strings.

### `hello`

Handshake. The client sends `hello` with `protocol_version`, its own
`build_version`, and its offered `capabilities`. The daemon replies with `hello`
carrying the assigned unique `endpoint_id`, its `protocol_version`, its own
`build_version`, and the negotiated `capabilities` (the intersection of the
client's offer and the daemon's support). The owner-local `logins.manage.v1`
capability is offered only when the daemon has a provider-login backend and is
never negotiated for the remote tier. On a `protocol_version` mismatch the
daemon replies with `error` naming `swarm daemon restart` (D-8). `build_version`
is ADDITIVE and never fatal to the handshake: a client whose `build_version`
differs from the daemon's (e.g. the daemon is still running an older build
after an upgrade) can surface that and suggest `swarm daemon restart` even when
`protocol_version` still matches (E13.2).

The owner CLI offers `external-resume` only for provider-session adoption. Its
absence is a compatibility boundary, not a best-effort downgrade: a reattach
client must refuse before discovery or launch rather than let an older daemon
interpret the reserved option as a fresh session.

The owner CLI offers `hands-off-handoff` only when it is about to send a
`handoff_from` launch, and its absence is the same kind of compatibility boundary
for the same reason, stated more sharply: an older daemon does not know the option
key and would silently ignore it, launching a context-free agent into the user's
checkout. The client must refuse rather than launch. The capability is advertised
on both tiers because `serverCaps` is tier-independent, but the option itself is
refused `policy` on the remote tier, so negotiating it there grants nothing.

### `list`

The client sends `list`. The daemon replies with `list` carrying `sessions`, one
stamped `SessionView` per session, each with its precomputed `group`.

### `device_list`

Remote-tier control-plane read (slice A3.1, R-DEV.1). The client sends
`device_list`; the daemon replies with `device_list` carrying `devices`, the
paired-device roster. Non-mutating: gated purely by the negotiated `pairing`
capability and a `DeviceLister` backend (no `requireRemoteAuthz` choke point). An
unnegotiated capability or an unsupporting backend replies `error`.

### `policy_query`

Remote-tier control-plane read (slice A3.1, R-POL.3). The client sends
`policy_query`; the daemon replies with `policy_query` carrying `policy`, the
machine's configured remote launch policy (allowed cwd roots). Non-mutating:
gated purely by the negotiated `policy` capability and a `PolicyDescriber`
backend (no `requireRemoteAuthz` choke point). An unnegotiated capability or an
unsupporting backend replies `error`.

> AMENDED BY ADR-007 B144 (2026-08-15): the allowed-cwd-root policy above stands today; B144's
> preset model — `swarm remote init`-published presets carrying provider, allowed
> workspace/worktree root and a fixed environment policy — arrives with the R1/R5 skeleton and is
> what `launch_presets` will expose. `policy_query` is not superseded by it, since a preset is
> resolved and authorized daemon-side, not chosen freely against this policy read.

### `device_revoke`

Remote-tier control-plane MUTATING op (slice A3.2): removes a paired device from
the daemon's device registry. The client sends `device_revoke` with
`target_device_id` (the device to remove), plus the usual mutating-op device-auth
fields (`operation_id`, `device_id`, `device_sig`, `expires_at`) — `device_id` here
is the CALLER (the signer), and `target_device_id` is the resource: it is what
`requireRemoteAuthz` binds the caller's signature to, so a device can revoke a
*different* device, not only itself. Goes through the same `requireRemoteAuthz`
choke point as `kill`/`delete` (kill switch, `operation_id`, device signature,
capability — `device_revoke` maps to the `ActionControl` capability class, so it
requires a CapFull device). The daemon replies `ok` (or `error`). Revoking the
last paired device is not a distinct code path: `RemoteControlEnabled` already
derives from the registry's device count, so it flips remote control off as a side
effect. Known gaps (future slices): this only removes the daemon-side registry
entry, not any relay-side registration/mailbox; and there is no separate admin
capability tier yet — any CapFull device can revoke any other.

### `remote_set_control`

Owner-tier MUTATING op (A4) — the durable manual kill switch behind `swarm remote
off`/`on`. The client sends `remote_set_control` with `remote_control` (the desired
master state: `false` = manual off, `true` = on). It is **owner-tier only**: a
remote-tier connection is refused `not_authorized` BEFORE the backend is consulted
(mirroring `pair_start`), so a remote device can never re-enable a switch its owner
turned off. On the owner tier it requires the negotiated `pairing` capability, then
durably flips the override via `RemoteControlSetter.SetRemoteControl` (persisted to
`remote-state.json`), and replies `ok` (or `error`). Manual off **wins over device
presence**: with the override set, `RemoteControlEnabled` reports false even while a
device is paired, so `off` severs remote control at the daemon choke point —
`requireRemoteAuthz` refuses every remote mutating op, `controlGateOpen` drops live
input, and an established terminal peek is blanked. `on` clears the override,
returning to the device-derived value.

### `pair_start` / `pair_pending` / `pair_confirm` / `pair_result`

Owner-tier pairing ops (slice A3.3-a, ADR-007 amendment "Pairing host: Option A").
This slice freezes the wire shape only — the four op names and the `pairing`
field's `PairingControl` payload — with no handlers and no pairing logic wired up
yet; a later slice adds the handlers and the `PairingHost` bridge against this
frozen contract.

### `launch`

The client sends `launch` with a `launch` request. After server-side revalidation
the daemon launches the session and replies with `launch` carrying the new
`session` view (whose `id` is the namespaced session id). On a rejected field the
daemon replies with `error` and forwards nothing. A `supervision` outside the closed
vocabulary, or a non-empty one without `spawn_intent` `handoff`, is refused
`invalid_field` before any daemon side effect (ADR-010 Amendment 3 C1); on the remote
tier any non-empty `supervision` is refused `policy`, since a mode makes `spawned_from`
actionable and the launch content hash does not bind lineage.

> AMENDED BY ADR-007 B144 (2026-08-15): `launch` above is owner-tier only. Phone launch is a
> supported RCE-class action in the first complete product (B144, RC-D9): the remote-tier
> counterpart is `session_launch`, a preset-based op arriving with the R1/R5 skeleton, sharing
> ADR-017 T9's six-state delivery vocabulary (`draft`/`pending`/`sent`/`refused`/`uncertain`/
> `outcome_unknown`) with `composer_send` rather than this op's plain `ok`/`error` reply. The
> Wave R1 refusal-only skeleton of both ops (this commit) answers plain `error`/
> `op_not_implemented` in the meantime — see the `session_launch` / `composer_send` / ...
> section below; T9's six-state vocabulary lands with the real handler.

### Schedule editor preflight

The owner socket negotiates `schedule-workspace-check` for `schedule_workspace_check`. The request supplies an absolute path in `schedule_workspace`. The response returns the conflicting live provider workspace or an empty value. The `schedule-route-check` capability enables `schedule_route_check` with `schedule_agent`; its reply echoes the agent and includes `schedule_unavailable` when local discovery detects a problem. Both operations leave sessions and the job catalog unchanged. The remote and worker completion sockets cannot call them. The `schedule-host-time` capability signals support for host-following calendar jobs.

### `schedule_run`

Run Now requires the owner socket and the negotiated `schedule` and
`schedule-run-id` capabilities. The caller supplies a job `schedule_id` and an
`operation_id` (a ULID) before submission. The daemon binds that operation ID
to one job and persists the occurrence before starting a worker. A successful
reply echoes the operation ID and carries the occurrence ID in `schedule_id`.
If the reply is lost, resubmit the same job and operation ID to recover the
original occurrence, including after completion or archive. Use a fresh
operation ID for each deliberate new run. Reusing an ID for a different job is
refused.

### `kill`

The client sends `kill` with a `session_id`. The daemon terminates the session's
process group and replies with `ok` (or `error`).

### `delete`

The client sends `delete` with a `session_id`. The daemon removes the session
(killing it first if running) and replies with `ok` (or `error`).

When a session owns a legacy worktree checkout whose ownership cannot be proved
automatically from a `swarm-session` marker, current branch, or intact worktree
`HEAD` reflog, owner-tier `delete` replies `error` with `error_code`
`worktree_ownership_unverified` and retains both the session and checkout. An
owner-tier client that negotiated the `delete-worktree-override` capability may
retry `delete` with `delete_worktree` set to `"keep"` (remove the session from
Swarm while leaving the checkout untouched on disk) or `"force"` (remove the
session and force-remove the checkout after re-checking all hard safety guards:
path boundaries, shared-session use, another session's ownership, and nested
worktrees or repositories). Remote-tier `delete` never negotiates
`delete-worktree-override` and refuses any non-empty `delete_worktree` with
`not_authorized`.

### `rename`

The client sends `rename` with a `session_id` and the new `name`. The daemon
**re-validates** the label server-side (the same sanitizer `launch` uses — control
characters stripped, capped to the label rune limit), updates the session meta,
persists it, and broadcasts a roster `event` so every client converges; it replies
with `ok` (or `error`). A label is cosmetic, so a hostile or over-long value is
sanitized rather than rejected. An **older daemon** that predates this op replies
with `error` ("unknown op"), which the client surfaces (skew-safe) rather than
crashing.

### `set_tag`

The client sends `set_tag` with a `session_id` and the new `tag`. The daemon
sanitizes the tag as a single-line cosmetic label, persists it in session meta,
and broadcasts a roster `event` so every client converges. An empty (or
whitespace-only) tag clears the assignment. Older daemons reply with `error`, which the client surfaces.

`set_tag` retags a session that already exists. A tag known at creation time
travels instead on `LaunchReq.tag`, under the same sanitization, so the session
is tagged from its first persisted record rather than after a second round trip.

### `attach`

The client sends `attach` with a `session_id`. The daemon grants the exclusive
controller lease, replying with `lease` (carrying the new `generation` and
`snapshot_len`), then the snapshot as one or more `TSnapshot` chunk frames, then
the live `TDataOut` stream (S10). A second concurrent attach **supersedes** the
first: it wins a strictly higher `generation` and **re-attaches** — it releases
the prior controller and its upstream connection and opens a **fresh** connection
to the session's shim, whose atomic snapshot-then-stream gives the new controller
the shim's CURRENT grid (no daemon-side re-snapshot of a live stream). The prior
controller's live stream ends (its frames channel closes) — see `detach`. A slow
or wedged controller is evicted within a bound so a supersede/detach never blocks
on it (S9); a supersede whose fresh attach fails is a clean error, never a stale
screen.

A second `attach` on the **same connection** auto-detaches the first (its lease is
released) before the new lease is granted, so one connection never holds two
leases.

### `take_control` / `take_control_end`

Remote-tier interactive control (slice A5). The owner tier uses `attach`; the remote
tier has no unsigned `attach` and instead requires a signed `take_control`.

- **`take_control`** is a signed, MUTATING op that runs through the same
  `requireRemoteAuthz` choke point as `kill`/`delete` (kill switch first, then
  `operation_id`, then the `device_id`/`device_sig`/`expires_at` signature over the
  canonical tuple) and, only once authorized, establishes a controller lease through
  the same `attach` path (replying with `lease`). The control-session lifetime binds to
  the EARLIEST of the device-signed `expires_at`, `now + server-max` (30 min), and — when
  the caller sets the optional `ttl_seconds` hint — `now + ttl_seconds`. Because
  `expires_at` is covered by the device signature, the session can never outlive what the
  device signed; `ttl_seconds` (unsigned) can only shorten it further (R7). While that
  control session is live, remote `TDataIn` input frames and
  `resize` reach the session's shim; they are gated on every keystroke by four
  conditions — the kill switch is still on, the control session exists, it has not
  expired (lazy, on the server clock), and it still targets the connection's current
  lease generation — and dropped otherwise.

  **Input routing + best-effort delivery (A7).** Each sealed input frame carries its
  target namespaced `session` INSIDE the AEAD-encrypted body, and the gateway routes it
  by that sealed id — never by mutable focus state — so the untrusted relay cannot drop a
  `take_control` and steer the following keystrokes onto another session's live lease.
  The phone stamps commands AND input frames from ONE monotonic sequence (they share a
  single machine `MailboxReceiver`), and the gateway opens each with EXACTLY ONE
  `Accept`; a replayed/reordered/duplicate frame is rejected as a stale sequence, and a
  frame that follows a sequence GAP (a preceding frame the relay dropped or reordered) is
  DROPPED, not routed. The input plane is therefore **best-effort under relay
  misbehavior**: an in-order relay never sets a gap, but a dropped/reordered frame may
  cost a keystroke — fail-closed, since dropping a keystroke is strictly safer than
  misrouting it.
- **`take_control_end`** is the caller-scoped teardown of one's OWN control session:
  it carries the `session_id` and lease `generation` (mirroring `detach`; no device
  signature), clears the control session, and releases the lease — shutting the input
  gate.

### `approve`

The phone's answer to one pending `approval_request` (interaction-schema.md IS-LIFE-4).
It is a signed, MUTATING remote-tier op and rides `requireRemoteAuthz` exactly like
`kill`/`device_revoke`/`take_control` (ADR-007 D4: no remote-class mutating op executes
without a valid device signature). Its capability class is `ActionApprove`, so a
`read_approve` device may answer a card without being able to control anything.

The body rides in `Control.approve` (`ApproveReq`: `session`, `agent_instance`,
`interaction_id`, `content_hash`, `expires_at`, `decision`), reconstructed by the gateway
from the sealed `RemoteCommand.approve` the phone appended. Three rules make it what it is:

- **The signed tuple's `content_hash` IS the interaction's own** — ADR-007 D7 spends the
  one content slot on the interaction content, and the phone echoes `content_hash` and
  `expires_at` **verbatim** (IS-APR-2). The daemon decodes the hash from the wire body and
  authorizes against it, so a relay or gateway that swaps it breaks the signature rather
  than redirecting the approval. A `content_hash` that is not 32 bytes of hex is refused
  `invalid_field`, and `approve.session` must equal `session_id` or the frame is refused
  before authorization.
- **The `decision` is deliberately UNSIGNED** (IS-LIFE-4). It rides inside the
  epoch-sealed frame — unforgeable by the relay, alterable only by the gateway, which is
  the documented D4/D5 owner-uid residual and not a new one.
- **The daemon validates before any effect, and then APPLIES the answer.** ADR-007 D7 forbids
  translating an approve into a *blind* keystroke; Mirror M1.2 (mirror-program.md section 3)
  is what makes it a sighted one. The stored binding tuple (agent instance, content hash,
  daemon-authoritative expiry) and the offered decision set are checked first, and only then
  does the daemon read the session's LIVE screen and — if the session's adapter still
  recognizes a permission dialog it holds a **recorded** key map for — write that dialog's own
  keys into the session's PTY through the shared session tap. The card is left pending on
  every refusal below.

  | refused because | code |
  |---|---|
  | the binding tuple, the expiry echo, or the daemon's own window does not match | `stale_approval` |
  | an answer has already been typed for this request and is awaiting observation | `stale_approval` |
  | the live screen no longer shows an answerable dialog (the terminal answered first) | `stale_approval` |
  | the decision was never offered by the request | `invalid_field` |
  | the decision's adapter-classified verdict is neither allow nor deny, so no key answers it | `invalid_field` |
  | this session's CLI is not answered by keystroke at all, or its PTY is unreachable | *(no code)* |

  The screen gate is the safety property, not a formality: between the phone rendering its
  card and the tap arriving, the owner may have answered at the terminal, and a key typed at
  a dismissed dialog lands in the composer as input the agent acts on.

- **`ok` means APPLIED, not RESOLVED.** The daemon journals no `approval_resolved` on the op.
  §3.6's record lands when the daemon OBSERVES the session leave the waiting state
  (IS-LIFE-2's existing paths), and is attributed `by: phone` echoing the phone's
  `operation_id` because the daemon typed that answer itself. A dialog still on screen a few
  seconds after the keys were written is surfaced as a `session_status` item and never as a
  resolution: a card may not claim an outcome nobody observed.

`operation_id` is the phone-minted idempotency key of the OP and is never equal to
`interaction_id`, which names the interaction (IS-APR-1). No replay dedup is needed: a
re-delivered approve finds the approval already answered or already resolved, and is refused
`stale_approval` either way.

### `session_launch` / `composer_send` / `operation_status` / `turn_interrupt` / `terminal_control_begin` / `terminal_control_end`

> AMENDED BY WAVE R5 (2026-08-16, ADR-007 B144(b)): `session_launch` and
> `operation_status` now have REAL handlers and no longer answer `op_not_implemented`;
> see "`session_launch` / `launch_presets` / `operation_status` (Wave R5)" below. The
> choke-point ordering this section pins (authz first, then `body_version`, then the
> op-specific reply) is inherited by the real handlers unchanged.
>
> AMENDED BY WAVE R6 (2026-08-19, Mirror M2.4, ADR-009 (8)): `composer_send` and
> `turn_interrupt` now have REAL handlers too — see "`composer_send` / `turn_interrupt`
> / `interaction_history` / `interaction_detail` (Wave R6)" below, with the same
> inherited choke-point ordering. Only `terminal_control_begin` and
> `terminal_control_end` remain refusal-only exactly as described here.
>
> AMENDED BY WAVE R8 (2026-08-20, ADR-017 T6): `terminal_control_begin` and
> `terminal_control_end` now have REAL handlers as well, so the refusal-only dispatch this
> section described has **no ops left and is deleted from `server.go`**. Every one of the
> six inherited its ordering unchanged -- authz first, then `body_version`, then the
> op-specific reply -- and `r1_refusalops_test.go` still drives all six through those
> assertions; what changed, op by op, is the CODE each answers a malformed frame with:
> `terminal_control_begin` is refused `invalid_field` (a bodyless begin binds no
> incarnation) and `terminal_control_end` is refused `stale_generation` (there is no
> generation on this connection to end). `op_not_implemented` itself is NOT retired: it is
> still what a daemon WITHOUT the seam answers, which is a different fact from "this build
> does not know the op".
>
> R8 also lands the two UNSIGNED frame kinds ADR-017 T6 pairs with them,
> **`terminal_input`** and **`terminal_control_keepalive`**. They carry no device signature
> and reach no device authenticator: what authorises them is the E2EE frame's own
> authenticated sender and sequence PLUS the confirmed control generation, re-evaluated on
> EVERY frame alongside the kill switch, the device's continued registration and the
> session's capability record (T6-e). That is the sole exception to full-body signatures in
> this protocol and is deliberately the SAME exception ADR-007's 2026-07-24 Decision 1
> already carries; it is held to exactly two body types and one live generation, which is
> what keeps it an exception rather than a policy. A refused frame is DROPPED and never
> buffered (T6-f), so a phone can never turn live-only input into a short offline queue.
>
> And **`terminal_subscribe` gains a SESSION-SCOPED capability gate** (amendment T2-c),
> after the kill switch and before any tap opens, remote tier only: a session whose
> daemon-authored capability record does not permit a terminal view is refused
> `capability_refused`, and the gate is re-read before EVERY emission so a session
> degraded, revoked or replaced mid-stream stops within a tick.

The Wave R1 "refusal-ops" skeleton (playbook §6.3, ADR-017 T5, ADR-007 B144): six signed
remote-tier ops landing as **refusal-only** daemon handlers ahead of their real business
logic. Five are MUTATING (`session_launch`, `composer_send`, `turn_interrupt`,
`terminal_control_begin`, `terminal_control_end`); `operation_status` is a READ, on
`push_prefs`'s own precedent — it cannot start, stop or type into anything, so a read-only
paired device may still poll the status of its own pending operation.

Each carries the usual mutating-op device-auth fields (`operation_id`, `device_id`,
`device_sig`, `expires_at`) plus `body_version`, and runs through the SAME
`requireRemoteAuthz` choke point as `kill`/`delete`/`launch`/`approve` (kill switch,
`operation_id`, device signature, capability) **before** any op-specific reply — a forged
signature or a missing device field is refused `not_authorized`/`invalid_field` and never
reaches the refusal below. `session_launch` and `operation_status` name no session instance
yet and sign over `OperationSessionSentinel` (`"@op"`, `LaunchSessionSentinel`'s sibling)
rather than a `session_id`; the other four sign over the `session_id` they target.

Once authorized, the daemon checks `body_version` against the one version this machine
currently accepts (`schema.CurrentProfileVersion`, shared across the whole R1 companion
set, `RemoteProfileV1` above): a mismatch — including an absent (`0`) `body_version`, which
is never treated as an implicit "version 1" — is refused `invalid_field` naming the
accepted version. Only once **both** hold does the daemon reply `error` with
`op_not_implemented`, naming the op in its `error` text: a name this build recognises
(mapped in `actionClass`, `internal/skeleton/deviceauth.go`) but has not yet built a real
handler for — distinguishable from the plain "unknown op" `error` an unrecognised action
still gets.

The gateway forwards all six to the daemon **unchanged** (`opForAction`, Op == Action,
mirroring `kill`/`delete`/`approve`/`push_prefs`) rather than refusing any of them locally:
only the daemon holds the device registry `requireRemoteAuthz` authorizes against, and the
gateway is a blind conduit.

`terminal_input` and `terminal_control_keepalive` (ADR-017 T4/T6) are **deliberately
excluded** from this vocabulary and from `actionClass`: they ride only the E2EE frame's own
authenticated sender/sequence and a confirmed control generation, never a per-frame
signature — the same exception the existing lease input frame already takes. Both stay on
the generic unmapped-action `error`, never `op_not_implemented`.

Each op's own body (`composer_send`'s text, `session_launch`'s preset id, ...) and its real
handler are a later slice's amendment obligation (GG-7 applies again when they land); this
skeleton carries only the one field every one of the six needs to refuse a version mismatch
honestly, and `body_version` is not yet bound into the device signature via `content_hash`.
Also outstanding: `SessionCapabilities` (ADR-017 T2, `RemoteProfileV1` above) already has a
producer (`internal/skeleton/capability.go`) but no daemon-side consumer, so today's
`op_not_implemented` refusal for `terminal_control_begin`/`terminal_control_end` runs
without the T2 per-session capability gate (`terminal_fallback`) and `turn_interrupt`
without T6's `interrupt` gate — wiring that lookup in belongs to each op's own real handler.

### `session_launch` / `launch_presets` / `operation_status` (Wave R5)

The phone remote-launch vocabulary (ADR-007 B144(b), D8 restrictions retained in full;
playbook "Wave R5"). All three are session-less and sign over `OperationSessionSentinel`.

**`launch_presets`** is the signed READ of the machine-authored preset list: the reply
carries `presets` (`LaunchPresetView`: opaque `id`, `display_name`, `agent`, canonical
symlink-resolved `root`, allowlisted `options`, `worktree` default, content-bound
`revision`) plus `preset_policy_revision` and `device_capability` (the signer's own
registry-pinned tier, stated by the machine so the phone can render its tier-denied
launch state honestly; empty when the backend exposes no capability seam). Empty custody
answers an empty list — never an invented default (ADR-007 B135). Presets are
MACHINE-AUTHORED (`swarm remote presets add/list/edit/remove`); nothing in one ever comes
from a phone.

**`session_launch`** resolves ONLY a machine-authored preset at the signed revision. The
body (`Control.session_launch`) is bound into the device signature via
`SessionLaunchContentHash(preset_id, preset_revision, initial_prompt)`, so a gateway
cannot re-point a valid signature at a different preset or prompt. After the shared
authz + `body_version` gates, refusals fire in order and all BEFORE any argv composition:
missing body → `invalid_field`; an id this machine never authored → **`unknown_preset`**
(remedy: re-list); a right id at a changed revision → **`stale_preset`** (playbook:447-448
— never silently launching different policy; remedy: re-confirm); a preset carrying a
hard-forbidden option value → `policy` (the SAME hard-coded remote denylist free-form
launch rides, R-POL.4); a root outside the machine-configured allowed roots → `policy`
(the SAME `LaunchPolicy` seam, R-POL.3, fail-closed absent). The composed spec comes from
the resolved preset alone — resolved root as cwd, preset options copied, NO client env
ever — and carries the signed `operation_id` so the daemon's EXISTING two-phase
idempotent reservation engages: a network retry of the same `operation_id` converges on
the one session and never spawns a second process. Success replies op `session_launch`
with the launched `session` view; both the applied launch and every semantic refusal are
recorded on the D10 activity log.

The agent ENVIRONMENT of that spec is daemon policy, which is ADR-007 D8's other half:
the phone supplies none, and the daemon fills it from its OWN process environment through
the same normative allowlist a local launch is filtered by (`persist.FilterEnv` — PATH,
HOME, SHELL, TERM, the locale family, venv/conda, the two provider credentials; everything
else dropped). The daemon process is the user's machine environment, so ADR-006's
billing-inheritance rule holds one level up, and there is no configuration surface for a
phone to reach.

One reply is neither success nor refusal: **`outcome_unknown`** (ADR-017 T9's delivery
vocabulary, the same state `operation_status` reports). It is the answer when the signed
`operation_id` is already IN FLIGHT under another driver — a redelivery racing its
original — and its outcome cannot be decided yet: the daemon will neither claim the
in-flight reservation as an applied session (it can still roll back) nor drive a second
process for it. The phone renders it as undecidable and sends the user to the session list
rather than reporting either a created session or a refusal.

**`operation_status`** is the reconciliation READ: `subject_operation_id` names the
asked-about op and is BOUND into the device signature via
`OperationStatusContentHash(subject_operation_id)` (round-2: unbound, a compromised
gateway could re-point a valid signature at another operation id and read back that
operation's namespaced session id — and the op is READ class, so any paired tier could).
The reply's `operation_outcome` is `applied` (authoritative, with the
session id), `outcome_unknown` (a launch that died mid-flight and cannot be proven —
never silent), or `unknown_operation` (no record; never invented). The read has no side
effect and never authorizes a retry (playbook:449): re-sending the SAME signed
`session_launch` operation id is the one re-driver.

### `composer_send` / `turn_interrupt` / `interaction_history` / `interaction_detail` (Wave R6)

The complete-chat vocabulary (Mirror M2.4 / M3.1 / M3.3, ADR-009 (5)/(8), ADR-014,
interaction-schema.md IS-LIFE-5 and IS-CAP-2/-3).

**`composer_send`** is the phone's structured message into one session. The body
(`Control.composer_send`: `session`, `session_instance`, `expected_turn`, `text`) is bound
into the device signature via `ComposerSendContentHash`, recomputed daemon-side from the
forwarded body, so a gateway cannot alter the text, render context, or incarnation under a
valid signature. For rolling authentication compatibility an absent instance retains the old
three-field hash, but the structural gate then refuses that body upgrade-required; it is never
delivered unbound. After the shared authz + `body_version` gates,
structural refusals fire `invalid_field` in order: missing body; a body `session` that is
not the signed `session_id` (the approve collision rule); empty `text`; text past the
`send_input` path's own 4096-byte bound (refused, never truncated — a clipped send submits
a different message than the one the signature covered); missing `session_instance`.
`expected_turn` is advisory for
composer delivery. The daemon enqueues accepted messages in a per-session FIFO and selects
the session's CURRENT incarnation, capability, sink, and provider state for each head. A
replaced incarnation refuses `stale_instance` before provider I/O. A live native turn is steered; an idle
backend starts a turn. The native turn id returned by `turn/start` is reserved until the
event pump folds `turn/started`, so immediate follow-ups steer rather than create a competing
turn. A typed provider refusal that says the selected turn already completed is re-resolved
once with the same `clientUserMessageId`. Stop remains a strict turn-scoped barrier and may
invalidate older queued sends; it never races a retry into a post-Stop turn. Each operation id
has a durable `prepared -> executing -> completed/failed` lifecycle: waiting/preflight remains
replayable `prepared`, `executing` begins immediately before sink I/O, exact terminal codes are
cached, and an unverifiable executing replay returns `outcome_unknown` rather than duplicating
the message. For a keystroke composer, the accepted send is
written into the session's PTY through the daemon's own input path with the r3p framing
(the CR that runs the message never shares a write with it), and the daemon remembers the
injection so the NEXT captured `UserPromptSubmit` echoing that text journals with
`source: "phone"` and the op's `operation_id`.

`operation_id` is the delivery idempotency key. A committed replay returns its cached result
without delivering twice. A crash-shaped prepared/executing replay is refused as outcome
unknown rather than blindly redelivered. This differs deliberately from idempotent kill/delete.

> ATTRIBUTION IS BOUNDED, NOT INFALLIBLE (amended by the Wave R6 review fix-pack, finding
> B9). This paragraph used to end "an owner-typed prompt keeps `owner` and does not consume
> the correlation", with no qualifier, and that is not something the mechanism can promise.
> The CLI's `UserPromptSubmit` hook is the only echo and carries no injection id, so the
> daemon correlates BY TEXT — and a probe showed both directions of the resulting collision:
> an owner-typed `yes` at the terminal was stamped `source: "phone"` carrying the phone's
> `operation_id`, because a phone send of `yes` was still pending. Short words are exactly
> the ones two parties type identically. The correlation is therefore TIME-BOUNDED: a
> pending injection expires after `skeleton.pendingSendTTL` (10 s, ~3 orders of magnitude
> over the local hook round trip) and a prompt arriving after it keeps the adapter's honest
> `owner`. What the daemon promises is that an attribution of `phone` is backed by an
> injection it watched WITHIN that window; what it cannot promise is that two identical
> prompts inside one window are told apart.

**`composer_send` is refused while the current session instance has no freshly proven
structured sink.** A proven `structured_gap` remains permanently visible in history and
immediately publishes `{structured_chat:false, terminal_fallback:false,
terminal_control:false}`. Future events continue ingesting. A later clean hook drain plus a
fresh current-shim hello advertising atomic submit, or an initialized current backend,
may publish an ordered recovery `{true,false,false}` for that exact instance. Only then is
the composer accepted again; the history marker is not erased. Until then the refusal is
**`structured_unsupported`** and nothing is typed.

Managed OpenCode uses an independent `native_composer` capability beside
`native_interaction_version:2`. It requires the current qualified native Prompt
sink, exact worker instance and healthy observer; it is never restored from a
saved capability record. Its generic `structured_chat` descriptor remains false.
The phone's existing signed `composer_send` body enters durable native input
custody with source `phone`, under the same shim/controller/draft and unknown-input
fences as owner semantic messages. Admission requires the exact native user
message, with the full input hash qualifying a clipped echo. It does not use the
legacy hook/text attribution described above.

> Compatibility note. A capability record that exists and says false is refused; a durable
> gap marker with no record is also refused. Absence with no marker retains the narrow local
> startup-window compatibility behavior. Remote routing remains fail-closed on an absent or
> invalid record.

**`composer_send` can still be merged with the owner's draft, and is not yet fixed.** The
injection writes the text and the CR through the session tap with no check that the
terminal's input region is empty; if the owner has a half-typed line there when the send
lands, the phone's text is APPENDED and the CR submits the concatenation. ADR-017's
IS-LIFE-5 amendment obligation (`expected_input_revision`, enforced by a shim-wide input
transaction) is the fix, `internal/shim` is out of Wave R6's scope, and the gap is disclosed
in ADR-017's "Deferred, disclosed" and in docs/verification/r6-chat.md rather than papered
over.

**`turn_interrupt`** is the semantic Stop as a signed op. Its body
(`Control.turn_interrupt`: `session`, `expected_turn`) is bound into the device signature
via `TurnInterruptContentHash(session, expected_turn)`, recomputed daemon-side, so a gateway
cannot re-point a valid Stop at a different turn. After the shared authz + `body_version`
gates the structural refusals fire `invalid_field` in order: missing `session_id`; missing
body; a body `session` that is not the signed `session_id`; an EMPTY `expected_turn`. The
daemon then checks `expected_turn` against the session's CURRENT turn and refuses
**`stale_turn`** having typed nothing. Only then does it resolve the session's adapter seam
and either type that adapter's OWN declared cancel sequence, or refuse
**`interrupt_unsupported`** having typed nothing (ADR-017's honest degrade: "this provider
version has no safe remote interrupt" is a nameable state, never a guessed keystroke and
never a silent OK).

> AMENDED BY THE WAVE R6 REVIEW FIX-PACK (finding B7). This op was specified here as
> carrying "NO body — the signed tuple's `session_id` is its whole subject, so no new crypto
> appears anywhere on its path", and the bodylessness was sold as a virtue. It was a defect.
> At the time this fix landed, `composer_send` carried a strict `expected_turn` because a tap lands
> later than it was rendered. Composer delivery now treats that field as advisory signed context,
> while Stop is still tapped under exactly that race; probed, a Stop rendered against turn
> A returned `ok` and typed the cancel sequence into turn B, which in playbook §8.1 is the
> turn the OWNER just started from the terminal. The Claude adapter's own note records that
> the cancel key at an IDLE prompt clears the composer, so a late Stop wipes the terminal
> user's half-typed line. The signed tuple's session is the AUTHORIZATION subject; the turn
> is the OPERATIONAL one, and the op had none. The "no new crypto" half of the old sentence
> still holds exactly: the body rides the tuple's EXISTING content slot, `composer_send`'s
> own arrangement. `expected_turn` is REQUIRED and non-empty — there is deliberately no
> spelling of "interrupt whatever is running", which is what closes the idle case.

**`interaction_history`** and **`interaction_detail`** are UNSIGNED reads on the
`terminal_watch` precedent (IS-CAP-2): never forwarded to the device authenticator, no
device fields, and no new device-signed action — `actionClass` stays closed. They ARE
gateway-routed (`opForAction`, `ActionInteractionHistory` / `ActionInteractionDetail`), and
a read whose body was stripped in transit is refused at the gateway rather than forwarded
bodyless, the rule `launch` / `approve` / `session_launch` / `composer_send` already ride.
Daemon-side both require the negotiated `journal` capability AND honor the remote kill
switch, exactly as `journal_read` does — the same two gates, the same two refusals, on the
same plane.

> CORRECTED BY THE WAVE R6 REVIEW FIX-PACK (finding B2). The gate sentence above used to
> read "gating (capability, kill switch) is daemon-side, behind the seams", and the seams
> applied neither: with the kill switch OFF, `journal_read` refused while
> `interaction_history` served a `user_message`'s text verbatim and `interaction_detail`
> served a full pre-truncation output body; with NO capability negotiated, `journal_read`
> refused and `interaction_history` still served. Remote tier only — the owner tier shares
> the kill-switch-implementing core and is never gated.

`interaction_history` (`Control.interaction_history`: `session`, `before_item`,
`limit`) answers on the existing `journal` carrier — every record the named session's,
strictly older than a non-empty `before_item` (or the newest retained page when it is empty),
ascending by cursor, normally at most `limit` and always within the conservative 512 KiB serialized-record
budget — plus
`history_floor` when nothing older is retained. Under ADR-033 the host window is
RAM-only: an anchor outside that window answers an empty page with
`history_floor=true`, including after supervisor restart. A non-positive `limit`
is refused `invalid_field`. The page also carries every
`structured_gap` boundary inside its range, beside the `interaction` records: a page that
omitted them would span a proven tear contiguously, which is ADR-017's silently-bridged gap.
`limit` bounds RECORDS but the page is closed over every ITEM IDENTITY it contains — the window
is the largest whole-identity suffix that fits both bounds. When interleaving makes no such
suffix fit the count (A(head), B, A(delta)), the minimal closed suffix may exceed `limit`; the
byte budget remains hard. One whole item above the byte budget is refused
`unavailable` rather than cut or sealed into an oversized relay frame. (Amended by the fix-pack, finding B5: the trim was by raw record over
a channel the phone pages by item id, so a multi-record `agent_message` could arrive as a
headless tail that the phone rendered as a whole message and that no later page could ever
return.) The boundary rule is ONE-SIDED, and review round 2 recorded that rather than leaving
it implied: the page BEGINS on an item boundary and ENDS at `before_item`'s first record's
cursor, so an item whose own later increments follow that cursor is delivered head-only. The
consumer's rule keeps that honest rather than corrupt — a record that does not strictly advance
its item's cursor is dropped, never concatenated in the wrong place — so what a reader sees is a
message that stops early. ADR-014 A6 carries the full accounting. `interaction_detail`
(`Control.interaction_detail`: `session`, `item_id`) answers exactly ONE `journal` record
whose `item` is the FULL pre-truncation body retained at capture time; outside the bounded
retention window it answers the sealed **`unavailable`** with no records at all (IS-CAP-3:
never a partial body presented as whole).

For qualified OpenCode content, `interaction_history` may carry `native:true` and
an opaque `native_cursor` (at most 8192 bytes). The read retains the same sealed
epoch envelope, negotiated journal capability and kill-switch gates; it does not
gain a device signature or mutation body version. The reply carries no `journal`
records: `native_history` has `v:2`, at most 200 imported replacement `items`, a
64-character lowercase hexadecimal scope, `next_cursor` and `floor`. The complete
encoded page is bounded to 512 KiB. A non-floor page must return a native cursor;
a floor page must not. An unrepresentable whole native row is refused rather than
advancing a cursor past omitted content.

Native scope binds the physical profile/root/creation identity. Native cursors
never become Swarm journal cursors or journal high-water marks. Imported pages
cannot contain pending request authority, input outcomes, owned operation IDs or
input hashes. They merge atomically into the bounded encrypted phone cache;
current live rows win. The exact pending read, current worker instance, scope and
accepted reply sequence fence late or foreign pages. Explicit newest-page reads
reset native paging; a capacity refusal preserves the prior cursor. Ordinary
interaction history retains the journal behavior above.

### `terminal_subscribe` / `terminal_snapshot`

Terminal peek (A7 renderer slice B), mirroring the
`journal_subscribe`/`journal_event` streaming pair. Unlike `take_control`, the peek
is **read-only** and works BEFORE any control session exists (no lease, no signed
op).

> ANDROID SURFACE AMENDMENT (ADR-017, 2026-08-30): the messages and handlers in this section remain
> for rolling wire compatibility and non-Android consumers. No production Android screen issues a
> terminal subscribe/watch, renders a terminal snapshot, or enters terminal control. It retains the
> normal transcript/composer shell for every session and renders unavailability inline.

> AMENDED BY ADR-017 (2026-08-15): the new capability-routed fallback is gated by the ADR-017 T2
> per-session capability record — a `terminal_fallback` session may open `TerminalViewV1`'s
> streaming and control-generation ops (`terminal_control_begin`/`terminal_input`/
> `terminal_control_end`, ADR-017 T4/T6 — `terminal_control_begin`/`terminal_control_end` land
> as this commit's refusal-only skeleton, documented below under "Control-op vocabulary";
> `terminal_input` stays deliberately unmapped per T6, see that section; the watch/unwatch op's
> wire name lands with a later R1 skeleton commit, since ADR-017 itself uses `terminal_watch` for
> both this section's legacy body and the new fallback stream) only when its daemon-authored
> `terminal_fallback` capability is
> true, and every `structured_chat` session has no route to it at all (T2 rule 4). This section's
> `terminal_subscribe`/`terminal_snapshot` pair is NOT gated by the capability record — it stays
> on the wire unchanged and un-deleted, reachable only under the legacy remote profile (ADR-017
> T4).

**Authorization is per tier** (ADR-010 A3). A **remote-tier** peek keeps its full
gate: the remote-control kill switch (checked at subscribe time, on every render tick
and before every emission — `swarm remote off` blanks an established peek), plus the
negotiated `remote-gateway` capability. An **owner-tier** connection on the main
socket needs neither: ADR-004's v1 trust model already grants any same-user process on
that socket full daemon power, and the switch is the remote tier's master override, so
it must never blank the owner's own view of the owner's own machine. This is a
relaxation of authorization ONLY — the render path, the read-only tap and the
sanitization are identical on both tiers, and a backend that implements no terminal tap
still refuses on both.

- **`terminal_subscribe`** requests the server-rendered terminal snapshot stream for
  a `session_id`. The daemon renders that session's VT grid off a persistent
  read-only fan-out tap and streams `terminal_snapshot` frames as the grid changes.
- **`terminal_snapshot`** is daemon → client. It carries a `terminal`
  (`TerminalSnapshot`): the namespaced `session`, the sanitized plain-text `lines`
  (every control byte stripped daemon-side), and the `cols`/`rows` the grid was
  rendered at. The VT emulator and the raw hostile PTY bytes stay off the
  network-facing sidecar — only this sanitized text crosses the daemon → gateway
  socket.

### `send_input`

**Owner-tier only** one-shot steering write (ADR-010 Amendment 1 A2), behind
`swarm send`. The daemon writes ONE message into `session_id`'s shim through the same
input funnel every lease write uses. It never takes, bumps or supersedes the attach
lease — that is why it is a distinct op rather than a local control session, which
would kick an attached human off mid-keystroke. It is **refused `not_authorized` on the
remote tier**, before the session is resolved and before any authorization is consulted
(mirroring `attach`): the remote tier keeps its own signed `take_control` lane. The
daemon's supervision component authors its notifications to a source session through
this same serialized path (ADR-010 Amendment 3 C3), so they carry every guarantee and
bound below.

The `send_input` payload (`SendInputReq`) carries `text`, `submit` and `key`, and names
**exactly one mode** per request:

- **text mode** — `text` is the message. With `submit` (the default of `swarm send`) the
  daemon appends the CR that runs it; `--no-submit` leaves the text sitting in the
  session's input box. `text` is capped at 4096 bytes, the bound the input path already
  imposes on a single PTY write.
- **key mode** — `key` is ONE name from the closed vocabulary `enter` (CR), `esc`
  (`0x1b`), `ctrl-c` (`0x03`), `tab` (`0x09`), `up` (`ESC [ A`) and `down` (`ESC [ B`).
  An unknown name is refused, never guessed at.

Both set, neither set, an unknown key, or over-long text are refused `invalid_field`
with nothing written. A session that is not running is refused with a plain error
carrying **no** `error_code`: the closed code vocabulary has no fit for "the target
cannot receive input", and nothing is written either way.

**Framing and the gap are the daemon's job** (`internal/submitframe`, bead
`agents-tracker-r3p`). A text message is at most TWO PTY writes: the text verbatim in
one write — embedded newlines are content, which the CLI's paste heuristic renders as a
multi-line draft — then, with `submit`, the CR that runs it in a write of its own, so a
PTY write never mixes the message with the byte that submits it (which Claude Code's TUI
reads as an unsubmitted paste). ~150 ms must elapse between those two writes, and the
**daemon sleeps it** while holding the session's input serialization: the shim must
never sleep, because its PTY writer lock is shared with the VT emulator's DSR/CPR reply
pump. A message sleeps at most once, so that hold is bounded by the gap plus two writes
however long or newline-heavy the text is.

**The text is framed as a paste when the agent asked for one** (ADR-010 Amendment 9). The
daemon hands the text frame to the shim's `paste_input` op; the shim writes it inside
bracketed-paste markers (`CSI 200 ~` ... `CSI 201 ~`) when the agent has enabled DECSET
2004, and verbatim otherwise. A CLI that guesses pastes from timing (codex) would otherwise
read a CR arriving during a long burst as a newline and leave the message unsent. Markers
inside the text are removed first. The CR stays outside the markers, after the gap. A key
message is never pasted. A shim that predates the op gets the text as ordinary input.

That serialization is held across both frames, so the message is atomic against
**owner-tier** lease input — a concurrent owner-tier controller's keystrokes land wholly
before the message or wholly after it, never between the text and its CR (invariant S2).
The scope is deliberate: the owner-tier and remote-tier servers are distinct values with
distinct per-session serializations over one shared tap, so a remote `take_control`
controller CAN interleave. That is accepted for the personal single-owner model — a
remote take-control is the human deliberately grabbing the session (ADR-010 A2).

If the CR write fails after the text has landed, the refusal says so distinctly ("text
delivered, submit not sent"): the message is half-delivered, and `swarm peek` plus
`swarm send --key enter` recovers it. A bare refusal would be indistinguishable from one
that wrote nothing.

### `detach`

Two directions share this op:
- **client → daemon**: the controller sends `detach` with `session_id` and its
  `generation` to release the lease; the daemon validates the `generation` against
  the current lease (a delayed old-generation detach is ignored, so it cannot
  release a lease held by a later controller), then stops the stream and closes the
  single upstream pipe (1→0, L3).
- **daemon → client**: the daemon sends `detach` to a controller whose lease has
  ended (supersede or orderly release), signalling that its live frame stream is
  closing.

### `resize`

The controller sends `resize` with `session_id`, its `generation`, and `cols`/
`rows`. The daemon honors it only under the current generation and only when the
dimensions are in range; a stale or out-of-range resize is dropped server-side
(S2/P-5/P-6). Input authority is likewise bound to the connection's generation:
`TDataIn` frames carry no per-frame generation, and a superseded connection's
input is dropped.

### `subscribe`

The client sends `subscribe`. The daemon replies with `ok`, then streams `event`
messages as session status changes. A subscriber that stops reading is
disconnected within a bound; it never blocks the daemon's event loop or other
subscribers (S9). Events are latest-state snapshots: consecutive changes may
coalesce, and after any change the latest committed state reaches a healthy
subscriber within one second (L1, ADR-008).

### `event`

Daemon → client. Carries a `session` view (stamped for the receiving endpoint,
with the precomputed `group`) describing a session whose status just changed.

### `lease`

Daemon → client. The reply to `attach`, carrying the granted `generation` for the
controller lease. Generations are monotonic per session for the daemon's lifetime
and are never reused.

### `ok`

Daemon → client. A generic success acknowledgement (e.g. for `kill`, `delete`,
`subscribe`).

### `error`

Daemon → client. A failure reply carrying human-readable `error` text. Used for an
unknown op, a failed handshake, a rejected field, a foreign endpoint/namespace, or
any op the daemon refuses. Receiving it never tears down the connection: the
server survives to serve the next request.

## Namespacing (F-1 / F-2)

Every applicable message carries an `endpoint_id`, and every session-scoped op
carries a `session_id` namespaced as `<endpoint_id>/<local>`. A message addressed
to a foreign endpoint, or a session id whose namespace belongs to a different
endpoint, is rejected before the daemon is touched. No message field references a
transport-specific construct (a socket path, socket address, peer credential, or
file-descriptor handoff), so a future non-UDS transport can reuse these schemas
unchanged (F-2).

### Context guard settings (ADR-023)

The owner-tier-only `context_guard_get` and `context_guard_set` operations require the
negotiated `context-guard-settings` capability. Their additive bodies are
`context_guard_settings` (the current versioned settings document) and
`context_guard_set` (the compare-and-swap request). The document carries
`schema_version`, `revision`, and `auto_compact`; the set body carries
`expected_revision`, while `auto_compact` carries `enabled` and `threshold_percent`.
The only accepted schema version is 1 and the threshold is an inclusive integer 40..95.
Remote-tier callers are refused before body or backend access. A stale CAS is
`stale_revision`; a missing or untrustworthy backend/document is `unavailable`.

### Provider login management (ADR-034)

The owner-tier `login_manage` operation requires the negotiated `logins.manage.v1`
capability. Its request and reply bodies are `logins_request` (`LoginsReq`) and
`logins_result` (`LoginsReply`). The closed action vocabulary is `list`, `start`,
`status`, `cancel_login`, `complete`, `activate`, `relogin`, `remove`,
`cancel_switch`, and `deactivate`. Provider values are `claude` and `codex`.
Mutations carry `expected_revision` where applicable; a stale registry
compare-and-swap is `stale_revision`. Invalid fields are `invalid_field`; an
unavailable backend or unnegotiated operation is `unavailable` or
`capability_refused`. The server refuses remote-tier calls as `not_authorized`
before inspecting the body or invoking the backend.

`LoginsReq` carries the action and optional provider, login ID, label, job ID, and
expected registry revision. It carries no credentials, import path, discussion
assignment, or per-session login selector. `LoginView` reports a saved login's
provider, label, active flag, and state (`ready`, `needs-login`, or `limited`).
`ProviderLoginView` reports the provider's selected login and state (`native`,
`active`, `switching`, or `waiting`), with a short safe-to-display reason while
waiting. With no selected login, its optional `managed_running` counts the
running discussions still bound to Swarm's managed home. Provider switching fences new work, waits for safe boundaries and
terminal detachment, then resumes exact native conversations without replaying a
failed prompt or tool operation. `cancel_switch` cancels the pending provider
switch. `deactivate` requires `provider` and returns that provider to native
sign-in through a switch journal with no destination. Its discussions end rather
than resume. While it is pending, the provider state is `switching` with a
safe-to-display reason.

`LoginJobView` is live owner-local sign-in status. Its states include `starting`,
`authenticating`, `verifying`, `ready`, `failed`, `cancelled`, `complete`, and
`cancelling`. Device verification URL, user code, and the private native login
socket are transient status fields only: they are not written to durable requests,
journals, or diagnostics. Credential values never cross this protocol. The
protocol remains version 1; these optional `Control` fields are available only
behind the owner-local capability. Android has no provider-login management route.

Resume roster projection groups explicit resume lineage (including shared missing ancestors), keeps the newest ended attempt or all running attempts, and leaves independent launches and handoffs separate. `list` returns all raw rows with projection annotations, retaining exact-ID lookup compatibility; `event` also retains actual session identity. The TUI and `swarm ls` apply the shared visibility filter. Clients must apply these annotations to avoid duplicate live rows. This projection does not alter the durable journal or phone journal reducer, which continue to expose raw session history.

`native_requests` is an owner-only read negotiated with `native-requests-v1`. With
no selectors it returns at most 128 short pending-request summaries; both
`request_id` and `native_session_id` select one full bound card. Full cards are
limited to 12 KiB and include complete native request JSON; a clipped card never
issues decision authority. `native_decide` binds the complete permission reply
or ordered question answers through `NativeDecisionContentHash`, including the
worker instance, root, generation, native target, request hash and daemon expiry.

`native_decision_status` is an owner-only read under the same capability. It takes
`session_id` and `operation_id` and returns `native_decision_receipt`. It can
reconcile the original durable intent through a private native receipt read; it
never posts another decision or treats disappearance as proof of processing.
Missing and expired request cards do not authorize a replacement operation.
