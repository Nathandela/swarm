# ADR-040: A handoff lands the board in its successor

- Status: Accepted
- Date: 2026-12-15
- Decider: owner

## Context

The board offers two handoff methods (`h`). Hands-off launches the successor itself and attaches to it, as every board launch does. Supervised sends the source an instruction. The source writes its context and runs `swarm handoff`, so the successor starts later, from another process. The board stayed on the roster, so the owner never landed in the new agent. Supervised is the default for an idle source, so this was the common path. The Go board (`handoffDoneMsg`) had the same gap.

Attaching to the successor also exposed a race. The roster lists a session as soon as it is reserved, before its shim socket exists. An early attach then failed with `No such file or directory`.

## Decision

- After a supervised handoff instruction is accepted, the board follows the source. The first new row with `spawned_from` equal to the source and `spawn_intent=handoff` is selected and attached, unless a form or menu is open.
- Attaching to another session cancels the follow. Existing children and delegated workers are never followed.
- The supervisor's attach waits up to 10 seconds for a session that is still starting, instead of failing on its missing shim socket. A session that is not starting still fails at once.

## Consequences

- Both methods now end in the successor. With supervised, the board waits on the roster until the source launches the successor; the notice says so.
- If the source never runs `swarm handoff`, the board keeps the follow until the owner attaches elsewhere. Nothing else changes.
- Attaching to a freshly spawned row by hand no longer fails while its shim is starting.
- Evidence: [handoff lands in successor](../verification/handoff-lands-in-successor.md).
