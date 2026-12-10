# Session continuity across versions

Swarm is a light organiser. A stopped session must reopen after a Swarm release, a provider CLI update or an ordinary configuration edit, as it did on the Go system after [ADR-032](https://github.com/Nathandela/swarm/blob/f26648d69086e329132ac7849954d2f29a895387/docs/adr/ADR-032-light-organiser-drift-and-liveness.md). The Rust port reintroduced the four patterns that ADR removed. This note records the evidence, the rules the Rust implementation follows and the remaining work.

## Evidence

On 2026-12-09 the 1.0.9 to 1.0.11 switch stopped every session and relaunched it by script. Nine Codex resumes failed with `Codex native resume proof timed out`. Four failed with `Not a directory (os error 20)` and seven with `Claude background conversation is not registered`. The owner then restored names and tags over the raw daemon socket. On 2026-12-10 Codex rewrote `~/.codex/config.toml` at 07:37 with a new inode. Two Codex sessions killed at 07:39 could no longer resume from the board: `Codex native origin or authority changed`, shown as a relocation prompt. A helper agent recovered both through `swarm reattach --take-over`, which created new sessions without their name, tag or lineage.

Transcript reviews of Claude and Codex sessions found the same manual remedies after each switch: relaunch scripts, raw `rename` and `set_tag` requests, retries for timeouts, `chmod` on settings and edits of dispatcher state. The Go system restarted its daemon without stopping sessions, so these failures were rare there.

## Rules

1. **Configuration drift is accepted and logged.** A resume computes the current provider profile with the same admission checks as a fresh launch. Content or inode changes of provider-owned files (`config.toml`, `settings.json`) do not refuse. A different provider home, account, credential route or system policy still refuses, as does a change in which configuration files apply.
2. **Writer holds follow liveness.** A retained session holds its conversation while its shim or provider process is alive. A missing exit record does not hold a conversation whose recorded processes are gone. Removal keeps its positive proof.
3. **Deadlines fit the work.** Native resume proofs allow for large threads and loaded hosts. Each deadline stays inside the waiting caller's deadline, so a timed-out caller never leaves an unknown successor running.
4. **Identity carries over.** A resumed session keeps its predecessor's name, tag and lineage.
5. **Refusals name the cause.** A resume refusal is logged with the session and reason. It is not presented as a missing directory.

## Current state

| Rule | State |
|---|---|
| 1 | Codex resume and relocation compare configuration presence, not content. Claude resume no longer compares the `settings.json` digest. A `.codex` regular file counts as absent configuration. Credential routing still refuses: both profiles record a digest of the routing keys only (Codex `model_provider`, `model_providers`, base URLs and forced login; Claude routing `env` keys and forced login). Profiles from 1.0.11 lack the digest and resume when the config files are unchanged or the current routing is the default. |
| 2 | Open. A shim killed without cleanup leaves no exit record, and its conversation stays held. A Codex app-server can outlive its shim, so the check must cover it. |
| 3 | Codex `thread/resume` allows 60 s inside the 85 s owner wait and the 100 s client wait. Named constants and a unit test keep the order. |
| 4 | `resume_from` carries the name, tag and lineage. `swarm reattach` and raw relaunches with `resume_conversation_id` still create unrelated sessions. |
| 5 | The board opens the relocation prompt only for a relocation or a missing source directory, and otherwise shows `Resume failed: <error>`. The daemon logs `daemon: resume refused for "<source>": <error>`, with the source quoted, for every resume that fails to reserve or start. |

## Accepted limits

- A session created by 1.0.11 has no routing record. It resumes when the current routing is the vendor default, even if it used a custom provider before. The exposure is toward the vendor's default endpoint, and the account check still applies.
- The 60 s Codex resume proof starts after the app-server has started. It fits inside the 85 s daemon wait only while app-server startup takes less than 25 s.

## Next steps

- **Carry sessions through an upgrade.** Activation stops every writer, and nothing relaunches the sessions afterwards. Record the running roster before activation, stop it gracefully, then reopen each session with `resume_from` under the new release, retrying transient failures. Report every session that could not reopen. Adopting live shims of the same shim wire, protocol and state ABI would avoid the stop entirely. It needs its own qualification.
- **Reap dead `inflight` markers.** A writer killed without cleanup leaves a marker that defers every later activation.
- **Follow Claude conversation changes.** A session that ran `/clear`, `/resume` or a compacted continuation is refused as ambiguous. Resume the latest conversation its hooks reported.
- **Keep the dispatcher account stable.** The Claude manager account fingerprint includes the `settings.json` digest, so a settings edit retires a running Claude dispatcher.
- **Admit OpenCode updates.** OpenCode resume requires the exact executable and version.
