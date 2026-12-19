# Session continuity across versions

Swarm is a light organiser. A stopped session must reopen after a Swarm release, a provider CLI update or an ordinary configuration edit, as it did on the Go system after [ADR-032](https://github.com/Nathandela/swarm/blob/f26648d69086e329132ac7849954d2f29a895387/docs/adr/ADR-032-light-organiser-drift-and-liveness.md). The Rust port reintroduced the four patterns that ADR removed. This note records the evidence, the rules the Rust implementation follows and the remaining work.

## Evidence

On 2026-12-09 the 1.0.9 to 1.0.11 switch stopped every session and relaunched it by script. Nine Codex resumes failed with `Codex native resume proof timed out`. Four failed with `Not a directory (os error 20)` and seven with `Claude background conversation is not registered`. The owner then restored names and tags over the raw daemon socket. On 2026-12-10 Codex rewrote `~/.codex/config.toml` at 07:37 with a new inode. Two Codex sessions killed at 07:39 could no longer resume from the board: `Codex native origin or authority changed`, shown as a relocation prompt. A helper agent recovered both through `swarm reattach --take-over`, which created new sessions without their name, tag or lineage.

Transcript reviews of Claude and Codex sessions found the same manual remedies after each switch: relaunch scripts, raw `rename` and `set_tag` requests, retries for timeouts, `chmod` on settings and edits of dispatcher state. The Go system restarted its daemon without stopping sessions, so these failures were rare there.

## Rules

1. **Configuration drift is accepted and logged.** A resume computes the current provider profile with the same admission checks as a fresh launch. Content or inode changes of provider-owned files (`config.toml`, `settings.json`) do not refuse. A changed subscription account is also accepted and logged (`resume accepted native account change`): another ChatGPT login for Codex, or another OAuth account or organization for Claude, in the same provider home is the owner's own login (beads swarm-nlwn, 2026-12-14). Maintenance refresh and hands-off apply the same rule (swarm-l9b3). A changed API key, a move between subscription and API-key billing, a different provider home, credential route or system policy still refuses, as does a change in which configuration files apply.
2. **Writer holds follow liveness.** A retained session holds its conversation while its shim or provider process is alive. A missing exit record does not hold a conversation whose recorded processes are gone. Removal keeps its positive proof.
3. **Deadlines fit the work.** Native resume proofs allow for large threads and loaded hosts. Each deadline stays inside the waiting caller's deadline, so a timed-out caller never leaves an unknown successor running.
4. **Identity carries over.** A resumed session keeps its predecessor's name, tag and lineage.
5. **Refusals name the cause.** A resume refusal is logged with the session and reason. It is not presented as a missing directory.

## Current state

| Rule | State |
|---|---|
| 1 | Codex resume and relocation compare configuration presence, not content. Claude resume no longer compares the `settings.json` digest. A `.codex` regular file counts as absent configuration. Credential routing still refuses: both profiles record a digest of the routing keys only (Codex `model_provider`, `model_providers`, base URLs and forced login; Claude routing `env` keys and forced login). Profiles from 1.0.11 lack the digest and resume when the config files are unchanged or the current routing is the default. |
| 2 | A writer without an exit record releases its conversation once its shim is gone (PID and start time), its provider worker and the worker's process group are gone, and any Codex app-server it recorded is gone with its group and no longer answers on the session socket within 0.5 s. An unknown worker identity holds. Identities recorded under another boot id count as gone; records without a boot id rely on PID and start time. The hold checks and the Claude and Codex resume preconditions share this rule. |
| 3 | Codex `thread/resume` allows 60 s inside the 85 s owner wait and the 100 s client wait. Named constants and a unit test keep the order. |
| 4 | The dashboard, `swarm ls` and Pilot show the current attempt of a resumed conversation. A Codex reattachment inherits the name and tag of a stopped ordinary viewer when the thread and native rollout match. |
| 5 | The board opens the relocation prompt only for a relocation or a missing source directory, and otherwise shows `Resume failed: <error>`. The daemon logs `daemon: resume refused for "<source>": <error>`, with the source quoted, for every resume that fails to reserve or start. |

## Stopping and reopening a discussion

After a successful `swarm kill`, press `r` on the stopped row to continue. The daemon waits for the exit record and the original shim process to disappear before acknowledging termination. If it cannot confirm shutdown within six seconds, it reports an unknown outcome. Shared-native Hermes cancellation retains its separate native completion rules.

A branch switch or detached HEAD in a Swarm worktree is acceptable on resume when the physical checkout, Git registration, repository and ownership marker still match. Swarm leaves the current branch and local changes in place. Launch and deletion keep their own checks.

Codex subagent starts do not switch the viewer's primary thread. An older, token-only change marker is recoverable for a previously resumed viewer when its reservation, observation and native history agree on the original thread and rollout. A recorded primary switch or conflicting evidence still requires selecting the intended conversation. Without a saved observation, an existing reservation must pin the exact rollout, including its header, and there must be no change marker.

The supervisor groups explicit resume links within a provider and endpoint. It also reconstructs older Codex imports from matching native history. Names and directories alone never group rows. Live writers remain visible. An unsuccessful launch leaves the clean source available. The raw list and exact session IDs retain prior attempts for history, worktree ownership and diagnostics. Deleting the newest attempt can reveal its predecessor.

## Compatible live-switch activation and upgrade carry

`swarm upgrade --activate` uses the cold exclusive switch when no writers run. When a compatible supervisor and pinned shims are running, `--activate` runs compatible forward live-switch activation ([production contract](../production/continuity.md)): it verifies the offline signed proof bundle and `forward_adoption_sources` authorization, acquires `carry.lock` -> `admin.lock` -> `admission.lock`, quiesces and retires only the old supervisor, marks `effects/<target>` before switching `current`, and starts the target supervisor with a private one-use grant so every live shim keeps its PTY, process identity, and provider conversation without restarting. Unattached boards reconnect automatically. Missing forward authorization or an active blocker (attached client, Discord connector, schedule bridge, `pilot`, `watch`, or an earlier borrowed generation) returns `deferred-live-switch` with exit 2 and never falls through to stopping a session. Re-running `swarm upgrade --activate` completes an interrupted live switch idempotently.

`swarm upgrade --activate --carry` and `--unattended --carry` explicitly stop, switch, and reopen running sessions. They first record a manifest, `carry.json` in the installation root, with each session's agent, name, tag, directory, environment, size, conversation, manager flag and whether it started the upgrade. A detached worker, `swarm upgrade carry`, then does the rest. It runs in its own session and, under a systemd user manager, its own `systemd-run --user --scope`, so the end of the calling shell, session or unit does not stop it or the daemon it starts. `--rollback` always requires exclusive cold custody.

Before anything stops, a `pilot` or `watch` client holding the installation lease refuses the carry, as do a board or the connector on macOS, where the carry cannot close them. Inside a systemd unit the worker must get its own scope. The worker records and stops this installation's Discord connector unit, waits up to five minutes for every non-idle turn (not for sessions that never ran one), adds sessions launched meanwhile and stops them all, the caller last. It closes open boards, stops the daemon and switches the release. Writer markers whose process is gone, or whose PID names a newer process, are removed under the exclusive lease. The worker starts the daemon from the installation launcher with the saved daemon environment and restarts the connector. Each session reopens with `resume_from`, which keeps name, tag and lineage. A refused Claude or Codex resume falls back to external resume by conversation id, then to a fresh launch, each in the recorded directory with the recorded name and tag. A conversation without a transcript reopens fresh directly. The carry never relocates: if the recorded directory is gone the agent fails with `directory missing: <path>` and can be restored once the directory is back. Dispatcher sessions are left to the connector. Sessions stopped mid-turn, and the caller, receive a short note. A failed switch still reopens every session on the active release.

Each step is saved in the manifest. The command prints one line per session (`resumed`, `resumed-external`, `fresh`, `running`, `connector` or `failed` with the reason) and exits non-zero on any failure. `swarm upgrade status` includes the manifest.

`swarm restore` reopens the agents of the latest manifest in the same detached worker. It never stops a session or switches a release: a carry interrupted while stopping is recorded as `interrupted` and only reopened. Each agent reopens from its latest successor. An agent already running from its recorded session, conversation or a successor resumed from it is left alone, so the command is idempotent. A successor the owner stopped or deleted after the carry is `skipped`. `swarm restore --dry-run` prints the manifest time and the action for each agent. Printed manifests never include session environments.

After a crash or reboot the killed successors have no exit record. Rule 2 releases their conversations, so restore resumes them.

`swarm upgrade --unattended` stages and activates only when cold (no live writers). It carries sessions only with `--carry`, for example `ExecStart=.../swarm upgrade --unattended --carry` in the nightly unit. Without `--carry`, run `swarm upgrade --activate` after a nightly stage for live-switch activation (or `swarm upgrade --activate --carry` to explicitly restart sessions).

## Accepted limits

- A session created by 1.0.11 has no routing record. It resumes when the current routing is the vendor default, even if it used a custom provider before. The exposure is toward the vendor's default endpoint, and the account check still applies.
- The carry runs in the release that is active before the switch. The first release with the carry helps only the upgrade that leaves it. The connector is managed only through a systemd user unit that launches this installation; on macOS a running connector or board refuses the carry.
- The 60 s Codex resume proof starts after the app-server has started. It fits inside the 85 s daemon wait only while app-server startup takes less than 25 s.

## Next steps

- **Qualify the first live-adoption release pair.** The outgoing bridge and live-switch machinery ship with `forward_adoption_sources` empty until a signed pair passes the full two-generation qualification witness on macOS and Linux. Service overlap for Discord connectors and schedule bridges follows separately.
- **Follow Claude conversation changes.** A session that ran `/clear`, `/resume` or a compacted continuation is refused as ambiguous. Resume the latest conversation its hooks reported.
- **Keep the dispatcher account stable.** The Claude manager account fingerprint includes the `settings.json` digest, so a settings edit retires a running Claude dispatcher.
- **Admit OpenCode updates.** OpenCode resume requires the exact executable and version.

## Recovering after an unclean stop

Starting with 1.0.14, Swarm records a macOS volume UUID alongside the device and inode when the filesystem supplies it. The shared checkout check and Codex continuity checks can then recognize the same file on the same volume after a reboot renumbers devices. Existing records without this evidence still require the original device number. A changed inode or volume fails verification.

For a stopped Codex conversation that cannot resume from an old record, check the original working directory and use [targeted reattach](../../verification/rust-codex-reattach.md). The optional `--restore-zstd` flag handles a single compressed rollout. A matched predecessor stays on disk and disappears from the dashboard automatically.

If the shim died before recording an exit, deletion checks that the original writer is gone. Swarm retains the entry if it cannot establish shutdown or if the missing exit report is needed to remove a managed checkout. Deleting an ordinary lost entry leaves the provider conversation on disk.
