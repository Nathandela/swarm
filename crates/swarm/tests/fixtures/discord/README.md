# Pinned Go manager wire fixture

Use a private temporary copy of the Go reference. Build the daemon before applying the fake provider patch. The enhanced fake app-server emits a joined native session, an exact user-message echo and one deliberately scoped manager tool call.

```sh
oracle=$(mktemp -d /tmp/swarm-discord-oracle.XXXXXX)
fixture=$(pwd)/crates/swarm/tests/fixtures/discord/codex-manager.patch
git archive f26648d69086e329132ac7849954d2f29a895387 | tar -x -C "$oracle"
(cd "$oracle" && go build -o "$oracle/swarm-oracle" ./cmd/swarm)
(cd "$oracle" && git apply --unidiff-zero "$fixture" && go build -o "$oracle/codex-manager-fixture" ./cmd/swarm-fake-codex)
SWARM_GO_ORACLE="$oracle/swarm-oracle" \
SWARM_FAKE_CODEX="$oracle/codex-manager-fixture" \
SWARM_FAKE_CODEX_MANAGER_PROOF=1 \
cargo test --locked -p swarm discord::manager -- --ignored
```

The test starts the Go daemon with a separate socket, synthetic account metadata and a cleared environment. It verifies an installed, scoped launch receipt, an exact provider turn, the published tool's Go-authorized call proof and stale-turn refusal. No Discord credential or provider network connection is involved.

Use the same fake provider against the native Rust supervisor by building the Rust binary and selecting it with `SWARM_RUST_MANAGER_ORACLE` in place of `SWARM_GO_ORACLE`. This arm also invokes the real Rust MCP bridge, confirms a single scoped publication through synthetic Discord acknowledgements, and rejects unmanaged input and a second manager reservation.

```sh
cargo build --locked -p swarm
SWARM_RUST_MANAGER_ORACLE="$(pwd)/target/debug/swarm" \
SWARM_FAKE_CODEX="$oracle/codex-manager-fixture" \
SWARM_FAKE_CODEX_MANAGER_PROOF=1 \
cargo test --locked -p swarm discord::manager -- --ignored
```

The Rust arm retains the installed Codex workspace policy. The Go enrolled manager arm applies its explicit full-access manager policy. This fixture qualifies manager custody and the publication path. Native permission-policy parity remains open.

The agy fixture also exercises the private guild effect gate. Run both arms with
`python3 scripts/verification/rust_agy_native_input.py target/debug/swarm` and the same command with `--guild`.
The guild arm simulates permission withdrawal at the effect check. It verifies the shim refuses before sending and the same operation stays refused.

A guild worker uses connector-owned REST checks immediately before the native write. The connector seals the exact source and reviews current owner and bot grants, including private-thread membership. Relevant Gateway changes delivered during an in-flight operation cancel it locally. Discord and the provider have independent APIs. A remote permission change after the last REST response and before the native write can still race that write. A submitted or uncertain write retains its original operation ID for readback.

`hermes-0.22.5-queued.json` preserves the relevant field types from a local
Hermes v0.22.5 loopback probe of the pinned Rust lane. Session, profile,
operation and admission identifiers are redacted. In particular the epoch is
a positive number and the queued execution generation is explicitly null.

## Late mailbox runtime fixture

Build the pinned synthetic Codex provider as above, applying `codex-worker-mail.patch` and then `codex-late-mail.patch` to the private Go source. Build the candidate with `cargo build --locked --workspace`. Set `SWARM_RUST_MANAGER_ORACLE` to that exact binary and `SWARM_FAKE_CODEX` to the late-mail fixture. Use a short, private `TMPDIR` and run:

```sh
for mail_case in ordinary invalidation-wins marker-wins lost-custody; do
  SWARM_LATE_MAIL_FIXTURE_CASE="$mail_case" \
    cargo test --locked -p swarm late_worker_mailbox_through_running_shims_and_connector \
    -- --ignored --nocapture
done
```

The test creates private homes, starts an Antigravity fixture as a PTY worker before the offer, and runs the connector's dispatcher and MCP bridge against the synthetic owner and native Codex provider. The provider records each native send and delays the exact observation of a late wake. The fixture does not need an enrolled Discord bot or provider credentials.

### Anchored owner approval

Use the same pinned provider, candidate and private state described above. On macOS use the canonical path to the temporary directory and `umask 077`. Clear inherited `SWARM_DAEMON_SOCK`, `SWARM_SESSION_ID`, `SWARM_WORKER_MAILBOX_SOCKET` and `SWARM_WORKER_MAILBOX_PROOF` before running the tests.

```sh
for mail_case in proposal proposal-async proposal-stale-read proposal-edit proposal-target proposal-expiry proposal-recover proposal-before-marker proposal-handoff; do
  SWARM_LATE_MAIL_FIXTURE_CASE="$mail_case" \
    cargo test --locked -p swarm --bin swarm late_worker_mailbox_through_running_shims_and_connector \
    -- --ignored --nocapture || exit 1
done
```

The `proposal-async` case uses a loopback HTTP server to hold the parent read and the confirmation POST while a native inspect RPC and a status CLI call complete. A definitive 429 requires another verified read and the same nonce and body. `proposal-stale-read` invalidates the accepted parent before releasing the HTTP response and checks that no confirmation was posted.

