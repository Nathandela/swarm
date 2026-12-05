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
