# Discord outbox retention

Branch `fix/discord-outbox-retention`, base `c831a680` (Swarm Rust 1.0.21).

## Incident, 2026-12-18

The personal connector ledger `rust-text-v1.json` reached 1,048,136 bytes. That is 1,048,135 bytes of JSON plus a newline, against a 1,048,576 byte cap, so 440 bytes were left. The ledger was still readable. The next admission of an owner DM failed with `Discord inbox reached its storage limit`, and every later write failed the same way. The operator copied the ledger to `rust-text-v1.json.before-prune-20261218` and pruned the live file by hand to 52 outbox rows.

The backup has these sections:

- outbox: 808,900 B, 244 rows. 235 are ordinary publications, every one final, and 9 are `manager_notice` rows. All rows are `sent`, and every source message is `accepted`.
- messages: 137,610 B, 55 rows.
- manager: 101,334 B, with `input` null, no activation hold and no handoff, at generation 89.

## Root cause

`Inbox::write_locked` refused any write that would reach `MAX_STORE_BYTES` (`1 << 20`), but nothing ever removed a settled outbox row. Each completed turn left its publications in the ledger permanently. About 3.3 KB per row accumulated until the cap was reached, and after that the connector could no longer admit, observe or settle anything.

## Fix

The binding design is the final retention verdict for Design A, which retires whole settled outbox rows. The files are:

- `crates/swarm/src/discord/receipt_retention.rs`: the new pure function `retire_settled_publications(next: &mut Value, now: u64)`. It is mounted with `#[path]` beside `receipt_quiet.rs`.
- `crates/swarm/src/discord/receipt.rs`: only `write_locked` changes. When the candidate's serialized size is at least `RETAIN_ABOVE_BYTES = MAX_STORE_BYTES / 2`, it retires settled rows and measures the size again. If the ledger still reaches the cap, the error names the section sizes, for example `Discord inbox reached its storage limit (messages N B, outbox N B, manager N B)`.
- `crates/swarm/src/discord/receipt_reply_notice.rs`: `WINDOW_MS` becomes `pub(super)`. The test helpers `accept_partial` and `advance` are shared with the retention tests.

A row is removed only when all of the following hold:

| Rule | Condition |
|---|---|
| R1 | The row is `sent`, has a snowflake `message_id`, has no `retry_at` and carries an evidence flag, and `verify_publication` passes. Its kind is one this build knows: none (an ordinary publication), `manager_notice`, `unverified_reply` or `manager_activation_hold`. A row of any other kind is kept, because `verify_publication` validates it as an ordinary publication and its readers are unknown. |
| R2 | The row is not named in `input.publication_nonces`, `input.final_nonce` or `manager.activation_hold.notice_nonce`. |
| R3 | The row is not part of the current input: its source differs from the input's source, and its turn differs from the input's turn. |
| R4 | The source message exists and is `accepted`, `withdrawn` or `rejected`. |
| R5 | The source's quiet watch is not live. A live watch has an accepted source and a non-null `quiet` proof, and either `quiet_at` is null or an `unverified_reply` row for the source is not yet `sent`. |
| R6 | An `unverified_reply` row is retired only when `now - completed_at >= WINDOW_MS`. If the clock moved backwards, the row is kept. |
| R7 | A `manager_activation_hold` row is retired only after its activation has ended, meaning its generation or `launch_operation` differs from the manager's. |

These parts are not touched:

- `messages` and the whole `manager` value, so manager snapshot comparisons in callers still hold.
- The consent floors and cursors.
- `Inbox::open`.
- The schema version, so 1.0.21 can still open a compacted ledger.

The follow-ups in section 7 of the design are out of scope.

## Failing-first evidence

Tests 1 to 9 live in `receipt_retention.rs`. Pinning test 10 lives in `dispatcher.rs`. Two red runs were recorded.

Step A wrote the tests with no implementation. The build failed only on the missing items:

```
error[E0425]: cannot find value `RETAIN_ABOVE_BYTES` in this scope
error[E0603]: constant `WINDOW_MS` is private
error[E0425]: cannot find function `retire_settled_publications` in this scope
error: could not compile `swarm` (bin "swarm" test) due to 10 previous errors
```

Step B added signature-only no-op stubs and left `write_locked` unchanged. All nine tests then failed on their first assertion that depends on retention:

```
incident_shaped_ledger_recovers_on_the_next_admission ... FAILED
  Err: "Discord inbox reached its storage limit"
storage_limit_error_names_section_sizes_when_nothing_is_retirable ... FAILED
  Discord inbox reached its storage limit
retention_keeps_every_publication_of_the_current_turn ... FAILED
  assertion failed: inbox.publication(&settled).is_null()
retention_keeps_quiet_partials_until_the_watch_ends ... FAILED
  assertion failed: inbox.publication(&nonce).is_null()
unverified_reply_retires_exactly_at_the_window ... FAILED
  assertion failed: next["outbox"][&keys[1]].is_null()
test result: FAILED. 0 passed; 9 failed
```

