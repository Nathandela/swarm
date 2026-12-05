# Stopped Go session compatibility rehearsal

This slice rehearses a Go-created, stopped, classic Claude session on a copied private state root. Both daemons read the same schema-1 metadata as their durable source. Rust projects the Go owner roster and updates the original metadata for rename and tag. A Go rollback starts on the same copied root and reads both Rust mutations.

## Local witness

Use an isolated checkout and the Go oracle at `3173ecc08077d7646dba57441a42d3242196b5cb`. Build the candidate from the revision under test.

```bash
(cd "$GO_REFERENCE_CHECKOUT" && go build -o /private/tmp/swarm-stopped-go ./cmd/swarm)
cargo build --locked -p swarm
python3 scripts/verification/stopped_go_state.py /private/tmp/swarm-stopped-go target/debug/swarm
cargo test --locked -p swarm --bin swarm supervisor::stopped_go
```

The script allocates a new private root, supplies its own synthetic Claude executable and creates one session through the real Go owner socket. The synthetic agent announces a fixture conversation ID through its PTY. Go captures that ID and emits its original shim and exit evidence. The script stops the Go daemon, copies the state, and obtains a Go roster from the copy. The copy's endpoint ID is distinct from the source's, because both daemons derive the namespace from the state path. Rust serves precisely the same roster on the copy and the original local session ID remains stable.

The rehearsal checks explicit opt-in, cross-binary flock exclusion, corrupt-row isolation, rejection of ambiguous schema and custody, owner-only side-file validation, a swapped directory inode, a completed tag commit without an acknowledgement, and an idempotent retry after a daemon crash. The pinned Go binary then shows the Rust rename and tag on the same session. The script verifies the fixture conversation ID, opaque metadata and protected side-file bytes, including a synthetic credential that never appears in a protocol reply. The unit witness exits a child after synchronizing the staged metadata and before replacing the committed record, then confirms that the next attempt can commit over the healthy old record.

The full copied-state rehearsal passed on Darwin arm64 (macOS 27.2.1) and on a native Linux x86_64 VM. The Go oracle used Go 1.26.5, and the candidate was built with Rust 1.99.1. A unit failure injection after rename verifies that a retry resynchronizes the directory and preserves raw JSON values, including long decimals, exponent spelling, and an object whose key resembles a serde implementation marker. This evidence covers ordinary, fully stopped Claude only. The verifier uses process crashes and does not simulate sudden power loss.

## Scope of the transition

`SWARM_DAEMON_STOPPED_GO_COMPAT=1` enables the local stopped compatibility surface on the root's canonical `daemon.lock` and `daemon.sock`. The supervisor permits roster subscriptions and label edits on the imported rows. Newly launched, ordinary Rust Claude sessions use their own PTY and control path. Imported rows retain their stopped state. It leaves provider history, durable receipts and launch credentials under their existing owners. The rollback reopens the same state, so no snapshot restore erases edits made under Rust.

The wider qualification still needs intervening operation receipts, cross-language live-shim takeover, other providers and schemas, and retained history read APIs. Keep stopped compatibility isolated from installed state until the wider transition gates pass. Go daemons started with intentionally independent custom locks and sockets are outside this rehearsal.

## Rust-created classic Claude attempts

The copied-state witness also starts a new ordinary Claude attempt under Rust beside the migrated Go row. It checks live PTY content with `swarm peek`, confirms the shim survives a Rust supervisor stop and restart, and uses `swarm kill` to stop it. The fixture emits a different Claude conversation ID through the candidate's actual authenticated hook path.

After stopping the Rust supervisor, `swarm daemon export-stopped-go` validates the copied root under the canonical lock. A live Rust shim, an unmatched birth identity, missing native observation, uncertain process containment, or a destination conflict makes export refuse. A durable intent binds one owner-private staging inode inside the source attempt before any credentials are written there. A retry reuses that inode to recover a partial write, then publishes without replacing an existing directory. A retry after directory publication verifies the target or a durable Go deletion record before completing the source receipt. Missing staging and destination without deletion evidence causes an explicit refusal and leaves the original Rust evidence available. A completed export uses the Go record as the authority for later edits, so Rust reopening the same copy reflects a Go rename without displaying a duplicate row.

