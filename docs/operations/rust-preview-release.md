# Rust release runbook

Publish the final legacy Go package before marking the versioned Rust release as GitHub Latest. Keep the existing `swarm` Homebrew Cask on Go for legacy upgrades. Publish the verified Rust Cask as `swarm-rust` in the same tap. The two packages share a command name and use an explicit uninstall/install cutover.

Use a namespaced version tag such as `rust/v1.0.9` for Rust. Bare numeric `v*` tags belong to Go and trigger the Go release workflow on the legacy branch. Inspect the exact release commit and current default branch before pushing tags. [Go-to-Rust migration](go-to-rust-migration.md)

Managed installations with delegated signing fetch the fixed `rust-native-preview-v2` release. Mirror the same signed Rust assets and installer files there as a prerelease outside GitHub Latest. When refreshing the mirror, upload the new versioned archives before replacing signed metadata and publish the new `checksums.txt` last. A client that sees mismatched signatures or assets refuses staging. Upload the versioned Rust release's assets to a draft, verify the downloaded artifacts, and publish the complete release. Bind the public Rust Cask to the released Darwin archive's exact SHA-256. The checked-in Cask is the 1.0.0 installation fixture.

[Rust 1.0.0 release candidate checks and opt-in publication route](../verification/rust-v1-release.md)

## Freeze and build

Use a clean, exact source commit, Cargo's locked dependency graph, and the compiler build pinned by `scripts/release-rust.py`. A detached worktree keeps that commit fixed while other work advances the branch. The builder rechecks the source before packaging. Have Python 3.11+, the Xcode command line tools with a Darwin SDK, both Darwin Rust targets, and both Linux musl Rust targets and their C compilers/linkers available. Record `rustc --version --verbose`, `xcodebuild -version` or the Command Line Tools and Apple Clang versions, `xcrun --show-sdk-version`, the linker versions, operating system versions, and the dependency/license review in the release evidence. Fetch Cargo dependencies before the frozen build.

Obtain the four official Node 24.17.0 archives for Darwin and Linux arm64 and x64 as `.tar.xz` files. Verify their upstream signed checksum list in the Node release channel independently. The builder compares each archive to the pinned digest. The extracted Node and its license ship with each target's lock-resolved npm dependencies. npm installation takes place in scratch with lifecycle scripts and binary links disabled. The application embeds the resulting media digests. The Linux application is built for musl, while the bundled Node and DAVE addon require a glibc-based system.

