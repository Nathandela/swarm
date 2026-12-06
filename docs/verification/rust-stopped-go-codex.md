# Stopped ordinary Codex compatibility

The copied-state fixture runs the pinned Go supervisor and its real shim, with the pinned repository's synthetic Codex CLI standing in for the provider. The supervisor joins the synthetic App Server and discovers its thread through the actual local protocol. The original Go shim publishes both the ordinary PTY worker and App Server birth epochs, a joined native-writer record, and the backend exit.

Rust accepts this stopped schema-1 record when the original private launch directory, CLI installation identity, backend command and socket coordinates, worker/daemon/backend birth evidence, and recorded exit agree. The offline copy excludes Unix sockets. A direct socket entry at the original source causes the Rust gate to refuse without removing it. The gate also refuses changed backend coordinates, extra backend arguments, malformed backend configuration, and incomplete stop evidence. This qualification checks the pinned Go builder’s exact fresh TUI arguments. Initial prompts and subcommands stay outside this proof.

```bash
cargo build --locked -p swarm
python3 scripts/verification/stopped_go_codex.py PINNED_GO target/debug/swarm PINNED_GO_FAKE_CODEX
```

Both Go binaries come from `f26648d69086e329132ac7849954d2f29a895387`. Build the third argument from `./cmd/swarm-fake-codex` in that checkout. The witness confirms exact Go/Rust roster parity and preserves the old side files. On rollback, Go displays the labels written by Rust and launches the synthetic Codex process with the original thread ID.

This gate covers a stopped ordinary Codex attempt and its stopped local backend. Live backend adoption, manager/account/scheduled custody, and provider history interoperability have separate gates.

## Rust-created managed Codex 0.172.0

Stopped-Go compatibility can launch a fresh ordinary managed Codex 0.172.0 session using its default native account home. It records the physical provider binary and the Go-compatible CLI fingerprint, along with the native profile, account, checkout and launch options. The shim rechecks the profile before execution. Export requires a drained shim and backend, the exact native conversation and rollout, and an unchanged origin and viewer binary. It transfers the stopped row without manufacturing Go shim or backend files.

The Linux x86-64 and macOS arm64 witnesses used the installed Codex 0.172.0 vendor executable. Pinned Go accepts the exported row, reports the same CLI fingerprint after its own probe, and runs another native model turn in the same rollout. Export refuses a live Rust worker, changed native authentication, and an unexpected semantic ledger. The compatibility owner explicitly refuses structured operation dispatch, preserving native terminal input without transferring unreplayable Rust operation state.

Add `--cold` after `0.172.0` when running `live_go_codex.py`. The entire fixture runs in one Linux PID and network namespace with an isolated loopback model and synthetic authentication. Other Codex versions, explicit auth selectors, alternate native homes, worktrees, and unmanaged writer scopes require separate qualification. On macOS use the [exact-socket fixture](rust-live-go-codex.md) to qualify the signed executable while keeping other native sessions and their socket paths outside the sandbox.

## Resume a stopped Go-managed Codex 0.172.0 conversation

With stopped compatibility enabled, the board's **r** action and the ordinary owner `resume_from` request can open a stopped Go-managed Codex row in Rust. The source must be a fresh ordinary Go launch with its writers joined, an unchanged physical Codex 0.172.0 executable and the saved default native account. The request uses its original physical checkout and its saved PATH and launch options. Rust binds the unarchived native UUIDv7 rollout at its literal recorded checkout, checks the app-server reply against the exact rollout path and idle thread, and refuses a competing live or unconfirmed Rust writer. The existing Go row stays authoritative for the original attempt. A stopped Rust successor can be exported for pinned Go to resume with the same rollout, CLI identity, authority stamp and options.

The isolated macOS arm64 and Linux x86-64 fixture ran three distinct native turns through pinned Go, Rust and pinned Go again. It used a local model and synthetic authentication and verified one original rollout inode, byte-for-byte retention of the source Go files, and the original workspace-write policy. Wrong account, checkout, endpoint and duplicate writer requests were refused. On both hosts, joined Codex 0.172.0 processes can leave their exact short listener on disk. Rust accepts it only under the exact private vendor lock, with an unchanged owner socket identity and a nonblocking connection that returns `ECONNREFUSED`. It preserves the old alias, socket and lock. The Rust successor uses its own app-server address. If the original symlink is missing, Rust still checks the same socket and lock derived from the recorded launch path. A verified inert listener can remain in place without recreating the symlink. The witness also checks refusal when the lock is held, the alias is wrong or a same-user listener still answers.

On macOS use `sh scripts/verification/run-macos-live-go-codex.sh /path/to/signed/codex --stopped-resume`. On Linux run `python3 -Bu scripts/verification/stopped_go_codex_resume.py PINNED_GO RUST SCRATCH` in the private network, PID and temporary-directory namespaces described in the [live Codex witness](rust-live-go-codex.md). Stage native Codex 0.172.0 at `SCRATCH/bin/codex`. The Go metadata has no historical Codex configuration fingerprint. Rust anchors the current native configuration at admission and rechecks it before execution and export. Alternate homes, managed account bindings, upgrades, moved checkouts, previously resumed Go rows and scheduled workers require separate qualification.

When the Codex launcher symlink has moved to a different executable, the compatibility daemon can use `SWARM_DAEMON_STOPPED_GO_CODEX_BINARY` to select the original physical 0.172.0 executable. The absolute path must identify the same file recorded by Go. Rust checks the fingerprint before executing the version probe, then checks the observed version and fingerprint again at admission. The saved launch environment and workspace still govern resume. The option applies to ordinary stopped Go Codex sessions.

The `--retarget-launcher` witness points the launcher at a different file that reports the same version. On Apple Silicon macOS, Rust refused that file and resumed with the original executable. Go, Rust, and restored Go each completed one native turn through the fixture model using the same rollout inode. The executable identity regression also passed on x86-64 Ubuntu 22.04.

## Retained Go managers and delegated sessions

The offline inspector and compatibility daemon can show a stopped Go Codex manager, delegate, handoff or resumed attempt as read-only history. These launches have role-specific arguments, prompts and sometimes a separate worktree. The importer checks the recorded executable, session and backend addresses, exit record, stopped-writer receipt, and shim, native and backend process identities. It never executes the recorded launch arguments. The roster reports the original session ID and retained kind. Rename and resume requests are refused for those rows. Live manager authority, native conversation continuation, and Discord delivery require their own handoff.

A joined backend can leave a private short socket after its vendor lock file disappears. For history, the reader requires the expected socket identity to stay fixed, a refused connection, and the lock to remain absent. When the lock exists, the reader must still acquire it. Writer admission continues to require the vendor lock for a surviving short socket.

Run `python3 scripts/verification/stopped_go_roles.py /path/to/swarm` to exercise the public inspector, roster, and refused mutations with synthetic records. The same regression ran on Apple Silicon macOS and x86-64 Ubuntu 22.04. The Mac inspector also accepted private copies of six exited Go 0.29.31 sessions, including two managers and one delegated worktree. This evidence covers historical session records. The live Discord installation still held an uncertain job when checked.
