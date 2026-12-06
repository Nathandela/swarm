package main

const migrationGuide = `This is the legacy Go version. Move to the signed Rust release using the guide for your installer.
https://github.com/Nathandela/swarm/blob/v0.29.32/docs/operations/go-to-rust-migration.md
https://github.com/Nathandela/swarm/releases/tag/rust/v1.0.4

1. Run swarm version, swarm doctor --json, and swarm ls --json.
   Run swarm discord status if enrolled. Record where swarm is installed.
   Save the roster, native conversation IDs, pending jobs, and the exact Go
   release. Back up Swarm state, service definitions, and provider history.
2. Let active turns finish. Stop Go's Discord, remote services, schedules, and
   updater. Run swarm kill SESSION_ID for each live session and then stop the
   verified Go daemon. Archive stopped Go state and use fresh state for Rust.
3. For macOS Homebrew, check brew info --cask Nathandela/swarm/swarm-rust.
   Once that cask is available and Go is backed up and stopped, run:
     brew uninstall --cask Nathandela/swarm/swarm
     brew install --cask Nathandela/swarm/swarm-rust
   On Ubuntu or for a manual install, follow the guide's signed archive steps.
   Run command -v swarm and swarm version to confirm Rust 1.0.4 or later.
4. Keep the Go archive. Reopen eligible native conversations in the original
   workspaces and accounts. For a stopped Go-managed Codex conversation, start
   with swarm reattach --cli codex --session UUID --app-server --dry-run.
   Reconnect Discord, then test with a fresh DM. Preserve old receipts and keep
   uncertain jobs held.
`
