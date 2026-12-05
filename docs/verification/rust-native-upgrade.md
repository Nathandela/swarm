# Native managed update rehearsal

Built two applications stamped 0.1.0 and 0.1.1 from `016102ed75ef27c3434a30c44981bd98111f9a42` for each native test host. Each fixture contained the exact media and notices from the `cb630ec5` release rehearsal for the selected platform. The signed lists also named placeholder assets for unselected platforms. These feeds were disposable fixtures. The regression suite independently verified the Ed25519 signature and member hashes for all three original `cb630ec5` archives.

## Installed workflow

On both native macOS arm64 and native Linux x86_64, each installed `swarm upgrade` invocation used `PATH=/nonexistent` with no `SWARM_OPENSSL`. Offline bootstrap used the release verifier and a disposable Ed25519 key.

- Verified signed metadata with the default read-only verb and an explicit test feed. The check left the state directory and upgrade journal absent.
- Refused modified archive bytes and a mismatched channel manifest covered by the original signed checksum set. Neither result changed the selected generation.
- Refused the historical Python administrator when pointed at the native marker. The current packaging script exposes only build, sign, and verify.
- Staged 0.1.1 with the bundled Node, DAVE, cipher, and Opus self-check. An old daemon holding its lease deferred activation with exit 2.
- Activated after the fixture daemon exited. The same launcher selected the new app and matching media. Doctor read the activation receipt, and a direct mutation through the retired executable was refused.
- Restored the prior route before the new generation ran a writer. A repeat unattended attempt against the abandoned version returned held.
- Refused rollback after the new daemon ran. The selected new app and a file created after cutover stayed intact.

An installed online check against the unpublished native preview channel returned offline. The preview tag has a dedicated URL. The stable Go endpoint is outside that lookup. The project did not publish a feed for this rehearsal.

Disposable Caskroom, GOBIN and Cargo paths and a private dpkg database identified their respective owners and declined staging. The fixture host did not provide RPM. A native installation uses a new private prefix. Existing Go and Python-managed preview prefixes keep their owner and state; their operational first-hop route remains the separate [stopped-state rehearsal](rust-stopped-go-state.md).

`cargo fmt`, warnings-denied Clippy, 163 default workspace tests, five Python bootstrap/archive tests, and the independent managed marker-loss regression passed. Seven environment-specific Rust tests were skipped by default; the real-archive verification was run separately. Native activation remains a cold switch, with live writer and unfinished-external-effect deferrals. The `b5272a1f` follow-up passed the focused A→B→A regression. Staging attaches to the exact route generation, so rollback cannot revive the prior staged record even when it restores the same executable. The installed two-platform suite above used `016102ed`. Publication, active service convergence and promotion of the combined candidate require separate evidence.

## December 5 Darwin arm64 installed rollback

Frozen `d74cb35c` supplied the private signed 0.1.0 Darwin preview. A separate private Darwin feed supplied 0.1.1 from the same frozen source with a changed version stamp and the same real bundled media. The test signed both feeds with a disposable key and exercised them in a network-blocked native arm64 fixture. The second feed used placeholders for the unselected Linux assets.

The installed updater verified and staged 0.1.1 with the bundled media check. Activation returned exit 2 while the incumbent daemon held its lease. After drain, activation selected 0.1.1 and rollback restored 0.1.0 before the new generation wrote. An unattended retry held the abandoned version. In a second prefix, 0.1.1 launched a real PTY and persisted a session label. Rollback deferred while the writer was live and refused after clean exit. The selected route and new label were intact.

