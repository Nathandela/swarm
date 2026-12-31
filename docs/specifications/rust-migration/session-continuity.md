# Session continuity across versions

Swarm is a light organiser. A stopped session must reopen after a Swarm release, a provider CLI update or an ordinary configuration edit, as it did on the Go system after [ADR-032](https://github.com/Nathandela/swarm/blob/f26648d69086e329132ac7849954d2f29a895387/docs/adr/ADR-032-light-organiser-drift-and-liveness.md). The Rust port reintroduced the four patterns that ADR removed. This note records the evidence, the rules the Rust implementation follows and the remaining work.

## Evidence

On 2026-12-09 the 1.0.9 to 1.0.11 switch stopped every session and relaunched it by script. Nine Codex resumes failed with `Codex native resume proof timed out`. Four failed with `Not a directory (os error 20)` and seven with `Claude background conversation is not registered`. The owner then restored names and tags over the raw daemon socket. On 2026-12-10 Codex rewrote `~/.codex/config.toml` at 07:37 with a new inode. Two Codex sessions killed at 07:39 could no longer resume from the board: `Codex native origin or authority changed`, shown as a relocation prompt. A helper agent recovered both through `swarm reattach --take-over`, which created new sessions without their name, tag or lineage.

Transcript reviews of Claude and Codex sessions found the same manual remedies after each switch: relaunch scripts, raw `rename` and `set_tag` requests, retries for timeouts, `chmod` on settings and edits of dispatcher state. The Go system restarted its daemon without stopping sessions, so these failures were rare there.

## Rules

1. **Configuration drift is accepted and logged.** A resume computes the current provider profile with the same admission checks as a fresh launch. Content or inode changes of provider-owned files (`config.toml`, `settings.json`) do not refuse. A changed subscription account is also accepted and logged (`resume accepted native account change`): another ChatGPT login for Codex, or another OAuth account or organization for Claude, in the same provider home is the owner's own login (beads swarm-nlwn, 2026-12-14). Maintenance refresh and hands-off apply the same rule (swarm-l9b3). A changed API key, a move between subscription and API-key billing, a different provider home, credential route or system policy still refuses, as does a change in which configuration files apply.
2. **Writer holds follow liveness.** Keep the reservation until there is evidence that the writer released the conversation. A different boot proves the old local processes are gone. Check for a new writer independently.
3. **Timeouts leave a pending operation.** Keep its exact operation ID and check the durable launch result before any retry. A launch can outlive a client connection or a supervisor.
4. **Identity carries over.** A resumed session keeps its predecessor's name, tag and lineage.
5. **Refusals name the cause.** A resume refusal is logged with the session and reason. It is not presented as a missing directory.

## Current state

| Rule | State |
|---|---|
| 1 | Codex resume and relocation compare configuration presence, not content. Claude resume no longer compares the `settings.json` digest. A `.codex` regular file counts as absent configuration. Credential routing still refuses: both profiles record a digest of the routing keys only (Codex `model_provider`, `model_providers`, base URLs and forced login; Claude routing `env` keys and forced login). Profiles from 1.0.11 lack the digest and resume when the config files are unchanged or the current routing is the default. |
| 2 | A writer without an exit record releases its conversation once its shim is gone (PID and start time), its provider worker and the worker's process group are gone, and any Codex app-server it recorded is gone with its group and no longer answers on the session socket within 0.5 s. An unknown worker identity holds. Identities recorded under another boot id count as gone; records without a boot id rely on PID and start time. The hold checks and the Claude and Codex resume preconditions share this rule. |
| 3 | Codex `thread/resume` allows 60 s inside the 85 s owner wait and the 100 s client wait. A late native registration is reconciled by the owner and on daemon restart. |
| 4 | The dashboard, `swarm ls` and Pilot show the current attempt of a resumed conversation. A Codex reattachment inherits the name and tag of a stopped ordinary viewer when the thread and native rollout match. |
| 5 | The board reserves relocation for an explicit move or a missing checkout. `swarm restore --session ID --json` names the action, reason and next step. Recovery events report UTC time, boot, source, operation, successor, stage and reason without including prompts or provider configuration. |

## Stopping and reopening a discussion

An optional named Claude profile binds the private TOML and the effective bearer token. A referenced file must match its SHA-256 before use. This credential replaces the ambient login for the selected child. The saved binding is checked at recovery preview, admission and child startup. A Claude-to-Claude handoff inherits the source selection. The supervisor rejects a conflicting selection and checks the digest again before reserving a child. Named profile changes also block upgrade carry before the manifest is recorded and are checked again before stopping that worker. Ordinary sessions from earlier versions keep their existing native account rules.

After a successful `swarm kill`, press `r` on the stopped row to continue. The daemon waits for the exit record and the original shim process to disappear before acknowledging termination. If it cannot confirm shutdown within six seconds, it reports an unknown outcome. Shared-native Hermes cancellation retains its separate native completion rules.

A branch switch or detached HEAD in a Swarm worktree is acceptable on resume when the physical checkout, Git registration, repository and ownership marker still match. Swarm leaves the current branch and local changes in place. Launch and deletion keep their own checks.

Codex child threads and the existing title helper keep the original binding. With a matching 0.179.0 viewer and server, the observer recognizes the exact ephemeral system and `tui_side_chat` events. A side pane holds automated input until the matching close is observed. The primary history stays available after shutdown. On 0.151.0 a new viewer can announce its primary before the observer can subscribe. The observer retries the exact temporary `list_turns` error up to three times at one-second intervals. The saved-thread proof remains mandatory for a resume. These rules do not extend Context Guard version support.

A different user thread, unknown alternate or conflicting observation preserves the first change and blocks automatic recovery. The owner can choose among currently verified histories from this checkout. A saved choice binds the source, provider evidence, candidate list and file revisions. An older token-only Codex marker can be cleared logically only for a resumed viewer whose reservation, observation and rollout agree, with no recorded primary change. An absent observation requires a previous exact rollout header and no change marker. Swarm leaves the original evidence on disk.

Claude compares authenticated hook observations, native registration and transcript identity. A conversation change can offer several matching histories. An ordinary viewer missing its original settings receipt requires explicit confirmation of current admissible settings. This creates authority for the successor only. Changed saved project authority or unsupported active hooks or plugins still block the launch.

The supervisor groups explicit resume links within a provider and endpoint. It also reconstructs older Codex imports from matching native history. Names and directories alone never group rows. Live writers remain visible. An unsuccessful launch leaves the clean source available. The raw list and exact session IDs retain prior attempts for history, worktree ownership and diagnostics. Deleting the newest attempt can reveal its predecessor.

## Recovery after a reboot

See the [operator guide](../../operations/session-recovery.md) for the board, command line, Pilot and repair paths. Following a reboot requires an owner action. Recovery never sends a task, approval or continuation.

The Linux supervisor stores a small `boots.json` index in `rust-v1`. It tracks active session incarnations, uncertain losses, the previous boot and older unresolved rows. A new boot rotates these sets. A daemon restart on the same boot preserves live shims. A launched session records its boot, token-bound owner, worker and readiness. Stop requests, maintenance, dismissal and a shim shutdown leave distinct evidence. A graceful shutdown can write a valid exit receipt, while a sudden power cut can leave none. An exit signal alone proves neither owner intent nor a host shutdown.

The board's `R` panel and `restore --last-boot` offer a batch only for ordinary, previously idle and verified Codex or Claude histories. Recheck identity, checkout, policy, outstanding work, writer, successors and maintenance before admitting a request. A missing index uses the most recent prior boot seen in owner records for review. If a rollback left a stale index and a later boot appears in owner records, both groups require review. Creation times can reduce eligibility, never grant it. Older unresolved, inconclusive, busy and interrupted approval rows require individual review. A host without a trusted boot ID has no automatic boot eligibility. Manager, schedule and linked work stay with their owning workflows.

A resume via the reliable launch protocol binds the source, operation, successor and expected native ID before starting the provider. The shim takes a one-time filesystem claim. On restart the daemon can cancel an unclaimed attempt atomically, reconcile a verified successor or keep an unresolved start pending. Same-source retries with matching intent reuse the existing operation. File locks guard the provider history across cooperating local installations. Linux additionally checks relevant process records. Standalone clients can ignore advisory locks, so a live or unconfirmed writer requires inspection.

Deleting a successful successor leaves a dismissal on its retained predecessor before the directory is retired. An unsuccessful launch leaves the source eligible unless an owner explicitly stopped that attempt. An explicit reopen remains available. If a stop cannot be written, the owner first tries to move the readiness receipt out of the eligible set. A stop without durable protection can fail. Resolve storage errors before retrying.

## Compatible live-switch activation and upgrade carry

`swarm upgrade --activate` uses the cold exclusive switch when no writers run. When a compatible supervisor and pinned shims are running, `--activate` runs compatible forward live-switch activation ([production contract](../production/continuity.md)): it verifies the offline signed proof bundle and `forward_adoption_sources` authorization, acquires `carry.lock` -> `admin.lock` -> `admission.lock`, quiesces and retires only the old supervisor, marks `effects/<target>` before switching `current`, and starts the target supervisor with a private one-use grant so every live shim keeps its PTY, process identity, and provider conversation without restarting. Unattached boards reconnect automatically. Missing forward authorization or an active blocker (attached client, Discord connector, schedule bridge, `pilot`, `watch`, or an earlier borrowed generation) returns `deferred-live-switch` with exit 2 and never falls through to stopping a session. Re-running `swarm upgrade --activate` completes an interrupted live switch idempotently.

`swarm upgrade --activate --carry` and `--unattended --carry` explicitly stop, switch, and reopen running sessions. They first record a manifest, `carry.json` in the installation root, with each session's agent, name, tag, directory, environment, size, conversation, manager flag and whether it started the upgrade. A detached worker, `swarm upgrade carry`, then does the rest. It runs in its own session and, under a systemd user manager, its own `systemd-run --user --scope`, so the end of the calling shell, session or unit does not stop it or the daemon it starts. `--rollback` always requires exclusive cold custody.

Before stopping anything the worker checks installation leases and platform limits. It stops the matching Discord connector unit, allows non-idle turns up to five minutes, saves later launches and their stop IDs before signalling them and stops the caller last. It closes open boards, stops the daemon and switches the release. The worker starts the daemon with the saved environment and restarts the connector. Dispatcher sessions stay with the connector.

The worker records a unique stop ID per entry. For ordinary Codex and Claude histories it must match the upgrade stop at admission. Owner stops, later successors, dismissals and reboot interruptions take precedence. Each eligible entry uses `resume_from` and a durable launch ID. A refusal, absent transcript, blank viewer or missing directory leaves the source available for repair or an explicitly separate launch. Carry sends no follow-up input and never falls through to external import, relocation or fresh creation. A failed switch can still restore eligible sessions on the active release. One unreadable row fails independently. A manifest write failure stops the sequence. A downgrade requires cold activation.

`swarm upgrade status` includes the manifest without the saved environment. Outcomes include `resumed`, `running`, `connector`, `skipped`, `pending` and `failed`. Failures and uncertain launches return a nonzero status.

`swarm restore --dry-run` shows the time and scope of the latest upgrade carry. Unqualified `swarm restore` finishes that carry without stopping sessions or switching releases. It can reopen a same-boot crash survivor. After a reboot use `swarm restore --last-boot` or the exact `--session` command printed beside an interrupted carry entry.

`swarm upgrade --unattended` stages and activates only when cold (no live writers). It carries sessions only with `--carry`, for example `ExecStart=.../swarm upgrade --unattended --carry` in the nightly unit. Without `--carry`, run `swarm upgrade --activate` after a nightly stage for live-switch activation (or `swarm upgrade --activate --carry` to explicitly restart sessions).

## Accepted limits

- A session created by 1.0.11 has no routing record. It resumes when the current routing is the vendor default, even if it used a custom provider before. The exposure is toward the vendor's default endpoint, and the account check still applies.
- The carry runs in the release that is active before the switch. The first release with the carry helps only the upgrade that leaves it. The connector is managed only through a systemd user unit that launches this installation; on macOS a running connector or board refuses the carry.
- The 60 s Codex resume proof starts after the app-server has started. It fits inside the 85 s daemon wait only while app-server startup takes less than 25 s.

## Next steps

- **Qualify the first live-adoption release pair.** The outgoing bridge and live-switch machinery ship with `forward_adoption_sources` empty until a signed pair passes the full two-generation qualification witness on macOS and Linux. Service overlap for Discord connectors and schedule bridges follows separately.
- **Keep the dispatcher account stable.** The Claude manager account fingerprint includes the `settings.json` digest, so a settings edit retires a running Claude dispatcher.
- **Admit OpenCode updates.** OpenCode resume requires the exact executable and version.

## Recovering after an unclean stop

Starting with 1.0.14, Swarm records a macOS volume UUID alongside the device and inode when the filesystem supplies it. The shared checkout check and Codex continuity checks can then recognize the same file on the same volume after a reboot renumbers devices. Existing records without this evidence still require the original device number. A changed inode or volume fails verification.

For a stopped Codex conversation that cannot resume from an old record, check the original working directory and use [targeted reattach](../../verification/rust-codex-reattach.md). The optional `--restore-zstd` flag handles a single compressed rollout. A matched predecessor stays on disk and disappears from the dashboard automatically.

If the shim died before recording an exit, deletion checks that the original writer is gone. Swarm retains the entry if it cannot establish shutdown or if the missing exit report is needed to remove a managed checkout. Deleting an ordinary lost entry leaves the provider conversation on disk.
