# ADR-039: Provider versions are floors, never exact pins

- Status: Accepted
- Date: 2026-12-14
- Decider: owner

## Context

Provider CLIs (Claude Code, Codex, agy, OpenCode, Hermes) update themselves often, and users update them outside Swarm's release cycle. An exact version pin refuses every newer release until a Swarm release catches up. On 2026-12-09, exact pins left the office dispatcher unable to move to Claude Code 2.1.340 (see [provider version floors](../verification/provider-version-floors.md)). On 2026-12-14, the `codex_relocation.py` witness asserted `codex-cli 0.172.0` exactly, so it could not qualify the installed Codex 0.177.3.

## Decision

Every provider version check, whether a production launch gate or a verification witness, admits a qualified floor and every later release: `version >= floor`. An exact pin (`version == x.y.z`) is not used.

- A floor is the oldest release that has been qualified. Raising it needs evidence under `docs/verification/`.
- Production gates use `providers::at_least`, which refuses malformed, prerelease and four-part versions.
- Witnesses compare parsed version tuples against a `MINIMUM_*` constant and report the version they ran.
- A behavior known to differ in one release is handled by refusing that release explicitly, recording why, while keeping the floor for the rest.

## Consequences

- A provider update no longer strands sessions or blocks qualification. The risk moves to an unqualified newer release behaving differently, which the witnesses are there to catch.
- Remaining exact pins violate this ADR and are tracked for migration (beads swarm-8f0g): the Codex Context Guard automatic action (`codex_context_guard.rs`, `0.151.0`), and the witnesses `live_go_codex.py` and `stopped_go_codex_resume.py` (`0.172.0`). Readers of historical Go records under `supervisor/stopped_go` describe what those releases wrote. They are not launch gates and are out of scope.
- `codex_relocation.py` follows this ADR: its floor is Codex 0.172.0, and it passed with 0.172.0 and 0.177.3.