Pinning test 10, `retired_publication_of_a_finished_turn_cannot_be_republished`, asserts that the finished turn's row is `sent` when the ledger is opened and is retired by the next write (`set_manager`). A replayed `publish` call from that turn is then refused with `manager publication belongs to another turn`, the ledger bytes are unchanged, and no publication is pending. The refusal itself comes from the native turn check, which runs before any outbox lookup, so it held before the fix as well.

A mutation check removed each predicate in turn and ran the 188 `discord::` tests. The results after the review fixes:

| Mutant | Killed by |
|---|---|
| R1 `state == "sent"` removed | `retention_keeps_unsettled_and_unverifiable_rows` (an `uncertain` row with a valid `message_id` and `rest_acknowledged`) |
| R1 snowflake check removed | same test (`message_id` `"0401"`) |
| R1 `retry_at` check removed | same test (`retry_at` set) |
| R1 evidence flags removed | same test |
| R1 `verify_publication` removed | same test (tampered digest) |
| R1 unknown kind retired | same test (`kind` `"future_kind"`, digest recomputed, `verify_publication` passes) |
| R2 removed, or only its hold clause removed | `retention_keeps_notices_of_the_live_activation` |
| R3 removed, or either of its clauses removed | `retention_keeps_every_publication_of_the_current_turn` |
| R4 removed | `retention_keeps_a_sent_notice_while_its_source_still_waits` |
| R5 removed, or its unsent-notice clause removed | `retention_keeps_quiet_partials_until_the_watch_ends` |
| R6 and R7 (`expired`) removed | three tests |
| Retention disabled in `write_locked` | five tests, including pinning test 10 |
| Retention run on every write | `small_ledger_keeps_its_settled_publications` and four others |
| R2 `final_nonce` clause removed | survives |

The `final_nonce` mutant survives because the clause cannot be reached on its own. `turn_publications`, which `Inbox::open` enforces, requires every row named by `publication_nonces` or `final_nonce` to share the input's `source_id` and `turn_id`, so R3 already keeps it. The clause stays as defense in depth, as the design specifies.

## Gates

All four gates were rerun after the review fixes, with the same results.

| Command | Result |
|---|---|
| `cargo build --locked --workspace` | ok |
| `cargo fmt --all -- --check` | ok |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | ok, 0 warnings |
| `cargo test --locked --workspace` | ok: 515 passed and 31 ignored in the `swarm` binary, plus 19 integration tests passed |

The `discord::` subset passed with 188 tests and 22 ignored.

The workspace tests ran with the ambient `SWARM_*` variables unset. In a shell inside a live Swarm session, `upgrade::go_cutover::tests::bound_writers_follow_the_active_launcher_and_invalidate_rollback` fails with `SWARM_DAEMON_STATE conflicts with the Go cutover binding`. That failure comes from the environment and is unrelated to this change.

## Review outcome

Two reviewers reported five findings. Each one was checked against the code first.

1. Pinning test 10 never established that the row was retired (two reports). **Confirmed and fixed.** With retention disabled, the test still passed. The test now asserts that the row is `sent` before `set_manager` and absent after it. With retention disabled it fails at `assertion failed: inbox.publication(&nonce).is_null()`.
2. Unknown publication kinds could be retired, contrary to R1. **Confirmed and fixed.** `verify_publication` falls through to ordinary validation for any kind it does not recognise, and the `_ => true` arm retired the row. The new unknown-kind row in `retention_keeps_unsettled_and_unverifiable_rows` failed first. The arm now retires only a missing kind (`null`) or `manager_notice`, and any other kind is kept.
3. `small_ledger_keeps_its_settled_publications` captured its baseline after the first save. **Confirmed and fixed.** The test now asserts that the baseline still holds the `sent` row. With retention run on every write, it fails at that assertion.
4. The mutation claim in this document was wrong. **Confirmed and fixed.** The `state == "sent"`, snowflake and `retry_at` guards were each unpinned, and an `uncertain` row with a valid `message_id` and an evidence flag is accepted by `Inbox::open`. Three rows were added to `retention_keeps_unsettled_and_unverifiable_rows`, each differing from a retirable row in one R1 condition only. The mutation table above replaces the old claim.

No existing assertion was removed or weakened.

## Backup replay

The backup was copied into a new private temporary directory. The original file was never opened for writing, and its SHA-256 `c15d5622...3a073967` was unchanged afterwards. The ignored test `replay_one_save_on_a_copied_ledger` opened the copy with a `Config` built from the ledger's own identity and performed one `save`:

```
SWARM_RETENTION_REPLAY_DIR=<copy dir> cargo test --locked -p swarm --bin swarm \
  replay_one_save_on_a_copied_ledger -- --ignored --nocapture
bytes 1048136 -> 239238, outbox rows 244 -> 0
```

`messages` (137,610 B) and `manager` (101,334 B) were byte-for-byte unchanged, and the compacted copy reopened cleanly. The result matches the design's estimate of about 239 KB.
