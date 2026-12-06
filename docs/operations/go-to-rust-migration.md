# Move from Go Swarm to Rust Swarm

Rust Swarm 1.0.5 supports a fresh supervisor and explicit native conversation recovery. Use a cold cutover. Back up the Go installation, stop its writers, and start Rust with fresh Swarm state. Native provider history and project files stay in their existing locations.

## 1. Inventory and drain Go

1. Record `swarm version`, every `swarm` and `swarm-remote` on PATH, and the package or installer that owns each executable. Save `swarm doctor --json` and `swarm ls --json` while Go still owns the socket. Record the actual state root and socket, including overrides and any separate Discord supervisor. The usual state root is `${XDG_STATE_HOME:-$HOME/.local/state}/swarm/sessions`.
2. Save each session's Swarm ID, name, tag, provider, native conversation ID if present, original checkout, and provider login identity where available. Also save the installed Go package or its exact release archive, the relevant user-service definitions, and any pending schedules, connector jobs, and delivery receipts. Use an owner-only backup directory such as one created with `umask 077`. Treat saved credentials, configuration, and transcripts as private.
3. Wait for live turns to finish and preserve any pending terminal drafts. Withdraw only the inventoried Go auto-updater, Discord connector, scheduling and remote or relay services. On macOS, inspect the relevant `launchctl` user jobs and archive their definitions after bootout. On Ubuntu, check the relevant `systemctl --user` units and timers and withdraw only those that belong to this installation. Stop any separately launched Swarm processes after checking their executable and identity. Leave an unresolved job held with its original receipts.
4. Close the old board and stop each recorded live session by ID with `swarm kill SESSION_ID`. Verify the roster has no live sessions and the corresponding shims and provider writers are gone. Then stop the verified Go daemon. Check the daemon's recorded PID and birth identity against the running process and its executable before signaling it. Confirm the old daemon lock is free and the socket has no listener. Avoid commands that can start Go again once it has stopped.
5. Move the stopped Go Swarm state to the private archive. Preserve the original path, package receipt, state and service definitions for recovery. Keep native provider homes, worktrees and repositories in place. Record the archive location and confirm the intended Rust state root is new and empty.

## 2. Install and verify Rust

The [final Go release, v0.29.32](https://github.com/Nathandela/swarm/releases/tag/v0.29.32), stays available by explicit tag. The legacy `swarm` Cask stays on Go. Choose the [Rust 1.0.7 release](https://github.com/Nathandela/swarm/releases/tag/rust/v1.0.7) or a newer Rust release for the cutover. Perform this migration in a maintenance window. The Go updater cannot migrate the state or switch runtimes.

- **macOS with Homebrew.** After the drain and backup, replace the Go Cask with the Rust Cask. Use plain uninstall to preserve the archive and user data.

  ```sh
  brew uninstall --cask Nathandela/swarm/swarm
  brew install --cask Nathandela/swarm/swarm-rust
  ```

  Verify that Homebrew owns the new `swarm` link and the bundled media files are present. Cask installations update through Homebrew.
- **Ubuntu or a manually managed installation.** Use the matching signed Rust archive. Asset suffixes are `linux_amd64`, `linux_arm64` and `darwin_all`. Obtain the release verifier and public key independently from the trusted source revision. Download the matching archive, `checksums.txt`, `checksums.txt.sig`, `rust-native-preview.json`, `swarm-rust-install.py` and `swarm-rust-install.md` from that release into `$dist`. Set `$asset` to the archive's filename, for example `swarm-rust_1.0.7_linux_amd64.tar.gz`. Use Python 3.10+ and OpenSSL 3.

  ```sh
  python3 /trusted/swarm/scripts/release-rust.py verify "$dist" "$asset" \
    --public-key /trusted/swarm/packaging/release/swarm-rust-release.pem \
    --prefix "$new_prefix" --managed --check-media
  ```

  The prefix must be new, with an existing owner-controlled private parent. Keep the managed launcher at `$new_prefix/swarm` and make it the only active `swarm` on PATH. Use the existing package manager for separately packaged installations.

Run `swarm version` and confirm it reports Rust 1.0.5 or later. Start the Rust supervisor with `swarm daemon restart` or open the board with `swarm`. Verify `swarm ls --json` answers through the new state root and socket and confirm the old Go daemon and services stay stopped. Review the fresh setup before allowing queued work or a Discord connector to run.

## 3. Reopen sessions and reconnect services

**Codex App Server history.** Confirm the original worker stopped and verify the current Codex account and exact checkout. Use the archived native UUID, which differs from the old Swarm session ID:

```sh
swarm reattach --cli codex --session UUID --app-server --dry-run
swarm reattach --cli codex --session UUID --app-server --take-over
```

Use `--take-over` only after the dry run lists the expected checkout. Record the returned Swarm ID, restore the display name and tag, and verify the original native conversation under Rust. The resumed terminal receives no starter prompt. A Go dispatcher, delegate or handoff reopens as an ordinary terminal with native history and requires separate enrollment for Discord authority. For an empty session without a captured native conversation, open a new blank session in the original checkout.

**Antigravity.** Use the original workspace and verify the current native login. Use an ordinary Rust owner `launch` request with agent `agy`, the original checkout and the native UUID as `launch.options.resume_conversation_id`. Negotiate `external-resume` and omit the prompt. Check that the new session observation records the same `conversation_id` and `native_joined: true`. Keep any session with missing or conflicting evidence in the archive. Provider-specific resume and rollback evidence is indexed in the [migration ledger](../verification/rust-migration.md).

**Discord.** Set up a fresh Rust connector under a new private state directory after the old service is stopped. Use the same bot, owner and intended workspace if retaining the DM. Keep the bot token in an owner-only file and set the approved project-access mode explicitly.

```sh
swarm discord connect --state-dir "$new_discord_state" --mode personal --manager codex \
  --name "$dispatcher_name" --application-id "$app_id" --owner-id "$owner_id" \
  --token-file "$private_token_file" --workdir "$workspace" --project-access "$access"
swarm discord doctor --state-dir "$new_discord_state"
swarm discord connect --state-dir "$new_discord_state" --project-access "$access" --install
swarm discord status --state-dir "$new_discord_state"
```

After status reports connected, ask the owner to send one new DM. Verify that Rust accepted it and Discord acknowledged one final reply. Fresh enrollment starts after the latest existing DM. Preserve the old manager, queue and receipts in the archive and keep uncertain deliveries held.

On macOS, approvals on volumes with a UUID survive device renumbering after a reboot. The connector upgrades an existing approval at startup when it can still verify the workspace. If `swarm discord doctor` reports an unverifiable approval, confirm the original workspace, stop the connector, then run `swarm discord connect --state-dir "$existing_discord_state" --project-access vm --install` with the same state directory. This renews the approval and keeps the existing manager and delivery receipts. A rollback to an older Swarm version may require renewing the approval with that version.

**Schedules.** Re-create intended schedules after reconciling their last run and pending effects. Verify that Rust is the sole timer and connector owner.

## Rollback and Go-only features

Keep the archived Go package, state and service definitions through verification. For rollback, stop Rust writers and services before restoring the exact Go package and state to their original locations. Confirm the Go command and supervisor before restarting old user services. Once Rust has admitted provider work or published external effects, preserve both sets of records and reconcile them before restoring a writer. Replaying a turn or restoring files cannot undo a Discord post.

The Go-only phone apps, pairing and relay transport, standalone voice controls, and Swarm-managed provider account switching remain in the legacy Go code and release assets. Rust uses the installed provider's native login. Retire old remote credentials or hosted relay deployments as a separate authorized operation.
