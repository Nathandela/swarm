# ADR-041: A saved receipt completes an idle scheduled run

- Status: Accepted
- Date: 2026-12-22
- Decider: owner

## Context

A scheduled run needed two things to complete: the worker's authenticated receipt, and a closing chat message that repeated the receipt's summary. If the message never matched, the run moved to `needs-input` after five minutes and kept its reservation. With overlap disabled, every later run of that job was then blocked.

Two ordinary cases never match:

- Claude resumes by itself when a background command finishes. That is a new prompt, so its closing message does not belong to the opening prompt. The shim keeps the earlier progress message as the opening reply.
- The worker records its receipt and closes in its own words.

On one installation this blocked a nightly job for four nights, although its work was finished and merged.

## Decision

- A saved receipt completes the run when the closing message matches it, as before, or when the worker is verifiably idle.
- The idle proof is the one that already authorizes stopping a completed worker. The supervisor asks for it with a `schedule_idle` request, which runs those checks and changes nothing.
- The proof is refused for a worker that is exiting or being stopped, an active turn, a pending permission or question, input typed into the terminal, an attached controller, an unresolved send, a changed conversation or another attempt. The run then waits as before.
- Runs already in `needs-input` or `attention` with a receipt use the same rule, so they recover without a migration.
- A completed recurring worker is stopped once idle even if it has reached its provider usage limit. Otherwise it would hold the job forever.
- The opening reply is still taken only from the opening prompt. Later turns are never read as completion.

## Consequences

- Idle without a receipt is not completion, and a worker that exits without a matching message is still `incomplete`.
- A run with a receipt reaches `needs-input` only while its worker is not provably idle.
- The closing message no longer has to contain the summary, so the receipt is the authoritative result.
- The proof is a moment, not a lock. A turn can start before the completion is saved, exactly as it can just after. The saved receipt already reports the work as done, and stopping checks again, so the job stays reserved until the worker is idle and has exited.
- Typing in the worker's terminal turns off idle completion and automatic stopping, because unsent input cannot be ruled out. The `needs-input` text says so and asks for the worker to be stopped, which records the run as `incomplete`, keeps the receipt and releases the job.
- A worker started by an older Swarm refuses the new request. Its run keeps the previous behavior until that worker stops.
- Evidence: [saved receipt completes idle run](../verification/saved-receipt-completes-idle-run.md).
