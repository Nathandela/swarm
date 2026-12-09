# Provider version floors

Claude Code and agy native gates admit their qualified floor and every later `x.y.z` release, as Codex already did (`manager_version` admits Codex 0.167 onward). Exact pins refused every provider update until a Swarm release caught up. On 2026-12-09 that left the office dispatcher unable to move to Claude Code 2.1.340 while its Codex account was exhausted.

| Gate | Before | Now |
|---|---|---|
| Claude native input and manager (`claude_input::qualified`) | 2.1.329, plus 2.1.332 on Linux x86-64 | 2.1.329 onward |
| Claude scheduled jobs (`claude::scheduled`) | same | 2.1.329 onward |
| agy native input (`agy_input::qualified`) | 1.4.0, 1.4.5, 1.4.7 | 1.4.0 onward |

`providers::at_least` refuses malformed, prerelease and four-part versions, as the existing version parsers do.

The Codex Context Guard keeps its exact 0.151.0 automatic action. With the floor applied, the Context Guard fixture against installed Codex 0.172.0 never saw the native compaction confirmed (`parity_codex.py --native --loopback-model --context-guard-check`). That action stays version-specific until a newer release is characterized. The Go-migration readers under `supervisor/stopped_go` describe the historical releases they import, not launch gates.

## Rate-limited Claude turns

Claude Code ends a rate-limited turn with the `StopFailure` hook (`"error":"rate_limit"`), not `Stop`. Swarm did not subscribe to it, so such a session stayed `active` indefinitely. Swarm now subscribes, ends the turn and reports `Failure` in the status until the next prompt. A loopback API answering 429 produced this event on 2.1.329, 2.1.332 and 2.1.340.

## Evidence (Linux x86-64, 2026-12-09)

Synthetic inference only, in the native provider sandbox (`provider_native_linux.sh`):

| Witness | Claude 2.1.332 | Claude 2.1.340 |
|---|---|---|
| `rust_claude_worker_input.py` | — | passed |
| `rust_claude_manager.py --vm` | — | passed |
| `rust_claude_manager.py --park`, `--enrolled` (2 runs each) | failed 4/4 | failed 4/4 |

The park and enrolled failures are identical on the qualified 2.1.332: the model received no MCP tools in the non-VM manager scope. That is tracked separately and is not a version regression. Installed agy 1.5.26 fails the ACP schedule and board handoff witnesses. Those paths were already admitted by agy's existing ACP floor, so the failure predates this change and is tracked separately.