The witness starts pinned Go on the exported copy and checks the intervening Rust labels and native conversation ID. It then resumes the exported attempt through Go's owner protocol and inspects the provider's observed `--resume` argument for the exact previously captured conversation ID. The exported attempt has no fabricated Go shim configuration or Go native process record.

This remains a drained rollback rehearsal for ordinary Claude attempts. Linux proves the dedicated subreaper has no children after the registered worker joins. Darwin proves the owned process group is absent. The fixture does not demonstrate custody of detached Darwin descendants. Reliable launch receipts, worktrees, other providers and roles, retained history APIs, and hot cross-language shim adoption have separate qualification gates.

## Resume a stopped ordinary Go Claude conversation

With stopped compatibility enabled, the board's **r** action and the ordinary owner `resume_from` route accept a qualified stopped Go Claude attempt. The source is a fresh ordinary launch created by Go v0.29.24 with Claude Code 2.1.329. Rust checks the fresh Go arguments, saved environment, Go shim's executable observation and writer-stop records. The saved and requested account must use the same explicitly supplied API key approved in the physical default Claude home. The original physical checkout and literal native transcript must match the saved Go conversation.

Rust anchors the current Claude project settings and transcript inode at admission and rechecks them in the shim. Export requires an authenticated Claude Stop hook naming that exact transcript, successful writer containment, and the same CLI identity, key, checkout and settings. The Rust successor exports a separate stopped Go row carrying the original conversation, CLI fingerprint and launch options. The original Go attempt retains its source files.

Go v0.29.24 provides no historical Claude OAuth fingerprint or project-settings snapshot. The verified scope uses the API key recorded verbatim by Go's launcher and anchors current project authority at migration. OAuth, custom credential providers or homes, historical settings reconstruction, moves, initial prompts and independently managed native writers require separate qualification. Resumed Go attempts require the specific custody chain described below.

Run the fixture on macOS with the released Go v0.29.24 executable and installed signed Claude binary:

```bash
cargo build --locked -p swarm
python3 -Bu scripts/verification/stopped_go_claude_resume.py GO_V0_29_24 target/debug/swarm CLAUDE_2_1_329
```

On Linux, stage the Rust candidate as `swarm` and the released Go v0.29.24 executable as `go-owner` alongside `stopped_go_claude_resume.py`, `stopped_go_state.py`, `native_fixture_sandbox.py`, and `rust_claude_worker_input.py`. Pass that directory and the physical native executable to `sh scripts/verification/provider_native_linux.sh STAGED CLAUDE_2_1_329 stopped_go_claude_resume.py`. Both commands use isolated homes and a synthetic loopback model. The model records that each resumed request includes the preceding turns, and each new Claude response is read from the original transcript.

### Native OAuth evidence and the remaining writer fence

On the signed Go v0.29.24 and native Claude Code 2.1.329 fixtures, the original Go shim's private launch record, metadata, hook spool, executable observation and writer-stop record carried no ordinary OAuth account stamp. Claude's own transcript did carry a `session-owner` row before the first conversation row. It contained the exact account UUID, organization UUID and native session UUID. Following the original Go conversation to the literal native checkout and transcript path established those historical coordinates. Claude could append a later identical owner row. The experimental proof rejected missing, late, duplicate-initial and conflicting owner records, a different checkout, a changed profile, and a changed account or organization.

A read-only Mac terminal probe in the live original attempt showed its native session UUID, email and organization name. It omitted both OAuth UUIDs. After a synthetic on-disk account switch, a fresh `claude auth status` reflected the switched profile while the live worker retained its original display identity and transcript owner. Neither observation binds the current bearer to a historical transcript.

The Linux counterexample changed only the access bearer in the private synthetic native credential store. The original account profile and transcript remained byte-for-byte intact before admission. The experimental validator accepted the replacement bearer and opened the original transcript offline. A separate loopback-only build then showed Claude making a native model request with the replacement bearer while its request metadata still named the original account UUID. The local profile, the historical owner row and `auth status` all agreed throughout the substitution. The guarded runs used two fixture-only tokens and no hosted inference or real OAuth credential. The experimental writer path was excluded.