Obtain the [DAVE 0.2.0 source archive](https://codeload.github.com/Snazzah/davey/tar.gz/72d1c6d081f4993d618806990f1d3a1f6f53ed67)
as a separate build input. Its SHA-256 is pinned by the builder. Unpack a scratch copy and run
`cargo fetch --locked --manifest-path /path/to/davey-source/Cargo.toml` before the frozen build.
The builder includes notices for each locked Swarm and DAVE dependency, the upstream DAVE MIT license,
the locked DAVE source revision and Cargo lock, and the installed Rust standard-library notices.
Published npm assets retain their accompanying notices. The DAVE producer's exact compiler and
enabled-feature attestation still needs separate upstream evidence.

Run these gates locally. If your system OpenSSL lacks Ed25519 support, set `SWARM_OPENSSL` to the absolute path to OpenSSL 3 before running the Python tests.

```sh
python3 scripts/verification/test_release_rust.py
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
python3 scripts/release-rust.py build \
  --source "$(git rev-parse HEAD)" --version 1.0.9 \
  --node-archives /path/to/verified/node-archives \
  --davey-source /path/to/davey-source.tar.gz \
  --target-dir /path/to/scratch/cargo-target --output /path/to/new/artifacts
```

The builder obtains the release card from the compiled CLI. It makes one universal Darwin archive and one for each Linux architecture. The archive contains `swarm`, the release card, member digests, media pins, license and the architecture-specific helper tree. Use the same frozen toolchain, SDK, linker, and dependencies to compare repeat build digests. Inspect each Mach-O slice and ELF binary's minimum OS/kernel, architecture and linked libraries. Run both the terminal and packaged media checks on each target. The published archives require a separate Gatekeeper download trial on macOS. Ad hoc Mach-O signatures and Ed25519 archive signatures provide different guarantees.

## Sign and verify

Signing and verification use Python 3.10+ and OpenSSL 3 with Ed25519 support. Set `SWARM_OPENSSL` to its absolute path if your system's default command lacks it. Transfer the artifact set to your offline signing environment. Verify its hashes and compare them to the recorded build evidence before signing:

```sh
python3 scripts/release-rust.py sign /path/to/artifacts --private-key /offline/release-ed25519.pem
```

The signing command reads a PEM Ed25519 private key and writes the legacy wire format, base64 of the raw signature over `checksums.txt`. Use the trusted verifier from your independently authenticated source checkout and obtain the public key from a trusted channel. A verifier downloaded beside an archive cannot authenticate itself.

```sh
python3 scripts/release-rust.py verify /path/to/artifacts swarm-rust_1.0.9_darwin_all.tar.gz \
  --public-key /trusted/release-ed25519-public.pem
```

On each target, repeat verification with `--prefix /path/to/new/preview --check-media` to install the matching archive and run its codec, cipher and DAVE checks through the packaged executable's helper resolver. The destination parent must exist and the prefix must be new. Use a private parent owned by your test user. Linux asset suffixes are `linux_amd64` and `linux_arm64`. Use the installed `/path/to/new/preview/swarm` explicitly and a fresh isolated home and daemon state directory for testing. The installed application can run terminal workflows without loading Node. A call with no configured helper path uses the installed architecture-specific bundle. A configured absolute external helper path continues to select the explicit helper.

### Authorize release signers

Keep the existing pinned release key as the root. Generate a separate Ed25519 key in a new private directory on each authorized computer. Only send the public PEM to the root operator.

```sh
umask 077
openssl genpkey -algorithm ED25519 -out release-signer.pem
openssl pkey -in release-signer.pem -pubout -out release-signer-public.pem
```

In the offline root signing environment, approve one to eight public keys in a single authorization. Use a future expiry date appropriate for the devices. The authorization expires at the start of that day in UTC.

```sh
python3 scripts/release-rust.py authorize-signers \
  --private-key /offline/release-ed25519.pem \
  --public-key /verified/first-signer-public.pem \
  --public-key /verified/second-signer-public.pem \
  --expires YYYY-MM-DD --output /path/to/new/release-signers.json
```

Any one authorized computer can now run the normal `sign` command with its own private key. Put the root-signed `release-signers.json` alongside `checksums.txt.sig` in both the versioned release and the delegated-signing feed. Include it when transferring a delegated release for offline verification, staging, or fresh installation. Use a delegation-aware verifier and keep passing the original trusted root public key to `verify` or `upgrade install`. The ordinary checksum signature still covers the whole release, and the authorization is separately authenticated by the pinned root.

Renew the authorization before expiry and omit retired signers from the renewed list. A previously signed authorization remains usable until its own expiry. Expiry is enforced during verification, including a new check or stage. It does not invalidate already accepted stages or installed binaries.

### Bridge clients that trust a single signer

Publish the first release containing delegated-signing support with a checksum signature from the original root. Seed `rust-native-preview-v2` with those verified assets before pointing `rust-native-preview` at the same bridge. Confirm that a legacy managed install can stage the bridge from the original feed and that the bridge can check the new feed after activation.

Keep the original feed on that root-signed bridge so clients that missed it can still upgrade. Publish subsequent releases to the new feed and the usual versioned tags. Keep the manifest filename and package compatibility channel `rust-native-preview` unchanged across both feeds. Existing Go-to-Rust handoffs using the legacy bridge should start with a root-signed artifact set.

## Managed Rust updates

Use `verify --prefix /path/to/new/preview --managed` with a native-channel archive for a self-updating Rust installation. The installed updater is native Rust. Python and OpenSSL are only needed for offline packaging and bootstrap installation. The trusted public key is pinned at installation. Keep using `/path/to/new/preview/swarm` as the launcher and in user services. Existing unmanaged copies keep the installer, Brew, dpkg, rpm, Go or Cargo as their owner and are refused by self-update. Use a new private prefix if you explicitly choose a managed install. The previous Python-managed preview uses a separate channel and installation marker. Its administrator cannot switch a native installation, and native staging accepts native release cards only.

```sh
swarm upgrade --json --dist /path/to/local/signed-release
swarm upgrade --stage --dist /path/to/local/signed-release --check-media
swarm upgrade --activate
swarm upgrade status
swarm upgrade --rollback
```

A default check verifies the checksums signature and the checksum-covered `rust-native-preview.json` channel, version and source record. It reads those files from the dedicated Rust feed tag and changes no files. A missing or unpublished Rust feed is an offline result. The feed is independent of GitHub Latest. `--dist` selects a local signed artifact set. Point `SWARM_UPGRADE_DIST` at a previously obtained signed Rust artifact directory to skip the option on repeat runs. Stage verifies the pinned signature, selected archive and members, CLI identity and release ABI, and retains the signed proof bundle outside the release slot for offline activation checks. Stage works with live processes. When no managed writers hold the installation lease, `--activate` runs the cold exclusive route switch. When writers are running, `--activate` only proceeds via compatible live-switch activation (exchanging supervisors while adopting live shims without stopping sessions) if the signed target authorizes the active source in `forward_adoption_sources` and no blocker (such as an attached client, connector, or schedule worker) is active; otherwise it defers with exit 2 without stopping any session. Pass `--activate --carry` (or `--unattended --carry` in a nightly unit) to explicitly stop sessions, switch, restart the daemon outside the caller's process group and systemd unit, and reopen each session with its name, tag and conversation. `swarm restore` finishes an interrupted upgrade carry or reopens eligible same-boot crash survivors. `swarm restore --dry-run` previews that manifest. Use [reboot recovery](session-recovery.md) for a new boot. The outgoing release owns the carry. An older release may create a fresh viewer on refusal, so use cold activation for the first transition to the recovery build. `--rollback` requires exclusive cold custody (including all borrowed generations) and never performs a hot reverse. [Session continuity](../specifications/rust-migration/session-continuity.md#compatible-live-switch-activation-and-upgrade-carry) A single pointer switch installs the app and its matching media, with the prior generation recorded in that same route. An interrupted switch leaves either complete route addressable and is recovered by re-running `swarm upgrade --activate`. `swarm upgrade --unattended` combines stage and safe cold activation for an explicit wrapper; it defers while managed writers are live and neither launches services nor restarts a daemon. An older signed release needs `--allow-downgrade` for manual staging and cold activation.

A potentially effectful command creates a durable generation marker. After that, an older release may only replace the current one when the current signed build explicitly lists the target source in its qualified rollback sources. Session stores, provider data, worktrees and externally published effects remain in place. A killed shim, connector or schedule writer leaves an unfinished identity record. Status shows it. Activation removes records whose process is gone and defers while a recorded writer still runs. The current allowlist is empty pending a tested comparable reader pair, so rollback works before the new generation admits writes. The rollback route holds the abandoned release version until another release is selected. A read-only doctor, version or upgrade check does not mark potential effects.

## Go first hop and rollback

Once you have a trusted Rust bootstrap executable, it can initialize a managed preview from a local signed bundle.

```sh
/path/to/verified/swarm upgrade install \
  --dist /path/to/signed-rust-bundle --public-key /path/to/trusted/public.pem \
  --prefix /path/to/private-parent/new-preview --check-media
```

The parent directory must already exist, be private to the installing user, and have trusted ancestors. The native installer checks the signed channel, archive, media pins and installer files. It checks the staged executable and publishes the complete new prefix in one operation. The JSON receipt identifies the installed launcher and archive digest. Go supervisor and service ownership are evaluated separately before a launcher cutover.

This preview install command refuses any existing prefix, including a package-managed path or symlink. It creates no services, touches no provider or Swarm state, and leaves the old command on PATH. For a disposable preview, stop its own test processes and return to the previous explicit executable and state directory. Leave its directory in place if it contains evidence or test work you want to preserve.

The old Go updater looks for `swarm_<version>_darwin_all.tar.gz`, `swarm_<version>_linux_amd64.tar.gz`, or `swarm_<version>_linux_arm64.tar.gz`. It ignores media files even if presented with a compatible-looking archive. The Rust names intentionally yield no match for the old updater, including single-binary installations. Never alias the assets to the Go filenames. Verify actual stable and preview release metadata before publishing. Keep Brew, dpkg, rpm and Cargo ownership intact. A Rust source build from the frozen commit can be compiled with `cargo build --locked --release --bin swarm` and used from its target directory with separate state. Its default media bundle is absent until built and installed through the release tool. The historical Go source install stays pinned to its old release tag.

### Reopen provider conversations after a Go cutover

Archive the Go roster, native conversation IDs, checkouts, and exit and writer-stop evidence before reopening any sessions. Check each original terminal and provider worker has stopped and that no other Rust supervisor is already running the same conversation. Use the original checkout and compare the current native account with the saved provider identity when Go recorded one. Keep the Go archive available for historical Swarm state and receipts.

Swarm 1.0.2 and later can reopen a Go-managed Codex conversation saved by the App Server. Use its native UUID. Run the dry run first and confirm that it lists the expected checkout.

```sh
swarm reattach --cli codex --session UUID --app-server --dry-run
swarm reattach --cli codex --session UUID --app-server --take-over
```

Record the new Swarm ID and restore the name and tag on the Rust board. Reopened managers, delegates, and handoffs are ordinary terminal sessions with their native conversation history. Keep old Discord bindings and receipts in the archive and leave uncertain jobs held without replay. These recovery launches supply no prompt. If a session has no saved native UUID, create a blank session in its original checkout and restore its label.

For Antigravity, use an ordinary Rust owner `launch` request with agent `agy`, the original checkout, and the native UUID in `launch.options.resume_conversation_id`. Negotiate `external-resume` and use the verified current Antigravity login. Confirm that the new session's `observation.json` records the same `conversation_id` and `native_joined: true` before counting it as recovered.

### Reversible self-managed macOS switch

Use a canonical, owner-private `HOME`, a private `bin` containing the installed Go bridge, a separate private Rust prefix, and the canonical Go `daemon.sock` and `daemon.lock` in its selected state directory. The bridge classifies installation ownership before it writes. The qualified private profile has an empty `~/Library/LaunchAgents` after its inventoried jobs are safely withdrawn. An unrelated plist also holds this profile. Keep unrelated jobs in place and use a separately qualified installer route for a shared login home. A Homebrew Cask launcher must use a separately qualified Cask transaction. The commands below apply to self-managed fixtures.

1. Deliver the Go bridge with the normal signed Go update, keeping the matching `swarm-remote` companion through that update. Inventory the loaded jobs, their mapped executables, the provisioned autostart files, active shims, alternate routes and queued work. Drain the authorized owner and stop and withdraw its exact autostart entries. Save the job registrations for restore. Keep unresolved external work under its original owner until it is safe to transfer.
2. Verify and stage the Rust distribution with the installed bridge, then install that verified stage with the native Rust bootstrap. `stage`, `rust-prefix`, and `bin` below are siblings or otherwise separate canonical private paths inside the same `HOME`.

   ```sh
   export SWARM_DAEMON_STATE="$state"
   export SWARM_DAEMON_SOCK="$state/daemon.sock"
   export SWARM_DAEMON_LOCK="$state/daemon.lock"
   "$bin/swarm" upgrade --prepare-rust --dist "$dist" --stage-dir "$stage" --json
   "$bootstrap" upgrade install --dist "$stage" --public-key "$public_key" \
     --prefix "$rust_prefix" --check-media
   "$bin/swarm" upgrade --activate-rust --dist "$stage" --rust-prefix "$rust_prefix" --json
   "$bin/swarm" version
   ```

3. Verify the public launcher targets the signed prefix. Start the Rust owner through that launcher. Verify its mapped executable, canonical state and daemon lock. The stopped Go compatibility scope admits the qualified local session lifecycle and schedule catalog reads. It defers timer dispatch and Discord writes during the reversible rehearsal.
4. On an interrupted activation, repeat `upgrade --activate-rust` with the identical signed distribution and prefix if the public command is Go. If the public command already selects Rust, run the same `upgrade --activate-rust` arguments from the recorded `.swarm-go-rollback` executable to confirm the committed route. The journal protects both routes. Keep the parked executable and companion in place through the entire rollback period.
5. To reverse after Rust admitted writes, drain the Rust daemon and shims, then seal the Go-compatible exported state before restoring the Go command. If the seal or rollback refuses, keep both binaries and the state available for reconciliation. Restore exact Go autostart entries only after the normal command and daemon owner both report Go. If an interrupted reversal has already returned the Go executable to the public path, retry `upgrade --rollback-rust` through that public Go command. The pending journal still fences normal writes.

   ```sh
   "$bin/swarm" upgrade seal-go-rollback
   "$bin/.swarm-go-rollback" upgrade --rollback-rust --json
   "$bin/swarm" version
   ```

See the [Mac cutover evidence and installed-owner prerequisites](../verification/rust-mac-cutover.md) for the host-side checks and qualified scope.

Promotion requires actual cask and package-owner transition rehearsals, service/writer custody and state rollback proof, a native PTY smoke on each architecture, an encrypted call using shipped bytes, and a Gatekeeper trial. Run them on disposable hosts as specified in the transition plan. A draft can be uploaded manually after qualification. Compare downloaded draft bytes, run the opt-in canary, and use the exact verified bytes for promotion and public redownload verification. The local tool does not publish releases or manage services.
