# Worker mailbox verification

Run from the Rust checkout with Go 1.26 or newer, the shared Go cache and
at least 1 GiB of disposable space. The two pressure tests run serially.
They create private, synthetic mailbox roots and remove them on success.

```sh
fixture=$(mktemp -d)
git archive f6b0dfd514b4bf7dd08bef7202530981d984d253 -- \
  go.mod go.sum internal/workermail internal/protocol/schema internal/status |
  tar -C "$fixture" -xf -
mkdir -p "$fixture/cmd/worker_mail_oracle"
cp scripts/verification/worker_mail_oracle/main.go "$fixture/cmd/worker_mail_oracle/"
(cd "$fixture" && go build -mod=readonly -o worker_mail_oracle ./cmd/worker_mail_oracle)
SWARM_GO_WORKER_MAIL_FIXTURE="$fixture/worker_mail_oracle" \
  cargo test --locked --bin swarm -- --ignored --test-threads=1 --nocapture \
  file_capacity_after_settlement compacted_fixture \
  go_reads_the_exact_rust_pinned_worker_files \
  go_and_rust_share_worker_notes_answers_and_pending_order \
  old_go_reader_sees_an_empty_legacy_queue_after_a_late_first_write
```

The first workload fills a mailbox, expires settled receipts, then retries
file admission. The copy workload keeps one pinned file. It opens the
fixture read-only, uses the reference's bbolt to create a separate copy
and compares all keys, bytes and bucket sequences after reopening. Both
readers check the retained file. Rust verifies that the copy rejects the
old inode identity, then admits another attachment in the copy.

The oracle has no switch or replacement step. A successful copy leaves
the source allocated. Existing Discord intents can require that original
inode even before a publication pin appears in the mailbox.
