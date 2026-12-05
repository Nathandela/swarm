# Native Mac service cutover rehearsal

The verification exercises a self-managed installation inside a new private HOME on a Darwin Mac with a GUI launchd domain. It requires a native Go bridge built with the verification key for the same signed Rust distribution. Use a disposable signing key for this rehearsal. The private signing key is unnecessary to run the test. Launchd write permission is necessary for the named disposable jobs.

Build the queue seeder from a scratch checkout of the Go bridge. The seeder uses the incumbent Go scheduler’s own API to write one durable unattempted occurrence, modeling a process exit between claim and dispatch. It requires the same disposable HOME the test creates.

```sh
fixture_dir="$PWD/scripts/verification"
go_source=/absolute/path/to/disposable-go-bridge-checkout
mkdir -p "$go_source/cmd/cutover-queue-fixture"
cp "$fixture_dir/go_cutover_queue.go.fixture" "$go_source/cmd/cutover-queue-fixture/main.go"
(cd "$go_source" && go build -o /private/tmp/swarm-cutover-queue-fixture ./cmd/cutover-queue-fixture)
python3 "$fixture_dir/go_cutover_launchd.py" \
  --go /absolute/path/to/go/swarm \
  --remote /absolute/path/to/go/swarm-remote \
  --bootstrap /absolute/path/to/signed/rust/swarm \
  --dist /absolute/path/to/signed/rust/dist \
  --key /absolute/path/to/verification.pem \
  --queue-seed /private/tmp/swarm-cutover-queue-fixture \
  --evidence /private/tmp/swarm-mac-launchd-receipt.json
```

The fixture loads a Go daemon, a dormant Go updater timer and an unpaired Go remote companion under unique launchd labels. It verifies that a live writer blocks the updater, then that old autostarts block the updater after the writer stops. It boots out and archives each exact definition, invokes Go’s normal upgrade command, verifies the Rust version through the switched public launcher, and loads the Rust daemon. The running process’s mapped executable, birth, owner endpoint and reported version tie that ownership to the public launcher. The retired labels and public remote alias must be absent during Rust ownership.

The Rust daemon must expose the stopped session and queued schedule occurrence. The roster metadata and schedule catalog must retain their recorded hashes. The reversible mode must refuse scheduled dispatch and Discord service startup until qualified separately. The public rollback seal command must exit with status 2 while the Rust daemon holds the writer lease, leaving no seal on disk. After the Rust job is removed, the same command must create the seal and the parked Go command must roll back. The same Go executables and service definitions must return with their original inode and bytes. The Go owner resumes the exact stored occurrence via the published schedule command. A repeated operation ID must produce one agent attempt, one prompt delivery and one terminal receipt. Fixture-only worker input goes through the public commands.

The test tears down only its own launchd labels. This scope covers self-managed installation, one stopped roster entry and one controlled scheduled worker. Production package ownership, a paired legacy relay, a live Discord handover, and native agent conversation continuity have separate verification requirements.
