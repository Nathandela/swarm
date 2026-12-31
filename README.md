# Swarm

<p align="center">
  <img src="docs/assets/swarm-hero-flightwritten.png" alt="Swarm terminal session dashboard project artwork" width="960">
</p>

Swarm keeps coding-agent sessions running when you close your terminal. Its keyboard-driven board groups sessions by whether they need input, are working, are ready for review, or have finished. Each worker has its own PTY. Reopening the board or restarting the supervisor reconnects you to that worker.

## Install

**macOS**

```sh
brew install --cask Nathandela/swarm/swarm-rust
swarm version
```

**Linux** · Install the signed archive for your architecture. [Installation and verification](docs/install.md) · [Rust releases](https://github.com/Nathandela/swarm/releases/latest)

**Coming from Go?** Read the [Go-to-Rust migration guide](docs/operations/go-to-rust-migration.md) before switching. The Go implementation and its final release are preserved on [legacy/go](https://github.com/Nathandela/swarm/tree/legacy/go) and [v0.29.32](https://github.com/Nathandela/swarm/releases/tag/v0.29.32).

## Use Swarm

Run `swarm` to open the board. Press `n` to choose an installed provider and working directory, then press Enter. Swarm attaches to the worker. Closing the board leaves the supervisor and workers running. Use `swarm ls --json` from the same home and state directory to list them.

For a stopped session press `r`. The Rust recovery candidate also has `R` to review interrupted sessions after a Linux reboot. [Session recovery guide](docs/operations/session-recovery.md)

Swarm supports Claude Code, Codex, agy, Hermes Agent and OpenCode. Each provider has its own native controls and version requirements. [Provider workflows](docs/specifications/rust-migration/workflows.md) · [Terminal qualification](docs/verification/rust-migration.md)

With [personal Discord controls](docs/ops/personal-discord.md) enabled, use `/swarm status` or `/swarm queue` in your bot DM while the manager is busy. With current VM authorization, `/swarm spawn` starts a separate CLI session. Private voice for Codex and Claude Code is experimental. [Upgrade limits](docs/ops/personal-discord.md#upgrading-an-older-installation) · [Verification results](docs/verification/personal-discord-1.1.0.md)

### Optional Claude profiles

**default** launches Claude with its usual settings. To add a choice, place a private file such as `work.toml` in `~/.config/swarm/profiles/claude/` and set its permissions to `0600`. The **Profile** field appears when the directory contains additional profiles. Use the arrow keys to choose one, or run `swarm spawn --cli claude --profile work --prompt "Review the changes"`.

The session list shows a named profile as a badge such as `[work]` beside the agent, or before the session name in compact terminals. Default sessions have no badge.

Each named profile supplies settings for the Claude child process only. For example, `work.toml` can contain

```toml
[claude]
base_url = "https://api.example.com"
auth_token_file = "/home/me/.config/example/token"
```

Use HTTPS for a remote gateway or HTTP for a loopback server. Use an absolute path to a private token file (mode `0600`). Alternatively, the profile can contain only `config = { path = "/absolute/path/client.toml", sha256 = "<file digest>" }` pointing to a private file with the same Claude section.

Swarm sets `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN` on the Claude child. The name and a digest identify the selection in Swarm. A named profile uses its own token and needs no separate Claude login. It still uses your normal Claude history directory. Conflicting credential routes, unverified project settings and active hooks or plugins can prevent a named launch.

**Resume and Claude-to-Claude handoff keep the named profile.** Keep the original profile, referenced configuration and token available. After a change, Swarm holds the conversation for [repair](docs/operations/session-recovery.md#common-repairs). A fresh session can use the new credential. Discord managers, schedules and other providers keep their own settings.

## Working on Swarm

| Area | Where to start |
|---|---|
| Terminal board, CLI, per-user supervisor and PTY shims | [Rust application](crates/swarm/src) · [runtime contracts](docs/specifications/rust-migration/terminal-runtime.md) |
| Native agent drivers and managed sessions | [Provider code](crates/swarm/src/providers) · [qualification ledger](docs/verification/rust-migration.md) |
| Schedules, worktrees, Pilot and unattended daemon restart | [Workflows](docs/specifications/rust-migration/workflows.md) · [scheduling evidence](docs/verification/rust-schedules.md) · [Pilot](docs/verification/rust-pilot.md) |
| Discord messages, worker mail and calls | [Connector](crates/swarm/src/discord) · [pinned Discord media helper](services/discord-voice) · [call qualification](docs/verification/rust-discord-personal-calls.md) |
| State migration and rollback trials | [Stopped sessions](docs/verification/rust-stopped-go-state.md) · [live Go shim adoption](docs/verification/rust-live-go-shim.md) |
| Storage inspection and cleanup | [Cleanup and retention evidence](docs/verification/rust-storage-cleanup.md) |
| Local signing and release rehearsal | [Rust release runbook](docs/operations/rust-preview-release.md) |

Run the development gates locally.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

The migration also uses independent Go and Rust executables, separate private state roots, native macOS and Linux, and real PTYs. The release ledger records the exact scenarios, provider versions, observed results and open gates. [Reproducible comparison harness](scripts/verification/parity/README.md) · [Migration plan](docs/specifications/rust-migration/README.md) · [Release evidence](docs/verification/rust-migration.md)


For a comparison build, `python3 scripts/verification/build_rust_references.py /tmp/swarm-go-oracles` builds both pinned Go executables in separate checkouts and writes their identities to a new output directory. The Rust build uses its vendored provider scripts and templates under [crate assets](crates/swarm/assets). The Go product, phone apps, remote service deployment and managed account switching can be inspected on [legacy/go](https://github.com/Nathandela/swarm/tree/legacy/go).
