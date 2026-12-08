# Late worker mailbox verification

Local qualification on 2026-12-07 used the isolated branch `feature/link-existing-worker-mailbox` at base `a747ae380fd3dd83fde3a209abf6b7bcd5a90d25`. The approved plan SHA-256 was `61e57e01968ac46a70bcb8c8bd6d78cced0656ce6c727a43166a45c24c3cd156` before implementation and after verification. Neon, Astra and Sol approved that revision. Beads issue `agents-tracker-weqf` remains open for the dispatcher. [Approved plan](../specifications/late-worker-mailbox.md)

## Local gates

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | Pass |
| `cargo build --locked --workspace` | Pass |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | Pass |
| `cargo test --locked --workspace` | 340 passed, 0 failed, 28 opt-in tests ignored by default |
| `python3 scripts/verification/test_release_rust.py` | 5 passed |
| `python3 scripts/verification/rust_agy_native_input.py "$candidate"` and the same command with `--guild` | Both passed native registration, exact delivery, daemon recovery and ambiguous non-replay |

The workspace run used a short, private `TMPDIR`, an isolated Cargo target directory, offline dependencies and cleared inherited live Swarm selectors. The first workspace run inherited `SWARM_DAEMON_SOCK` and failed the existing Go cutover test with a conflict against its isolated fixture binding. The isolated run passed that test.

## Isolated native witnesses

