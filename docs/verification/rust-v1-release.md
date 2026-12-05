# Opt-in Rust 1.0.0 release candidate

The release packaging froze `bde0be611165d79f91959ebd4fd287756a2f0e30` with Cargo package version `1.0.0`. The build used the existing release tooling, compiler `1.99.1`, verified Node 24.17.0 archives, locked Rust and npm dependencies and the pinned DAVE source. All four application slices compiled. The rehearsals verified the exact Rust and media bytes using a disposable Ed25519 key. The production checksum manifest for those same bytes was signed with the dedicated Rust release key. The private signing key is held in the release operator’s login Keychain. The versioned source checkout anchors the [Rust public verification key](../../packaging/release/swarm-rust-release.pem). Its PEM SHA-256 is `64f2cb58d33e9dc89706f1a8f4237b91e129d728cddb48dfff55e7b0cf2c8a71`.

| Artifact | SHA-256 |
| --- | --- |
| `checksums.txt` | `6c2b3fc35c5fcac64f087523e25f692df84092f8cc12591799a1b0e27dfae452` |
| `checksums.txt.sig` | `a0dc1ba09c41db4126e94b6e5916fac788162f0cecc71e54bbcfab1f294fc2dc` |
| `swarm-rust_1.0.0_darwin_all.tar.gz` | `926c8c949d0d8de5c16566d7260356ef8b201d123e9543cee4ec3c20ff9e0aba` |
| `swarm-rust_1.0.0_linux_amd64.tar.gz` | `9ec337966e973cfc46b3427cee9e0f883f480a642b0127ae76231703f01de02f` |
| `swarm-rust_1.0.0_linux_arm64.tar.gz` | `beb5fba617f57785eb8b45a87f44b5f3ed613ba7ef04fe02797262181eba45f3` |
| Universal Darwin `swarm` member | `17b45b46d0c9a92d9769a65644c2b9b8020f5b7815b63dfc9b423dac924c1fe2` |

## Exact installed-byte checks

Cargo formatting, workspace build, warnings-denied Clippy, 328 default tests, and five release verifier tests passed. The default suite left 26 explicitly opted-in tests outside that run. The Darwin CLI reported `swarm 1.0.0 (Rust)` on both slices and passed strict ad hoc signature verification.

| Environment | Installed check | Receipt SHA-256 |
| --- | --- | --- |
| Darwin arm64, native Apple Silicon | Managed installation, bundled media, correct worker recovery across daemon SIGKILL, lease cleanup and terminal restoration | `2b9bec7f97d4b6a06d33934b17414020349a8a04dfaf50c3d2ddd58613c864e6` |
| Darwin x86_64, Rosetta on this Mac | Same installed checks, with kernel translation flags for the board, daemons and surviving shim | `2815df6fc6675c2ff930c04af78a92f41bc22d33129d27bf5484f39f5404b70a` |
| Linux x86_64, native `tf_nathan` | Same installed PTY and worker recovery, packaged media, lease and socket cleanup | `366216844a24a008aaaca6bda3e34e97bb5fa3c2d84983e70cdd9763af9a00e8` |
| Linux arm64, offline Apple Virtualization guest | Same installed PTY, media and lease checks on native arm64 CPU in an offline Linux guest | `102c6bb9f34ee6bb2271d03138c6abf38561be041dca6a3592c59935f24ad790` |
| Darwin quarantined fixture | Native `spctl` returned exit 3 and `rejected` for the ad hoc-signed universal CLI | `2853194c9263158cf4bd32b6b9db0cf5949cedfef90f06e2c80ffaf6819a29c2` |

The exact Darwin archive also installed into a persistent private staging prefix and passed its native media check. The launcher reported `1.0.0` and produced neither a daemon state directory nor service registrations. Install receipt SHA-256 is `7f3ee5dc56e2d2626478d50dad1748721f0a36e2c937960a92643abb16b700f7`. The production-key-signed installation repeated the private stage and media verification, pinned the source verification key, and reported `swarm 1.0.0 (Rust)`. Its receipt SHA-256 is `4b6c7a9df1d098cee1d32a7aeec36b2270b2dccd8fc1da8eac906fcdf671b06b`.

## Release channel isolation

[Swarm Rust v1.0.0](https://github.com/Nathandela/swarm/releases/tag/rust/v1.0.0) was published on December 5, 2026 at 17:39 UTC. The namespaced Git tag `rust/v1.0.0` points to the exact frozen source `bde0be6`. GitHub Latest was explicitly left on Go during upload and publication. The browser redirect, GitHub REST Latest release and the Go public module proxy all selected `v0.29.31` after publication. The Go Homebrew tap keeps its existing recipe. The Rust updater's separate signed `rust-native-preview` feed remains a distinct route from this opt-in version tag.

A local mirror of the exact Go and Rust commits resolved Go `@latest` to `v0.29.31` both before and after adding `rust/v1.0.0`. The bare `v1.0.0` control resolved Rust instead. The witness receipt SHA-256 is `1e7213d981fb184c23d5ce194a79dba6db67e419a530c5b77fd6702d87714de0`. All eight draft assets were redownloaded and matched byte for byte before the release was published. After publication, all eight public URLs, including the encoded tag URL used by the Cask, matched the local signed distribution again. The three public archives passed the release verifier against the source-pinned Rust release key. GitHub reported zero workflow runs for the frozen commit. The post-publication Go channel log SHA-256 is `d926fb20edc5659ae2c589e78a830c682b8e48839a8f885f10ebf34091aff85e`.

## Live Mac cutover

The first copied Homebrew trial verified the package swap and reproduced an ad hoc first-launch refusal with quarantine intact. A second trial applied the Go Cask’s existing package-scoped treatment to the authenticated Rust archive. The Rust launcher worked. Placing its executable and media together under an owner-controlled home directory preserved media path validation, and packaged media passed natively and under Rosetta. Homebrew rollback restored both original Go binaries and its receipt, and the Go command reported `0.29.31`. The production route uses the same installation checks without requiring Apple Developer ID. After publication, Homebrew downloaded the production-signed archive through the exact HTTPS Cask recipe. The disposable install again passed all 3,570 archive member checks, the normal launcher, both packaged media checks and Go rollback. [Published Cask receipt](rust-migration/mac-cutover-cask-v1-published.json) [Cask evidence](rust-mac-cutover.md#homebrew-cask-ownership-rehearsal)

Production remains Homebrew-owned Go `0.29.31`. The live owner controls this Codex session and other agent sessions, including an agy session and the Discord manager. On the December 5 read-only intake, the original Discord owner had pending admissions and an uncertain native job. Complete the switch in an independent login terminal after the live sessions and shared Discord work have a qualified handoff, the approved release signature is verified, and the rollback package is available. Preserve the original state and resume evidence. [Mac cutover and recovery](rust-mac-cutover.md#production-activation-and-reversal-hold)