The synthetic dispatcher shell executes the real request and status CLI. The connector renders the confirmation and handles the owner's Gateway reply with a synthetic Discord audience. The existing Antigravity fixture runs pending, accept and note commands from its own PTY process tree. Cases cover a changed card, target exit, proposal expiry, unacknowledged publication across restart, approval withdrawal before the send marker, and card withdrawal after the marker. The last case requires the original native admission receipt and zero resends.

## Codex quota recovery

Apply `codex-manager-quota.patch` after `codex-manager.patch` to the same fake
provider source with `git apply --unidiff-zero` and rebuild the fake binary.
Use the Rust invocation above with `SWARM_MANAGER_QUOTA_FIXTURE=1` and the
`pinned_go_owner_protocol_and_scoped_launch` test filter. The fake reports an
exact terminal quota error and a pending native request. The test checks
that the request holds retirement, the old writer exits before a same-account
successor resumes the same thread, and the failed input is retained without
replay.

## Owner input in the dispatcher terminal

Apply `codex-manager-steered.patch` after the two patches above and rebuild the
fake binary. Use the Rust invocation above with `SWARM_MANAGER_STEERED_FIXTURE=1`
and the `pinned_go_owner_protocol_and_scoped_launch` test filter. The dispatcher's
turn settles first. An Enter on the empty composer is then written through a real
terminal attachment, and the test checks that it holds Discord input only for its
grace period. The fake then reports a turn the owner typed into the dispatcher's
terminal. The test checks that the steered manager is reported but never offered
input, retires once quiet, and that a single successor resumes the same native
thread.

## Stopped, deleted and interrupted dispatchers

Use the steered fake binary above and the same Rust invocation with
`SWARM_MANAGER_RESILIENCE_FIXTURE` set to one scenario and the
`pinned_go_owner_protocol_and_scoped_launch` test filter:

- `deleted-parked`: the idle dispatcher parks, then its session is deleted.
- `killed-bound`: the bound dispatcher is killed.
- `deleted-bound`: the bound dispatcher is killed, then deleted.
- `deleted-running`: the running dispatcher is deleted, which stops it first.
- `killed-busy`: the dispatcher is killed with its turn still open.
- `killed-twice`: the successor is killed again at once. No new dispatcher may
  start until five minutes after the previous replacement.
- `backend-lost`: the dispatcher's native app-server is killed while its
  terminal keeps running. The dispatcher must stop itself and be replaced.

Append `+restart` to any scenario to restart the connector right after its
first recovery step. In every scenario a new owner DM arrives after the
failure. The test checks that exactly one successor takes it. A parked
dispatcher's successor must keep the same native thread. In `killed-busy` the
interrupted DM must stay unreplayed with one notice telling its owner.

## Ordinary worker mailbox

The text fixture launches a real Rust worker through the owner protocol. The
worker CLI queues a question, the active manager reads the bound mailbox and
replies through its authenticated tool, and the worker reads the answer back.
An exact launch retry returns the same worker, a wrong proof is refused,
and a repeated question or reply read preserves its original receipt.

Build the fake app-server from the f266 source as above, using
`codex-worker-mail.patch` instead of `codex-manager.patch`. Run the native Rust
oracle with `SWARM_NATIVE_MAIL_FIXTURE=1`, `SWARM_FAKE_CODEX_MANAGER_PROOF=1`,
and the resulting fake app-server as `SWARM_FAKE_CODEX`.

For the storage comparison, copy
`scripts/verification/worker_mail_oracle/main.go` into the pinned Go source
under the same relative path and build it there. Run
`SWARM_GO_WORKER_MAIL_FIXTURE=/path/to/oracle cargo test --locked -p swarm go_and_rust_share_worker_notes -- --ignored`.
The fixture shares one isolated bbolt file across sequential Go and Rust operations.

The native path supports worker notes and answers during the proved parent turn.
Set `SWARM_NATIVE_MAIL_FILES_FIXTURE=1` to also send a two-file completion
from the bound checkout and compare its receipt with the manager tool response.
Run `go_reads_the_exact_rust_pinned_worker_files -- --ignored` with the oracle
above to verify the original immutable bytes through Go's scoped file reader
after Rust reads the note and the checkout content changes.

Set `SWARM_NATIVE_MAIL_WAKE_FIXTURE=1` alongside `SWARM_NATIVE_MAIL_FIXTURE=1`
to close the first native turn, reopen the connector, and verify a queued
completion starts one distinct manager turn and is ingested by its MCP tool.

Set `SWARM_NATIVE_MAIL_CANCEL_FIXTURE` to `edited`, `empty` or `attachment`
to withdraw an exact still-unprepared wake and admit another owner DM. The
`prepared` mode verifies that the same scoped withdrawal retains the native
preparation, even when its turn has no observed receipt.

Set `SWARM_NATIVE_MAIL_PUBLISH_FILES_FIXTURE=1` alongside the mailbox, file,
and wake flags to publish two exact staged attachments after the source file
changes. The offline audience loses the POST acknowledgement. The connector
must reject a partial attachment observation, accept the exact gateway
receipt, and avoid a second POST.

Set `SWARM_NATIVE_MAIL_PARK_FIXTURE=1` alongside `SWARM_NATIVE_MAIL_FIXTURE=1`
to prove the old manager and its backend exit while a delegated worker stays
live. The worker queues its completion with the connector closed. A fresh
connector reloads the checkpoint, resumes the exact native conversation under
a new session incarnation, ingests the completion, and confirms its reply. This
fixture requires the app server to load the saved native thread before the
resumed terminal attaches, and emits no new thread-started notification.
