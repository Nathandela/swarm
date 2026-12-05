# macOS Go-to-Rust cutover

Rehearsed on Darwin arm64 on December 5, 2026, starting from Go bridge `6f7730a8` and Rust `03d5c404`. The self-managed fixtures used owner-private directories, the public launcher in each fixture, the regular updater and daemon, and distinct launchd labels. The Mac's existing Homebrew Cask installation, projects and Discord dispatcher were observed read-only.

## Disposable installation gates

| Gate | Result and evidence |
| --- | --- |
| Installed launcher and recovery | The normal Go updater moved from `0.29.31` to test-signed bridge `0.29.32`, which authenticated the Rust archive, staged it and atomically switched the installed launcher. `swarm version` reported `swarm 0.1.0 (Rust)`. A test-only build sent itself SIGKILL before the atomic swap in one run and just after the swap and directory sync in a second run. Recovery completed or confirmed the switch from the correct launcher for each phase. Repeating activation returned the same result. Rollback restored the exact Go launcher inode, the companion and a usable Go daemon. The parked Go and subsequently inactive Rust launchers each refused writer admission. |
| Native service ownership and queue | A real launchd fixture made both busy-writer and dormant-autostart cutovers refuse. After the fixture withdrew the three old labels and parked the Go companion, the native Rust daemon acquired the original state and owner socket. It read the stopped session and pending schedule occurrence. Rollback restored the Go pair and exact job definitions, and two retries of the same queued operation produced one attempt, one native ACP prompt and one terminal receipt. The roster bytes and Bbolt file digest matched across ownership changes. Rust schedule dispatch and Discord service writes remain deferred in the reversible profile. |
| Native Claude continuation | The same public launcher opened signed Go `0.29.31`, Rust, restored Go bridge `0.29.32` and Rust again. Claude Code `2.1.329` made four native turns through the running owners. After the second activation, the request carried all four prompts, and the fourth reply appended to the original native conversation and transcript inode. The three custody receipts and retained lineage were verified. Missing, conflicting and altered receipts refused admission. |

