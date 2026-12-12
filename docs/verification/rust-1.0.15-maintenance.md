# Swarm 1.0.15 maintenance checks

The candidate is `4ec6ba0757a6d5712dc7c1dbd8cc495674d8968d`. The comparison installation is signed Rust 1.0.14, built from `1b9f254d`. The command set, wire versions and locked third-party dependencies are unchanged.

## What changed

| Path | Finding and repair | Check |
| --- | --- | --- |
| Dashboard | The board redrew hidden working rows every 90 ms. It now checks visible animations, matches attention by qualified ID and indexes parentage once per wide paint. | Folded, offscreen, manager and active rows, reordered owners, duplicate aliases and superseded parents. |
| Attached input | A lone Escape could let the next key begin a control string and consume Ctrl+Q. A release while the footer was hidden left a stale press that swallowed the next click. | Timed Escape followed by a string introducer, detach and linked-session navigation. |
| Terminal and IPC | Screen snapshots allocated temporary strings per cell. IPC issued separate writes for length, tag and data. | Styled Unicode snapshots, short writes and empty frames. |
| Session recovery | Blocking socket probes could leave threads behind. A permission request after a delivered question could go unnoticed. | Full Linux accept queue, live and closed sockets, and exactly one new notice after a changed interaction. |
| Providers | Claude background hooks could leave the parent active. OpenCode could publish stale observations over a disconnect. Codex and Hermes copied data on frequent updates. | Active and stopped Claude parents, reconnect epoch changes, streaming ledger evidence and both line endings. |
| Scheduling | Unchanged input waits advanced outcome timestamps and rewrote state. Dense schedules repeatedly scanned elapsed minutes. | Unchanged outcome times and 8,080 comparisons against the original search, including clock gaps, folds and half-hour shifts. |
| Worker mail | Exact note selection decoded unrelated sessions. Pruning scanned notes once per grant. | Ambiguous retries remain ambiguous. Outstanding wakes retain grants. |
| Discord | A shorter response body could override a longer retry header. A delayed audio tick could burst buffered speech. | Loopback TLS, the longer valid delay, and 15 consecutive synthetic frames through two stalls. |
| Worktrees | Listing a missing registered worktree alongside its repository could erase its registration or duplicate a warning. | Both argument orders against a disposable Git repository. |

## Interactive measurements

Two alternating runs per version before the final touch-only fix on the same Apple Silicon Mac used a 160 × 48 PTY and a synthetic owner with completed rows. Each run sent 200 alternating down/up keys at each size, waited for the expected selected row and checked terminal restoration. Values are milliseconds from key delivery to observed selection. The host was compiling other projects. The range across runs matters, especially at small sizes.

| Rows | 1.0.14 median | 1.0.15 median | 1.0.14 p95 | 1.0.15 p95 |
| ---: | ---: | ---: | ---: | ---: |
| 3 | 0.12–0.13 | 0.06–0.13 | 0.18–1.11 | 0.18–0.29 |
| 100 | 2.45–2.46 | 1.91–2.01 | 3.33–4.00 | 2.83–5.55 |
| 1,000 | 7.48–8.01 | 1.49–2.15 | 10.82–71.28 | 2.81–34.01 |
| 3,000 | 13.85–38.77 | 2.61–4.34 | 53.72–103.53 | 5.34–9.52 |

With 63 waiting rows and one offscreen worker, 2.1 seconds at 80 × 24 produced 82,875 bytes on 1.0.14 and zero on the candidate. At 120 × 24, elapsed time remained visible and output fell from 100,872 to 8,406 bytes. Scrolling the worker into view showed all ten animation glyphs at each size.

## Qualification

The frozen source passed locked workspace build, formatting, Clippy with warnings denied, 491 default Rust tests and all 12 release verifier tests. The default suite skips 30 explicit opt-ins. Additional opt-ins passed for OpenCode admission, Discord TLS retry behavior, partial quiet periods and packaged helper permissions. A Linux arm64 container passed 38 targeted tests, including saturation of a Unix socket accept queue. All 15 voice tests passed on pinned Node 24.17.0 on macOS arm64 and under Rosetta.

The release arm64 binary passed ten isolated PTY runs covering cycling twice, reattachment across daemon death, board launch and deletion, touch return, edit controls, layout, context and manager options, and eight quiet restorations. The synthetic fixtures used temporary homes and offline or loopback providers. No production session was needed.

