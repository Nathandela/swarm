# Documentation Index

- [Rust migration roadmap](specifications/rust-migration/README.md) — parallel-branch design, two pinned Go references, retained workflows, Discord calls, local parity qualification and cutover.

## Implementation and release evidence

[Production program](specifications/production/README.md) · [Implementation and qualification evidence](verification/production.md)

[1.0.15 maintenance checks](verification/rust-1.0.15-maintenance.md) cover dashboard latency, provider state, recovery, scheduling, signed packages and upgrade trials.

[Agent scrollback on attach](verification/rust-codex-scrollback.md) shows the VS Code reproductions, checks across all five CLIs and compatibility with running sessions.

| Work | Reference |
|---|---|
| Active scope, exclusions and milestone definitions | [Migration plan](specifications/rust-migration/README.md) |
| Source-level architecture and verification contract | [Rust design](specifications/rust-migration/rust-design.md) · [Differential qualification](specifications/rust-migration/qualification.md) |
| Latest observed behavior and open release gates | [Native fleet ledger](verification/rust-migration.md) |
| Installed preview builds, signing and checkout isolation | [Local release runbook](operations/rust-preview-release.md) |
| Working agreements and source navigation | [Agent instructions](../AGENTS.md) · [Codebase manifesto](governance/MANIFESTO.md) |

## Operator and contributor guides

| Need | Reference |
|---|---|
| Launch and navigation | [Launch-form verification](verification/rust-launch-form-2026-11-26.md) · [Operator trials](specifications/rust-migration/operator-trials.md) |
| Reopening conversations after a reboot | [Operator guide](operations/session-recovery.md) · [Session continuity](specifications/rust-migration/session-continuity.md) · [Linux verification](verification/rust-session-recovery.md) |
| Sessions across a Go–Rust transition | [Live terminal adoption](verification/rust-live-go-shim.md) · [Stopped-state rollback](verification/rust-stopped-go-state.md) |
| Scheduling and Pilot | [Scheduling](verification/rust-schedules.md) · [Pilot](verification/rust-pilot.md) |
| Diagnostics and cleanup | [Storage qualification](verification/rust-storage-cleanup.md) |
| Personal Discord 1.1.0 | [Commands and recovery](ops/personal-discord.md) · [Reviewed design](specifications/production/personal-discord-1.1.0.md) · [Results and limitations](verification/personal-discord-1.1.0.md) |
| Discord and calls | [Operator notes](ops/discord.md) · [Personal call verification](verification/rust-discord-personal-calls.md) |
| Local test harness | [Two-binary terminal comparisons](../scripts/verification/parity/README.md) |
| Branch scope and source retirement | [Retired surface checks](verification/rust-retirement.md) |
| Architecture decisions and system requirements | [Decision index](adr/README.md) · [Requirements](specifications/system-spec.md) · [Invariants](invariants/system-invariants.md) |

## Go reference

The latest stable comparison uses Go v0.29.31. The reference ledger also identifies the separately pinned Discord-call revision and historical controls. The reference builder checks out exact commits into separate temporary directories. [Current reference checks](specifications/rust-migration/reference-checks.md) · [Go v0.29.31 reference index](https://github.com/Nathandela/swarm/blob/f6b0dfd514b4bf7dd08bef7202530981d984d253/docs/INDEX.md) · [Build the reference executables](../scripts/verification/build_rust_references.py)