The active launcher and launchd proofs used Rust `cd579edc` with signed universal Darwin archive SHA-256 `509db9033413b1b45c1d58d3eabd0019b1140d9d627bd6adf544e19eca69f530`. The installed Claude proof used Rust `0d239210` with signed universal Darwin archive SHA-256 `bcdf11fcafedbbd4fd910cf0c68b037a5fdb62e2238a3ab5196cf00e444e34f4`. Both used the Go bridge runtime built from `da9bc1b8` and the same disposable public key SHA-256 `e1afb6dfee8db718816a7334996f235e1b89b6651abae813ad6ed1a84d495411`. The fault-injection witness used a separate Go build overlay. The archived Mach-O was ad hoc OS signed. The Rust test feed contained placeholder Linux archive entries. Runtime evidence here is Darwin arm64. Claude inference and the scheduled ACP worker were confined to disposable fixtures and loopback. Claude custody was qualified with a saved fixture API key. Ambient OAuth remains held on the [credential-to-conversation proof](rust-stopped-go-state.md#native-oauth-evidence-and-the-remaining-writer-fence). No real inference credentials or Discord publication were involved.

| Witness receipt | SHA-256 |
| --- | --- |
| Normal installed upgrade and rollback | `ea1003e892dd852c7efa728053967db6934fcfbd098177a370ada41f90ad526d` |
| SIGKILL before exchange, retry and reversal | `1aafae1e4a5762a21c0cdf38afc9e414bd9cdd94d1293a86e92ab3de59afcb92` |
| SIGKILL after exchange and directory sync, retry and reversal | `475ccd267833d663121cff37d3f0dbd75429237cef651ef6f4b2f60721502406` |
| Real launchd and queued work | `9f4f1532f8fdc440c1ff790a5b99b7236bd47655754c65f81d35ca94b978ed7b` |
| Four native turns after repeated activation | `7eaac7dc8041dbd875bc40f212100625302049639cc4852899ab43a7d44e0363` |
| Redacted transcript and custody witness | `4dfb2d70db60f1b293f5a224f7875931d188c1875f46f526cf56e65c35fe4fc0` |

Reproduce the route with the [Go updater witness](https://github.com/Nathandela/swarm/blob/454ecc297c1ac9ae491fb125e0dadc3e887b226a/scripts/verification/darwin_rust_active_cutover.py), the [launchd and queue runbook](rust-mac-launchd-cutover.md) and the [installed Claude witness](../../scripts/verification/stopped_go_claude_resume.py). Each takes the signed fixture bundle, matching fixture trust inputs, and native executables as arguments. The installed checks used the exact archive member selected by the public command.

## Full fixture distribution before review hardening

The first complete fixture freeze was Go `73992637528ba33c5569cc1949687f6acafa6f6f` and Rust `dcdaa36870b66a9a0046d6e554332c8658586e55`. The rollback and seal ownership review led to the additional hardening below. The Rust freeze preserves read-only diagnostics for an unbound damaged installation while retaining write fencing.

| Artifact | SHA-256 |
| --- | --- |
| Signed Go bridge fixture archive | `ff09b1c5f6aefc3bcbf49f0ffb8b0038d201f319b979669dad27fa711ff0bdc2` |
| Go bridge `swarm` | `f7079a32d87d19620e79bc6322cca1fe95747a8fee04548fb9f3e25b697546a0` |
| Go bridge `swarm-remote` | `a1561d6186dedf230cc047593d29477806401aac11de2014a6deb4c7999155d8` |
| Signed Rust universal Darwin fixture archive | `1ff714bc7be10f0c6e954c2361039a5f5fb56a90941ee85d615686258d77d406` |
| Rust `swarm` extracted from the verified archive | `caefe5733015a51087a68afc341cb1b1e74e5d9b7de7ca97978dbf00f8145a22` |

OpenSSL verified the signed checksum document, and the Rust archive-reader opt-in independently verified the same Darwin archive and 3,570 members against a signed Darwin-only manifest. The archived binary passed strict ad hoc code-signature validation and `swarm version` on arm64 and x86_64 under Rosetta. Full installed rehearsals used native arm64. Rust workspace build, formatting, warnings-denied Clippy, 327 default tests and five Python release verifier tests passed. The workspace selected 26 opt-ins outside its default run. The same archive passed the installed launchd and queue witness (`8b1b38111c55ccfa7f2fb4f0e6a359a45d221a8b4125eccc283b4b1c3b467770`) and the four-turn Claude witness (`0e16009320b6f8bfad60ff2ab2fa727def7412f5913e02ea8c8cdf26c98290ac`).

## Review hardening

Go `454ecc297c1ac9ae491fb125e0dadc3e887b226a` keeps every launcher lease exemption inside cutover dispatch, even when a repeated flag resets a parsed value. It checks the seal before changing the route and preserves a preexisting file at the reserved seal path when the prefix is unbound. Rust `6e25689ea7649b8e4f6de201b5b601bb4c0856aa` verifies the private seal file's exact type and contents before removal and reports exit status 2 when a competing writer holds the lease. The launchd witness reproduced a false status 0 on `dcdaa36` while Rust owned the state, and tests the corrected exit before the stopped-state rollback.

The Darwin x86_64 Go workspace run under Rosetta timed out starting the three agents in `TestSurvival_RealKillNineReconnectsAll`. The same exact test passed on isolated replays against `6f7730a8` and `73992637`. The full daemon package then passed an uncached rerun on the reviewed Go bridge. Beads `agents-tracker-8fp1.11.2.4` tracks the timing failure. Go workspace build, vet and lint passed, including native arm64 build and vet. Targeted Go regression and race checks passed. The installed native arm64 crash fixtures exercise the real launcher exchange in separate disposable homes. The hardened Rust tree passed 328 default workspace tests, formatting, strict Clippy, workspace build, and five release verifier tests. The first broad Go run also reached the legacy skeleton package default timeout. Ninety-five Go packages with tests passed that run. The full skeleton suite passed separately on the reviewed bridge in native Darwin arm64 with a 22-minute package budget. It took 905.828 seconds and finished with 1,278 passing top-level tests and 18 skips. Its JSON event log SHA-256 is `f8247746572ff046c7d52d6963993aeae611975fc92e465a95965efbd90f491d`. An additional broader race run passed the Go CLI and updater packages, while the legacy skeleton package hit its 10-minute timeout in `TestPBNET7_AStalledRendezvousDialDoesNotBurnThePairingSlot`. The scoped race checks on the reviewed writer paths passed on native arm64.

### Audited Darwin artifacts

| Artifact | SHA-256 |
| --- | --- |
| Signed Go bridge fixture archive | `45f6fbf6e7d1c834fcd4951abc82c8b10ab8b424ceec2b2f02941665aaa965fb` |
| Go bridge `swarm` | `13753b35826ae14ee5b00b48c0d36de8277371d1980d9bc71e0eb01b31862de5` |
| Go bridge `swarm-remote` | `f8d66b1c4d1eb3975d6a466faaf9b403702dcbcddbef5223e8f4416279e929e1` |
| Signed Rust universal Darwin fixture archive | `db99e8491cc8c62cbf1c735eeabfb57d10992875dbb4010bed4565fbff6a04e2` |
| Rust `swarm` extracted from the verified archive | `687c6175e7d5e3b3255fa7b305392794414691a9b7ec892d4c0a8bc058153e1c` |

The audited archive passed OpenSSL verification, independent Rust archive reading of all 3,570 members, strict ad hoc OS signature verification, and `swarm version` on native arm64 and Rosetta x86_64. The Go normal-updater test used a Go 0.29.31 fixture with a test-only trust overlay and arm64 executables under the standard universal Darwin archive name. The independent native Claude witness began on the original signed Go executable. The fixture signer and loopback scope stayed the same.

The [audited launcher receipt](rust-migration/mac-cutover-launcher.json) records the ordinary updated Go route and the separate SIGKILL runs before and after exchange. All three restored the original Go inode and companion and started a usable Go daemon. The parked launcher refused the malformed cutover invocation on all three runs. The [audited Claude receipt](rust-migration/mac-cutover-claude.json) records the fourth native reply after the second activation on the same original transcript inode. The [audited launchd receipt](rust-migration/mac-cutover-launchd.json) confirms exit 2 while the Rust daemon held the writer lease, successful sealing after drain, and one queued completion after Go rollback.

## Installed Mac

| Surface | Read-only observation |
| --- | --- |
| Installer | `/usr/local/bin/swarm` and `/usr/local/bin/swarm-remote` resolve into `/usr/local/Caskroom/swarm/0.29.31`. The `nathandela/swarm` tap at `a83b25221526fb4f212de2cd39bc8252184aac90` installs the universal Go release and owns both aliases. The public command reports `0.29.31 (go1.26.11)`. |
| Local owner | The mapped daemon executable is from Cask `0.29.31`. The owner socket reported 15 sessions, including 9 running and 3 active, and two manager roles. |
| Discord | `com.swarm.discord` is loaded with `RunAtLoad` and `KeepAlive`. Its process still maps Go `0.29.23.upgrading`. Read-only checkout status reported one discussion, no pending ingress, notices or native outbox entries, and one uncertain native job. A second check at 11:19 UTC also found one pending native admission. The real daemon, Discord, remote and relay processes retained their original PIDs. |
| Remote and relay | `com.swarm.remote` runs the Go `0.29.14.upgrading` image. `com.swarm.relay` is loaded and running; `com.swarm.relay-tls` is loaded and retrying. The remote journal and relay-purge marker are present. Read-only checks counted zero pending outbound envelopes and zero unresolved or terminal purge records. |
| Autostart | `com.swarm.upgrade` is loaded for the 04:00 local Homebrew upgrade. No `com.swarm.schedule` or `com.swarm.voice` labels or legacy schedule database were found. The dispatcher mail database exists and its read-only pending index was empty. |

Recheck the actual aliases, recipe revision and each job immediately before any authorized maintenance. The owner socket's framed `hello` and `list` operations provide a read-only roster. `swarm ls` can start the daemon when the socket is absent.

```sh
command -v swarm swarm-remote
ls -l /usr/local/bin/swarm /usr/local/bin/swarm-remote
/usr/local/bin/swarm --version
git -C /usr/local/Homebrew/Library/Taps/nathandela/homebrew-swarm rev-parse HEAD
for job in discord remote relay relay-tls upgrade schedule voice; do
  launchctl print "gui/$(id -u)/com.swarm.$job" |
    awk '/^\t(path|state|program|pid|runs|last exit code) =/{print}'
done
```

For an enumerated PID, `/usr/sbin/lsof -a -p PID -d txt -Fn` identifies its actual mapped binary independently of the current Cask links.

## Production activation and reversal hold

The Mac stays on Go under its current Cask ownership. Beads `agents-tracker-8fp1.11.2.3` tracks the owning package path. The bridge explicitly refuses package-owned launchers. The first Cask trial failed on nested sandbox setup. A later isolated Homebrew rehearsal passed package activation, first launch, packaged media and rollback with the Go release’s per-package first-launch treatment and a protected Rust payload path. The production tap still serves Go. Release signing and live state handoff remain open.

| Order | Required operator evidence |
| --- | --- |
| Stage both directions | Prepare release-key-signed Go bridge and Rust builds. Rehearse the new Cask and the pinned Go `0.29.31` recovery Cask, including ownership of `/usr/local/bin/swarm`, retirement and restore of `/usr/local/bin/swarm-remote`, retained Cask receipt and exact archive digests. |
| Drain and hold | Agree a maintenance window. Drain sessions, stop new admissions, reconcile the pending native admission, the uncertain Discord job and the remote and relay obligations, and preserve the exact launchd files for rollback. Suspend the 04:00 updater in the same window. |
| Activate | Apply the qualified Cask route. Before admitting work, compare the public command, both alias paths, mapped binary, owner socket response, ledger identities and every retained or retired job. Qualify the retained Discord dispatcher with its real custody, including outgoing receipts and service restart. |
| Reverse if needed | Stop new Rust admissions, drain the daemon and shims, and prove that the stopped state and outstanding effects remain representable in Go. Apply the pinned Go Cask recovery route, verify both aliases and Go owner identity, then restore the exact saved Go launchd registrations and verify dispatch stays single-owner. Retain the current state and both packages for reconciliation if the state or effect check holds rollback. |

The [self-managed operations runbook](../operations/rust-preview-release.md#reversible-self-managed-macos-switch) gives the exact qualified fixture commands. The live maintenance window and Discord coordination are separate from local verification.

### Homebrew Cask ownership rehearsal

A new Homebrew 7.0.19 copy used a dedicated prefix, home, cache and exact local archive URLs. The wrapper checked its prefix, Caskroom and cache before each package command and disabled auto-updates and API fallback. Running Homebrew in its ordinary mode let it use its own macOS sandbox. The original Go tap and installed Cask remained untouched.

The Go fixture used the existing Cask recipe and the released universal Go `0.29.31` archive (`fe0a044b7f0f726b3e71e0d2e738db60cb72d9714d4aa217c70b1fe751303968`). The existing Go recipe's `postflight` reported deprecation but remained usable for the copied third-party Cask. The Rust Cask had its own token `swarm-rust`, declared a conflict with `swarm`, and linked only `swarm`. It was pinned to the fixture-key-authenticated Rust `1.0.0` universal archive (`926c8c949d0d8de5c16566d7260356ef8b201d123e9543cee4ec3c20ff9e0aba`).

In that isolated test, Homebrew refused to install Rust while Go owned the launcher. The temporary Go uninstall removed both `swarm` and `swarm-remote`. The Rust Cask installed a single launcher that resolved into the correct Caskroom and recorded the corresponding package receipt. All 3,570 installed archive members verified against the signed payload's manifest, including the native media helper trees. Rust uninstall removed its link. Reinstalling the pinned Go Cask restored both original executable hashes and the Go package receipt.

With the initial Cask layout and quarantine intact, macOS rejected the ad hoc Rust executable during assessment and the launcher exceeded its 12-second version timeout. The shipped Go Cask handles the quarantine attribute on the SHA-256-verified package. Applying that same per-package treatment to the verified Rust archive made the launcher report `swarm 1.0.0 (Rust)`. Direct placement in Caskroom still failed the media trust check because the parent directory was group-writable. This Mac’s live `/usr/local/Caskroom` also has mode `0775`.

The [Rust-only Cask](../../packaging/homebrew/swarm-rust.rb) applies the Go treatment while the verified files are still in Homebrew’s staging path. It declares the Rust executable and its adjacent media as Cask-owned artifacts under a versioned directory in the installer’s home, while Homebrew owns the public `swarm` link. It refuses existing unsafe ancestors and leaves the shared Homebrew directory permissions and macOS policy in place. Homebrew 7.0.19 reported a deprecation warning for the third-party staging hook and ran it in ordinary install mode. Two consecutive runs of the copied Homebrew fixture verified all 3,570 installed files against the pinned payload, ran `swarm 1.0.0 (Rust)`, and passed packaged-media checks on native arm64 and Rosetta. Homebrew removed the private artifacts and restored both original Go commands and the Go package receipt. The restored Go launcher reported `swarm 0.29.31 (go1.26.11)`. Occupied executable and media destinations kept their original bytes and inodes, including when the first artifact had already moved. A redirected version directory failed validation before relocation. None of those failed installs left a Rust package or command link.

This is a Homebrew package replacement for an isolated, stopped fixture. The single-pointer activation and writer lease described in the self-managed runbook remain specific to that installer.

A production-ready route also needs its own maintenance window, suspended Go updater and compatibility checks on the real roster, queued work, and Discord obligations. The standalone installed candidate can inspect the stopped roster through its canonical state root, but the passing package transaction did not hand off any active provider or Discord writer.

[Machine-readable execution receipt](rust-migration/mac-cutover-cask-v1.json). Receipt SHA-256 `39ba7b7e5a72ac966e849f1543762b8e49a79ed70bebd461ae10befc604de035`. Combined Homebrew handoff log SHA-256 `803f9a4f6cd5d14ea6f2f44261642570c61ce32fef6115c94da2af5ec721d121`.

[Private-payload first-launch, media and rollback receipt](rust-migration/mac-cutover-cask-v1-private-payload.json). Receipt SHA-256 `c786e3108356fe4ad1c31515bbe66e594568f18717f7ffbe196b77fae1b2ce17`.