The source archive SHA-256 is `6f9c7b3f0c6dce4010c1122353328700f8fbf05efba93df8f579dd5088c27192`. The second signed Darwin archive SHA-256 is `90e99e87677db423028507c09089ac1fbbc58f4240d4e4b1d554bb56e762aaff` and the native receipt is `45c5bbab8e3debd491b0a715426df5c1c792a9adced37e1bba9dd08657937219`. The [manual Go launcher rollback](rust-installed-pty.md#december-5-private-signed-preview) is separate.

## December 5 Go bridge and native receiver

On Darwin arm64, the ordinary Go v0.29.31 upgrade transaction installed a fixture Go v0.29.32 bridge from a private signed loopback release. Only the fixture binaries used disposable public keys. The bridge at `6f7730a8` verified the separate Rust feed and staged its six signed Darwin files under a held fixture daemon lock, while the old Go install remained usable. A false Go signature failed before staging. Go rollback restored the original pair and held the abandoned bridge version. The loopback receipt SHA-256 is `9ad61ac446fbc6ccf5343bc33528e29ec02a64bbb960998eb10b40948cca4684`.

The optimized Rust receiver at `320e0562` consumed those exact Go-staged files and their independently matching Ed25519 key. It published a separate managed prefix and verified the actual bundled media before publication. The installed card and installer bytes matched the release data. An existing directory or symlink, the wrong key, a changed signature or archive, and changed or missing signed installer files all failed safely. The check also verified that session state and managed effects markers remained absent. The receiver controls log SHA-256 is `b35956b3aa2da6cf112e743199d6edf85be2da5c0a6d205ffa90ae4172d7df42`. Under heavy Mac load the debug receiver exceeded the initial 90-second fixture deadline. The optimized receiver passed the functional rehearsal. [Repeated stopped session re-entry](rust-stopped-go-state.md#reopen-the-stopped-roster-after-go-rollback)

The same Go bridge also staged the fresh signed Darwin archive from `320e0562`. All six staged files matched the original release byte for byte. The executable contained in that authenticated archive then installed identical bytes and passed the real packaged media check under a native arm64 fixture sandbox. The archive includes both Darwin slices. The unselected Linux feed entries were placeholders. The separate installed PTY fixture also passed recovery from the bridge's earlier signed output. Integrated Rust `81e8b49` passed 326 default workspace tests with 26 opt-ins, formatting and strict Clippy.

The Go bridge passed build, vet, lint and its focused upgrade tests. The whole-workspace run had 95 passing packages. The legacy skeleton pairing fixture was active at the package's 10-minute timeout, and the mobile tests could not find `gobind` in the isolated PATH. The pairing fixture passed a fresh isolated run in 64.866 seconds. The two mobile binding checks passed with the existing version-pinned `gobind` on PATH in 11.852 seconds.

| Evidence | SHA-256 |
| --- | --- |
| Same-signer bridge loopback | `4abd44159cf3e4d33dfdb04a6da0a6fcad884d69c88dbf36923d3cc112e1aaf5` |
| Six-file byte comparison | `426735a5e261d0935805b2608d7a76bf94786b8632a5b671fcf7e0984a782b6d` |
| Signed Darwin archive | `c9af940ee1ae4289640282f249fad2ec5ba3a86f47cf88c27b0f349f8ddff296` |
| Archived receiver install receipt | `68119606cdf29fb6cc73d40f2d5439ad524936ef2d40665852a11a7f5931572e` |
| Go-staged preview PTY receipt | `09f11ed9b0a397834d1a33eb34f6b989667d052f033f0727ad4a0c8ad39dbb61` |
| Integrated Rust workspace tests | `6c52601fb4487eccb04afe101a8c2658d0d7f7544c6d65a6ecd81462905f8345` |
| Full Go workspace run | `2e144f890b524290fad810887c8e87c29b60ebdcf6080b69dd02509932b64fb9` |
| Go pairing rerun | `0430513030f7ae91a62c5faf0fd91a183f158992e5297eccaf45a985b42b8f61` |
| Go mobile binding rerun | `cdbea14a1f8cee18798b3c88e3fc747319aa6c38e479d3fad51912fb70e71a0e` |

This path demonstrates delivery of the Go bridge and a signed Rust install beside it. The active Go to Rust cutover and retirement of Go services still require the [installer and writer custody contract](../specifications/rust-migration/transition.md#mac-bridge-and-repeated-session-cutover).