Built the synthetic Codex provider from Go reference `f26648d69086e329132ac7849954d2f29a895387` with the two mailbox fixture patches. The candidate ran the actual supervisor, both shims, Antigravity PTY worker tool shell, private MCP bridge, connector admission loop and durable stores on macOS arm64. The DM audience and provider service were synthetic. [Fixture setup and commands](../../crates/swarm/tests/fixtures/discord/README.md#late-mailbox-runtime-fixture)

Ran `cargo test --locked -p swarm --bin swarm late_worker_mailbox_through_running_shims_and_connector -- --ignored --nocapture` once per case below with its corresponding `SWARM_LATE_MAIL_FIXTURE_CASE`. Each case passed one test.

| Case | Observed result |
| --- | --- |
| `ordinary` | The PTY worker ran before the offer and rejected a pre-accept note, a copied-environment sibling and a wrong discussion. The connector refused a swapped incarnation and an offer from an unrelated owner DM. Attempt replay kept its receipt. The delayed source response and occupied effect lock left the operation pending. The runtime recorded one question wake and its verified answer, one completion wake after a same-root supervisor restart, and one completion wake after a separate acceptance while parked and a verified same-thread manager replacement. Worker and shim PID and birth records matched through restart and replacement. Revocation denied a new note and retained the admitted answer receipt. The full trace contained seven native sends. |
| `invalidation-wins` | The connector committed the exact revision invalidation ahead of the late handoff. The shim wrote no possible-send marker and sent no note. Recovery preserved the unrelated prior fence and admitted the following owner DM. The trace contained two ordinary native sends. |
| `marker-wins` | The late send crossed the marker before source invalidation. The connector restarted with the same binding and held the original operation until the exact nonce, thread and turn were observed. It preserved that admission and then admitted the following DM. The trace contained four native sends, including one late wake. |
| `lost-custody` | Killing the bound manager shim and fixture backend without an authenticated exit preserved the possible-effect evidence and original fence. The next DM stayed prepared. The trace stayed at three native sends with zero resends, replacement launches or later DMs. |

The pre-effect probe held the real ledger writer while the live Codex shim reserved its semantic fence. The shim durably prepared the late intent and returned before writing the possible-send marker. Restarting the connector produced an exact rejection, released that fence and admitted an unrelated DM. The receiver never saw the failed note.

## Compatibility and queue checks

- The workspace suite covered the hello-only negative controls for an older or unproved same-UID custom socket peer, normal legacy receipts, exact DM text and source revision, observed edit and bulk deletion, competing offers, concurrent acceptance and revocation racing worker IPC. The queue test admitted 133 unread notes against a 128-slot late queue without involving a manager read.
- Ran the pinned Go reader against a database whose first write was a late grant. It saw an empty legacy pending queue while Rust retained the late note. Two further Go/Rust comparisons passed the legacy note, reply, ordering and immutable file receipt checks. The three ignored filters were `old_go_reader_sees_an_empty_legacy_queue_after_a_late_first_write`, `go_and_rust_share_worker_notes_answers_and_pending_order` and `go_reads_the_exact_rust_pinned_worker_files`.
- The native Rust spawn mailbox fixture passed `pinned_go_owner_protocol_and_scoped_launch` with `SWARM_NATIVE_MAIL_FIXTURE=1` and `SWARM_NATIVE_MAIL_WAKE_FIXTURE=1`. It kept the existing spawn question, reply and wake path through the pinned synthetic Codex provider.

## Open release gates

The private installed-archive trial with real Discord, personal Codex and Antigravity accounts remains open. The macOS result covers the actual Unix peer route under fixture providers. The native Linux fixture witness for the later candidate is recorded below. [Linux verification](#native-linux-verification) The local `cargo check --locked --workspace --target aarch64-unknown-linux-musl` stopped in `ring` because `aarch64-linux-musl-gcc` was unavailable.

Archive freeze and target builds, installed media and terminal smoke tests, signing, Gatekeeper and public distribution verification remain with the release owner. [Release runbook](../operations/rust-preview-release.md)

## Dispatcher CLI and anchored owner reply

Local macOS verification on 2026-12-08 used the feature branch based on Rust 1.0.9 at `2dab7bc01498dcf2603d666ec499aeea0b23975d` (Beads `mbux-uo3`). The dispatcher shell received a per-incarnation credential scoped to the proposal endpoint. The worker was already running before the CLI requested its mailbox. The connector processed the approval as a control reply and retained the admitted request turn as the wake parent. It freshly checked the request source, connector confirmation and owner reply. The original exact-command path remained separately available.

| Native fixture cases | Observed outcome |
|---|---|
| `proposal`, `proposal-expiry`, `proposal-target`, `proposal-edit` | Wrong dispatcher credential, author, channel, reference, changed target arguments and edited approval produced no grant. A changed card, expired proposal or exited target could not issue. A fresh anchored approval yielded one text-only attempt. The worker discovered and accepted it through its own proved PTY shell. |
| `proposal-recover` | The synthetic audience received the confirmation and withheld the POST acknowledgement. After restart the original nonce and card observation recovered it. Request replay preserved the original receipt, acceptance deadline and current attempt. |
| `proposal-before-marker`, `proposal-handoff` | A staged approval invalidation beat the native send marker and produced zero worker-note sends. A card deletion after the marker retained the original admission across restart with exactly one worker-note send. |
| `ordinary`, `invalidation-wins`, `marker-wins`, `lost-custody` | All four previous late-mail cases passed, including the legacy exact offer/revoke, supervisor restart and manager replacement. |
| Spawn and compatibility | `pinned_go_owner_protocol_and_scoped_launch` passed with the native spawn/mail-wake flags. `old_go_reader_sees_an_empty_legacy_queue_after_a_late_first_write` passed with the pinned Go reader. |

The required gates passed: `cargo fmt --all -- --check`, `cargo build --locked --workspace`, `cargo clippy --locked --workspace --all-targets -- -D warnings`, and `cargo test --locked --workspace` (348 passed, 0 failed, 28 opt-in tests ignored by default).

The test setup used offline builds, a canonical private temporary path, `umask 077`, and cleared inherited Swarm session/mailbox selectors. Early runs with the noncanonical macOS temporary path failed path-custody assertions; an early ordinary fixture also reported a private-file refusal. The canonical private reruns passed. The Discord audience and providers were synthetic. Real Discord client rendering and installed-provider qualification remain external gates. The Linux peer path is covered below. [Reproduction commands](../../crates/swarm/tests/fixtures/discord/README.md#anchored-owner-approval)

### Proposal network delays

The review follow-up to `1792a863` (Beads `mbux-7iw`) moves the Discord read and confirmation POST off the connector tick. In the macOS native `proposal-async` fixture, the loopback HTTP server withheld the parent response until an authenticated inspection returned the worker incarnation. It then withheld the POST response until the status CLI returned the durable `sending` claim. A 429 repeated the verified read and the exact nonce and body. A later 429 arriving after the Gateway confirmed the card left the confirmation intact. In `proposal-stale-read`, invalidating the parent before releasing the HTTP response produced a withdrawn proposal and zero POSTs. [Fixture commands](../../crates/swarm/tests/fixtures/discord/README.md#anchored-owner-approval)

The locked build, formatting check and strict workspace Clippy passed. The initial workspace run saw one scheduler quota-fallback assertion fail. It passed in isolation, and the complete workspace rerun in fresh private state with `RUST_TEST_THREADS=2` passed 348 tests with 28 opt-in tests ignored.

All nine proposal cases, the four original late-mail cases (`ordinary`, `invalidation-wins`, `marker-wins`, `lost-custody`) and the native spawn/wake fixture passed on the correction.

## Native Linux verification

On 2026-12-08, `tf_nathan` ran the pushed source `3900a51a7cfc7e48c4fdaa0501cc4defa4f30967`, tree `d5bb2774fc06d69831173546ba3208099f1ebc25`, in a clean private checkout at `/dev/shm/mbq.bvOG5c/src`. Ubuntu 22.04.5 LTS x86_64 ran kernel `5.15.0-203-generic` with glibc 2.35, rustc and Cargo 1.99.1, GCC 11.4.0 and Go 1.26.0. Both builds were offline. The fake Codex binary used Go reference `f26648d69086e329132ac7849954d2f29a895387` with `codex-worker-mail.patch` followed by `codex-late-mail.patch`. [Fixture commands](../../crates/swarm/tests/fixtures/discord/README.md#late-mailbox-runtime-fixture)

Each final gate used a fresh PID and network namespace, loopback only, a private home and fresh socket and temporary directories. The launcher preserved host file ownership and dropped to UID/GID 1000 with zero effective capabilities before running commands. The runner cleared the environment, explicitly applied and checked `umask 077`, and used `RUST_TEST_THREADS=2`. Production Swarm, credentials and services were outside the run.

| Final gate | Result |
|---|---|
| `cargo build --locked --workspace` and pinned fixture build | Both passed |
| `cargo test --locked --workspace` | 347 passed, 0 failed, 28 ignored by default |
| Proposal cases | 9/9 passed: `proposal`, `proposal-async`, `proposal-stale-read`, `proposal-edit`, `proposal-target`, `proposal-expiry`, `proposal-recover`, `proposal-before-marker`, `proposal-handoff` |
| Original late-mail cases | 4/4 passed: `ordinary`, `invalidation-wins`, `marker-wins`, `lost-custody` |
| Ordinary spawn/wake | `pinned_go_owner_protocol_and_scoped_launch` passed with the native mail and wake flags |

**Earlier exception.** The initial user namespace mapped host-owned root paths to UID 65534 and failed the ownership checks. After preserving host ownership, the workspace and 13 of 14 native cases passed. In that run the launcher used its default `0022` umask. `marker-wins` exited 101 after 4.04 seconds at `crates/swarm/src/discord/manager.rs:1952`: `manager_input_status: state file is not a private regular owner file`. Five fresh untraced repeats with that launcher passed on the identical binaries. The complete final run above also passed. The failing check covers type, permissions, owner and link count; the log does not identify which predicate failed. The cause remains unconfirmed. A separate metadata-traced probe printed a passing test result but its tracer required termination afterward (wrapper exit 137); it is excluded from the gate counts.

**Retained evidence.** On `tf_nathan`, `/home/ubuntu/data/mailbox-linux-3900a51a.29X5Uv/qualified/` holds the runner, commands, individual logs, environment, source and binary hashes, `status.tsv`, `counts.tsv` and `SHA256SUMS`. The manifest SHA-256 is `3952a2c29a04931828fcc29313328a2f4b5cf510fee34e3d2b45e130689ac01c`. The sibling `host-uid/marker-wins.log` and `host-uid/marker-repeats/` retain the intermittent failure and repeats. The Linux candidate SHA-256 is `fcc73a239b7624f08168f0ea71826c236d18d1394bcee68d3571fb5d2e244957`; the synthetic provider SHA-256 is `5b37c4d57e933cf33bebd9a8a85ed97615e3951bcaf28fab9426dcc027022a73`. Live trial and packaging remain separate gates.
