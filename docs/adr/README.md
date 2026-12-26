# Architecture decisions

The Rust application keeps the supervisor, PTY-owning shim and Discord connector as separate processes. The migration design records ownership of terminal state, provider operations, persistent records and release artifacts. [Rust design](../specifications/rust-migration/rust-design.md) · [Terminal runtime](../specifications/rust-migration/terminal-runtime.md) · [Discord](../specifications/rust-migration/discord.md)

The original numbered ADRs document decisions for the shipped Go system. Use the [pinned decision index](https://github.com/Nathandela/swarm/blob/f26648d69086e329132ac7849954d2f29a895387/docs/adr/README.md) when comparing historical behavior and state.

## Rust-era decisions

| ADR | Title | Status | Date |
|-----|-------|--------|------|
| [039](ADR-039-provider-version-floors.md) | Provider versions are floors, never exact pins | Accepted | 2026-12-14 |
| [040](ADR-040-handoff-lands-in-successor.md) | A handoff lands the board in its successor | Accepted | 2026-12-15 |
| [041](ADR-041-saved-receipt-completes-idle-run.md) | A saved receipt completes an idle scheduled run | Accepted | 2026-12-22 |
| [042](ADR-042-manager-gateway-credentials.md) | A Claude dispatcher may use an enrolled gateway | Accepted | 2026-12-22 |
| [043](ADR-043-scheduled-worktree-cleanup.md) | Finished scheduled worktrees can be removed automatically | Proposed | 2026-12-22 |