Anthropic documents [Claude Code authentication status](https://code.claude.com/docs/en/cli-reference) as reporting login state, credential method, configuration directory and expected expiry. Its [Claude Code authentication and credential-use policy](https://code.claude.com/docs/en/legal-and-compliance#authentication-and-credential-use) reserves Claude.ai credential handling for the native flow. The [Platform OAuth endpoints](https://platform.claude.com/docs/en/manage-claude/oauth-apps/endpoints-and-parameters) describe a distinct app and linked-billing flow. The documented interfaces reviewed here provide no current bearer-to-account-and-organization attestation that Swarm can bind to the continued native attempt at both admission and use. Stopped Go OAuth writer resume and rollback therefore remain refused. Historical transcript coordinates are evidence for offline inspection of the original history.

| Witness | SHA-256 of diagnostic log |
|---|---|
| macOS live status and historical transcript coordinates | `1f8ce0e5fae88dff59a220f827aaf48de8b76287874c89eac6151dfb209b0b67` |
| Linux strict experimental admission with bearer-only substitution | `946c00b96640de2c1c672466493bfb2ffaae3dc4619a459d5d0509b38fb7e993` |
| Linux diagnostic loopback carrying the substituted bearer | `c46e06dad577514e3572851f9f361bce7830989e70f7e2e1fd6ac193da68f0f9` |

## Resume the native Claude conversation again after Go rollback

On Darwin arm64, signed Go v0.29.31 launched ordinary Claude 2.1.329 with a fixture API key and stopped it after a loopback turn. Rust resumed the same native conversation, exported its stopped attempt, and signed Go resumed it after rollback. All three turns were observed in the original Claude transcript. The final Rust compatibility startup used the same drained state root. It showed the newest Go attempt in the normal list, retained all three records in the raw roster, and reported both historical IDs in the read-only inspector. File identity and bytes stayed intact.

The independent lineage implementation at `e9336bea` passed that guarded native test and the deterministic signed-Go agy fixture, including a competing successor. The same candidate refused live-side artifacts at a superseded export and a missing retained Rust source without recreating it. The native red checkpoint on the previous Rust build refused the valid resumed Go row. The raw evidence hashes are recorded below.

| Evidence | SHA-256 |
| --- | --- |
| Baseline native rejection | `f4698dba2f00a19fba43aba5d0b9dbf02d3889c16b2967fab7db6f7b116c2740` |
| Native Claude re-entry checkpoint | `055ba7dd83d6dbc3258f0c8b07ba5aef1198e8074d63220c3853966445cdadb1` |
| Deterministic agy re-entry and competing successor | `b93c639b802bf696caeca18c481cd077d68fde30bd738db4d8b6b5efc599ba09` |
| Historical export custody | `65dce81830d237f4dcaeee125e1fca2ac374a34f119d6a8abc4725c81ebc0e9f` |

The Go bridge records native adoption on an authenticated Claude Stop callback from a resumed API-key attempt whose predecessor was exported by Rust. The receipt binds the local attempt and its predecessor to the exact provider process generation and physical transcript inode. A changed native thread or checkout leaves a separate conflict marker. Rust checks the receipt against the durable Go stop proof, requires the hook spool to be drained, verifies the retained Rust predecessor's account and transcript, and admits a writer only at the current lineage head. Older Go records that lack the receipt remain with the original owner.

Run the guarded Mac provider rehearsal with signed Go v0.29.31, the branch's Rust binary, installed Claude Code 2.1.329 and a Go bridge build containing the recorder:

```sh
python3 scripts/verification/stopped_go_claude_resume.py \
  /path/to/signed-go /path/to/rust-swarm /path/to/claude \
  --bridge /path/to/go-bridge
```

The fixture launches the actual native Claude executable with loopback-only inference and temporary account settings. It submits a fourth turn after the second Rust startup, verifies the request carries the preceding turns, and reads the resulting reply from the original Claude transcript. It also checks refusal for missing or conflicting adoption evidence, a substituted transcript inode, and historical attempts.

On Darwin arm64, the four-turn test passed with the Go recorder at `d30a8f0` and the Rust receiver at `b2b318d`. It also passed through one installed public launcher with Go bridge `da9bc1b8` and the signed Rust build at `0d2392108626b807740c3b95e20477af4db19856`. In the installed test, the signed Go v0.29.31 owner starts the original conversation and drains. The harness places the Go v0.29.32 bridge and its companion into the private installation. The bridge trusts the disposable key used to sign the Rust package. From there the installed commands stage the signed Rust package, activate it through the Go launcher, seal stopped Rust effects for Go rollback, restore Go through the parked launcher, and activate Rust again. The final `swarm --version` reports `swarm 0.1.0 (Rust)` from the same public path. The two Rust native receipts and the intermediate Go receipt bind to the same conversation, and the four replies use the original transcript inode.

The first full cutover candidate repeated the installed test successfully with Go bridge `73992637528ba33c5569cc1949687f6acafa6f6f` and signed Rust `dcdaa36870b66a9a0046d6e554332c8658586e55`. The normal launcher reported the Rust version and source. An independent check matched all three receipts to one native conversation and read all four ordered replies from the original transcript. The audited Go `454ecc29` and signed Rust `6e25689` then repeated both activations and the sealed rollback. The installed fourth turn again appended to the original transcript inode. [Audited native custody receipt](rust-migration/mac-cutover-claude.json)

Use the signed archive's verified Rust executable as the bootstrap. Supply a matching test public key and Go bridge built to trust that key. The scratch directory must be short enough for the daemon’s Unix socket paths.

```sh
scratch=$(mktemp -d /private/tmp/sni.XXXXXX)
python3 -Bu scripts/verification/stopped_go_claude_resume.py \
  /path/to/signed-go /path/to/verified-rust-bootstrap /path/to/claude \
  --bridge /path/to/go-bridge \
  --go-companion /path/to/go-swarm-remote \
  --installed-dist /path/to/signed-rust-dist \
  --public-key /path/to/test-public.pem \
  --scratch "$scratch"
```

| Four-turn evidence | SHA-256 |
| --- | --- |
| Direct binaries log | `ee0043b2bb9d2110d314ffec8e70d7c274a7762580565271b2e0b15c7a25ec0e` |
| Installed launcher log | `7eaac7dc8041dbd875bc40f212100625302049639cc4852899ab43a7d44e0363` |
| Installed launcher and redacted transcript evidence, `0d23921` | `4dfb2d70db60f1b293f5a224f7875931d188c1875f46f526cf56e65c35fe4fc0` |
| Signed Darwin archive, `0d23921` | `bcdf11fcafedbbd4fd910cf0c68b037a5fdb62e2238a3ab5196cf00e444e34f4` |
| Verified Rust bootstrap and installed executable, `0d23921` | `167626ba2edbc89e18a385172003bd7b60f9375fc05f8a51d7eb63fb65cfdcf2` |
| Installed launcher and redacted transcript evidence, `dcdaa36` | `0e16009320b6f8bfad60ff2ab2fa727def7412f5913e02ea8c8cdf26c98290ac` |
| Signed Darwin archive, `dcdaa36` | `1ff714bc7be10f0c6e954c2361039a5f5fb56a90941ee85d615686258d77d406` |
| Verified Rust bootstrap and installed executable, `dcdaa36` | `caefe5733015a51087a68afc341cb1b1e74e5d9b7de7ca97978dbf00f8145a22` |
| Audited installed launcher and redacted transcript evidence, `6e25689` | `493d2741e301b28b93f9f2c8d03cf4b1925780bf2b076a79dc62dd4b64f3725c` |
| Audited signed Darwin archive, `6e25689` | `db99e8491cc8c62cbf1c735eeabfb57d10992875dbb4010bed4565fbff6a04e2` |

The signed archive exercise qualifies the exercised Darwin arm64 executable and API-key session custody. The native CLI talks to the isolated loopback fixture. Production signing, hosted authentication, Intel execution and Linux execution require their own evidence.