The package build used rustc 1.99.1, macOS 27.2.1, SDK 14.4, Apple Clang 15.0.0, ld 1053.12, Zig 0.14.1 for Linux C dependencies and rust-lld for musl. The four Node archives and pinned DAVE source matched their recorded SHA-256 digests. No dependency or license selection changed.

## Remaining limits

Settled worker mail can still reach the 8,192-note limit. Retention needs separate validation of attachment pins and rollback before records are deleted. The synthetic timing results do not measure provider response latency, a live Discord call or sustained production load.

## Package and upgrade checks

The final arm64 Mac build repeated the 3,000-row trial at 4.41 ms median and 7.46 ms p95. Its compact hidden-spinner case again emitted no bytes. During the Intel trial a resize exposed a cancelled press that survived the matching release when the footer was hidden. The new unit test failed before the fix and passed afterward. The PTY fixture also waits for the second worker to enter raw mode, since entering raw mode can flush earlier input. Rosetta translation of a fresh executable sometimes exceeded the five-second startup deadline. Running the version command on each test copy first allowed the original PTY checks for touch, cycling, restart and quiet restoration to pass.

The signed archives were built from the detached commit above. The release signer matched the public key in `packaging/release/swarm-rust-release.pem`. The Python and Rust verifiers checked all three packages. The Rust verifier also rejected incorrect checksums. Both Mach-O slices target macOS 12.0 and link CoreFoundation, libiconv and libSystem. The Linux executables are static musl builds. The bundled Linux voice runtime requires glibc.

| Archive suffix | SHA-256 | Execution |
| --- | --- | --- |
| darwin_all | `727e155992e04729257ac8e767d3db045942db33af125290a1b3492248af2be4` | Apple Silicon and Rosetta |
| linux_arm64 | `86c5747fc17dac5ea884311ec19776dbe78a9736ee3ec01d9400feab005a0611` | LinuxKit arm64 container |
| linux_amd64 | `4a698c63535f057f9fc3833987c6b7c5d9ded4a1a3772862ff8dcabec8eed63e` | Full-system QEMU with an x86-64 Debian kernel |

The installed PTY witnesses verified recovery of the same worker across daemon death, writer lease release and terminal restoration. The Linux amd64 guest used virtual time. These runs establish functional behavior on the tested systems. Neither Intel run measures performance on physical Intel hardware.

In an isolated Linux arm64 container, the 1.0.14 to 1.0.15 carry witness ran Claude Code 2.1.346 and Codex 0.177.3 with synthetic loopback inference. It retained conversation identities, names and tags, restored both conversations once after a simulated crash and skipped the intentionally stopped worker. The container had a private PID namespace, a reaping init and no external network. The scratch harness checked for zero effective capabilities, no IPv4 routes and only loopback up because LinuxKit also lists inactive tunnel devices. The repository crash witness now checks PID isolation before starting.

Both Mac voice bundles exchanged 920 encrypted UDP packets in a two-party local test using DAVE, Opus and both RTP encryption modes. Member addition, rekey and removal passed. The actual helper sent and recovered 230 synthetic frames with a mocked Gateway. A Rosetta run under heavy load refused stale speech at the 120 ms cutoff. The retry passed with the cutoff unchanged. No live Discord server, microphone or remote account participated.

Strict ad hoc signature validation passed. Gatekeeper rejected a quarantined copy with exit code 3. The Ed25519 release signature authenticates the distribution independently of Apple notarization.

A disposable managed Mac install staged 1.0.15 over 1.0.14, switched to it, then rolled back before admitting application writes. The isolated Homebrew Cask upgrade verified 3,570 members and both Mac media runtimes. All nine GitHub draft assets matched the local distribution byte for byte. The downloaded Darwin archive passed another managed PTY recovery and media check.

## Distribution

[GitHub release](https://github.com/Nathandela/swarm/releases/tag/rust/v1.0.15) · [Rust Cask update](https://github.com/Nathandela/homebrew-swarm/commit/f88a29a)

All nine public files and the matching managed-feed files compared equal to the signed local set. The managed updater on 1.0.14 reported 1.0.15. The Cask URL returned the same universal archive. The disposable Homebrew trial interrupted an unrelated core index clone after the package switch, so the overall upgrade command exited nonzero. Independent checks verified the new installation. Reinstalling 1.0.14 restored the launcher, verified 3,570 members and both media runtimes, and removed the 1.0.15 artifacts from that test prefix. Homebrew reported a deprecation warning for the existing preflight hook.

The extra Python installation of the public download exceeded the harness's 90-second deadline under load. The installed 1.0.14 Rust bootstrap then installed the public package into a new isolated prefix and passed the managed media and PTY recovery checks.
