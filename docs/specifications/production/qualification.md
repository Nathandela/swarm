# P2 · 1.1.1 production qualification

This is a test and repair contract. The result belongs in a separate dated verification record. The [Rust qualification contract](../rust-migration/qualification.md), [performance history](../../verification/rust-m11-development.md) and [release runbook](../../operations/rust-preview-release.md) govern every applicable earlier release. P2 adds sustained multi-day proof across the integrated changes. A 1.1.1 result cannot retroactively qualify 1.0.16.

## Freeze and isolate

1. Identify the candidate by full source revision, dependency locks, release binary, helper and fixture hashes. Compare against the prior shipped Rust version for regressions. Use the [pinned Go references](../rust-migration/reference-checks.md) for retained behavior. Record divergence from a reference separately from change since the last Rust release.
2. Use native macOS arm64 and Linux x86_64 hosts for timing, process semantics, scheduling and soak. Run the signed package on all four supported OS and architecture combinations. Record translation, container or guest use. Require physical hardware evidence for hardware-specific timing claims. Never infer live calls from a local receiver.
3. Give each arm an owner-only fresh root with independent install, state, private provider homes, user configuration, working trees, locks, sockets, timer names, endpoint IDs and logs. Set a minimal environment including timezone, locale, TERM and private PATH. Verify the expected endpoint and empty roster before issuing work. Reuse the [PTY guard](../../../scripts/verification/parity/README.md) and native fixture guards. Deny host writes outside the root and deny external network access. For loopback models verify allowed local ports and denied egress before launch. Keep real accounts, production timer labels, services and active Swarm installations outside every synthetic trial.
4. Start a watchdog outside the driver. Bind each process to PID, kernel birth, executable and expected parent or registered detached ownership. Check those identities before sampling or terminating. Never signal a PID based on its command line alone. Limit SIGKILL to proved fixtures. Whole-namespace crash tests require the isolated Linux launcher and a reaping init. Require no owned process, listener, socket, lock holder, timer registration or scheduled callback left after cleanup. Keep the cleanup ledger on a separate writable volume for quota or disk-full trials.
5. Before candidate measurements, freeze the host envelope, reference runs and thresholds. Record OS build, cores, memory, mount type, free blocks and inodes, process and descriptor limits, thermal state, other workload, native tool versions, terminal geometry and clock offsets. Use three independent control passes for additional metrics. For an upper-bound measurement with no tighter existing limit, take the largest control p95 plus the larger of one observed control range or 10% of the largest control p95. Store the resulting absolute limit before opening the candidate results. Keep independent per-host budgets. A noisy or missing control blocks the comparison.

## Existing qualification entry points

Run from the checkout with Python assertions enabled inside the isolated environment above. The schedule catalog and provider banner fixtures stage a private executable and use the PTY guard. The catalog fixture uses a private HOME, disables global and system Git configuration and initializes a repository without inherited templates. Set `GO_BIN`, `CANDIDATE`, `TEST_BIN` and `FAKE_CODEX` to absolute paths. Use the full source hashes, the same-source optimized Rust unit test executable for `TEST_BIN`, the [schedule fixture pin](../../verification/rust-schedules.md) for `FAKE_CODEX`, a fresh private evidence directory `OUT` and a short canonical scratch parent `TMPDIR`. Check all tool and fixture prerequisites before starting. The full performance command requires a quiet host. Use `--smoke` without `--quiet-host` only for calibration.

```sh
set -eu
V=scripts/verification
python3 -B "$V/parity/test_parity.py" "$GO_BIN"
python3 -B "$V/parity/swarm-parity" run --reference "$GO_BIN" --candidate "$CANDIDATE" \
  --scenario terminal.fixture.attach --seed 194 --output "$OUT/attach.json"
python3 -B "$V/parity/test_board.py" --supervisor "$CANDIDATE" --board "$CANDIDATE"
for mode in cycle touch-back board-regressions automations
do
  python3 -B "$V/parity/test_board.py" --supervisor "$CANDIDATE" --board "$CANDIDATE" "--$mode"
done
python3 -B "$V/parity/test_board.py" --supervisor "$CANDIDATE" --board "$CANDIDATE" \
  --terminal-restore --tmux "$(command -v tmux)" --restore-evidence "$OUT/restore.json"
python3 -B "$V/schedule_catalog.py" "$CANDIDATE"
python3 -B "$V/parity_provider_versions.py" "$CANDIDATE"
python3 -B "$V/test_pressure.py"
python3 -B "$V/pressure.py" --candidate "$CANDIDATE" --candidate-sha256 "$CANDIDATE_DIGEST" \
  --scratch "$TMPDIR" --smoke --out "$OUT/pressure-smoke.json"
python3 -B "$V/pressure.py" --candidate "$CANDIDATE" --candidate-sha256 "$CANDIDATE_DIGEST" \
  --scratch "$TMPDIR" --smoke --driver-exit --out "$OUT/pressure-death.json"
for sessions in 10 50 64 100 250
do
  python3 -B "$V/pressure.py" --candidate "$CANDIDATE" --candidate-sha256 "$CANDIDATE_DIGEST" \
    --scratch "$TMPDIR" --sessions "$sessions" --out "$OUT/pressure-$sessions.json"
done
python3 -B "$V/parity_schedule.py" --candidate "$CANDIDATE" --provider "$FAKE_CODEX"
python3 -B "$V/parity_schedule.py" --candidate "$CANDIDATE" --provider "$FAKE_CODEX" --probe-timeout
python3 -B "$V/parity_schedule.py" --candidate "$CANDIDATE" --provider "$FAKE_CODEX" --reap-recovery
python3 -B "$V/m11_performance.py" --reference "$GO_BIN" --reference-source "$GO_SHA" \
  --candidate "$CANDIDATE" --candidate-source "$SOURCE_SHA" --scratch "$TMPDIR" \
  --reference-sha256 "$GO_DIGEST" --candidate-sha256 "$CANDIDATE_DIGEST" \
  --out "$OUT/external.json" --quiet-host
python3 -B "$V/m11_performance.py" --reference-kind rust --reference "$BASELINE" \
  --reference-source "$BASELINE_SHA" --reference-sha256 "$BASELINE_DIGEST" \
  --candidate "$CANDIDATE" --candidate-source "$SOURCE_SHA" --scratch "$TMPDIR" \
  --candidate-sha256 "$CANDIDATE_DIGEST" --out "$OUT/rust.json" --quiet-host
python3 -B "$V/m11_post_dial.py" --candidate "$CANDIDATE" --candidate-source "$SOURCE_SHA" \
  --candidate-sha256 "$CANDIDATE_DIGEST" --test "$TEST_BIN" --test-sha256 "$TEST_DIGEST" \
  --scratch "$TMPDIR" --out "$OUT/post-dial.json" --quiet-host
```

Use the prior installed Rust executable for `BASELINE`, full source revisions for `*_SHA` and the expected executable SHA-256 values from independently verified release or optimized-build receipts for `*_DIGEST`. The default reference decoder reads Go metadata. With `--reference-kind rust` both arms read Rust metadata while preserving distinct labels. Repeat each external comparison with `--candidate-first` and a fresh output path to reverse echo, idle and paint order. Both harnesses require all digest pins and `--quiet-host` for a pass. Reject missing samples, incomplete cleanup, or a result marked calibrated, even when the process exits successfully.

## Timing and interaction

Run benchmarks serially on idle hosts without builds, screen recording or pressure injection. Alternate arm order. Report nearest-rank p50, p95, p99, maximum, all timeouts and the original samples in monotonic time. Keep initial OS launch, fresh dashboard against an existing owner, post-dial render, warm attach and steady state separate.

| Path | Workload | Pass condition |
| --- | --- | --- |
| Startup | Start with no owner, then a warm owner, then delay one executable probe and fail another. Time process launch, socket hello, subscription, roster, first complete grid and settled provider list separately. | No duplicate owner. First complete public PTY paint of 50 distinct workers in 25 fresh board launches at 120 × 200 has p95 below 100 ms. The optimized post-dial trial must independently meet 100 ms. Delayed probes preserve focus, typed prompt and enabled choices. |
| Input and detach | 64 warmups then 1,000 exact line echoes. Drive bracketed paste, Ctrl+Q, bare Escape, mouse press followed by resize and release, then 100 attach cycles. Repeat 8 quiet detachments on tmux. | Echo p95 below 10 ms. Worker observes each intended byte once. Same worker birth across cycles. Terminal flags, cursor and quiet grid restore within two seconds each time. |
| Idle | Daemon and exactly three live shims for 60 seconds. Separately render a hidden worker at 80 × 24 and 120 × 24. | Aggregate CPU at most 5% of one core. No idle spinner paint in 2.1 seconds on the compact board. Only elapsed-time changes on the wide board. Visible animation resumes after scroll. |
| Scale | Real fixture sessions at 10, 50 and 64. Exercise the 65th attempt and one slot released. Use two and five independent 50-worker owners for 100 and 250 on a provisioned host. Separately seed 3, 100, 1,000 and 3,000 synthetic rows at 160 × 48 and verify 200 alternating selections per case. | Preserve the 64-live-session limit including retained Go sessions. Reject the excess attempt without a worker or workspace leak. Verify every selected qualified ID, endpoint routing and latency envelope. Report synthetic rows and aggregate workers separately. |
| Backpressure | Replay numbered ANSI, combining and wide glyph output in 64 KiB bursts. Pause one subscriber for 30 seconds while another session receives numbered input. Reconnect, request snapshot and resize. Repeat with the board gone. | A slow consumer cannot block a healthy peer. Require a complete final grid, or explicit stream gap followed by a verified snapshot. Never silently skip a committed operation or mix sessions. Measure queue high water, drain time and tail latency against controls. |

## Fault matrix

Run each timing-sensitive lifecycle scenario with at least 100 shuffled, recorded seeds per OS. Include barriers immediately before and after each durable commit, send, acknowledgement and handover. Repeat a failure with the original seed and fresh roots. Save the shortest failing event sequence and both the failing and repaired receipt. A passing retry alone leaves a correctness failure open.

| Boundary and implementation | Fault | Independent evidence required |
| --- | --- | --- |
| `board.rs`, `board/launch.rs`, `providers/mod.rs` | Delay discovery, replace the executable between discovery and launch, exhaust read-only retries, reorder responses. | Compare selection, input log and launch receipt. Recheck identity before effects. A failed version check cannot reserve or launch a worker. |
| `shim.rs`, `ipc/wire.rs`, `supervisor/session.rs` | Kill owner, driver or one worker separately. Fragment frames, stall output, close a socket mid-frame, saturate the writer probe, reuse a PID with a different birth. | Observe the actual worker, subscription generation, terminal modes and lease. Retain ambiguous custody. Reject oversized or torn frames without cross-session delivery. |
| `schedule/calendar.rs`, `store.rs`, `engine.rs`, `supervisor/scheduling.rs` | Concurrent ticks, DST gap and fold, rewind, missed wake, two jobs targeting one checkout, stale edit, lost launch reply, delayed final receipt and interrupted projection. | Check occurrence, attempt, revision, active index, native prompt and final summary. One effect per admitted operation. A verified fallback preserves prior work. Ambiguous launch or delivery holds its reservation. Reap only the proved stopped worker. |
| Catalog, mail, receipt, workspace and upgrade writers | Inject ENOSPC, short write, sync failure and process death around temporary file creation, rename and directory sync in a quota-controlled fixture. Substitute a symlink and change file identity before a cleanup commit. | On reopen see either the prior verified state or a complete committed successor. Preserve unacknowledged effects, pinned files, user work and the last working route. Repeat recovery twice to prove idempotence. |
| Agent, dispatcher, scheduling and voice overlap | Reconnect a linked thread during a worker completion, swap provider during a pending decision, interrupt speech during upgrade or loss of consent. | Compare the native effect log, receiver, voice frame sequence and fresh client's roster. No old generation can speak or publish. Apply the [continuity](continuity.md), [Discord](discord.md) and [voice](voice.md) gates independently. |

## Provider qualification

For Claude Code, Codex, agy, Hermes and OpenCode, discover each role's supported floor and capabilities in `crates/swarm/src/providers/`. Record binary hash and version for a known-good pin, floor, first unsupported version and installed successor. Exercise unsupported or missing capabilities as explicit refusals. Use synthetic banners to cover malformed, prerelease and timeout cases. A synthetic banner cannot prove a native version works.

Reapply the native matrix when an executable hash changes, before recommending that version. Run Claude hook and permission ordering, Codex App Server identity and terminal receipts, agy ACP and classic input, Hermes owner binding and shared viewer survival, OpenCode SSE gap recovery and typed decisions. Include scheduled roles and manager roles only where advertised. For each admitted route prove a fresh launch, exact input, interruption, disconnect, owner restart, resume of the same native conversation, single effect after exact replay and a clean stop. Keep any unsupported route disabled. Separate fixture proof, actual executable with loopback inference and designated hosted tests in the ledger.

## Endurance and accounting

Use the [native queue instructions](../../../scripts/verification/opencode-rust/README.md) to stage each root separately. The existing `queue.py` accepts `--stage 1h`, `--stage 24h`, `--stage 72h` for native OpenCode and `--mixed` for the distinct real-time 24-hour mixed workload. The mixed arm needs its own Codex fixture and Claude stand-in. Keep the native stage and the mixed stage distinct. A 90-second mixed calibration must first prove a real minute completion and complete cleanup. Final qualification includes a 72-hour native run and a multi-day mixed run on both OS families. Extend the mixed queue to accept an explicit 72-hour stage before running it, retaining its current 24-hour default and scaling free-space checks. Test that unsupported stage combinations fail before spawning. Never concatenate short runs into one continuous result.

Each real hour includes active output, a detached idle worker, a blocked subscriber, attach/resize, one restart and replay, worker completion, a private Discord delivery, cleanup and a return to the same idle population. Preserve the native queue's stricter cadence. Independently exercise one full day of real native user-manager calendar firings with disposable labels. Reconcile every expected minute against the clock trace, missed-run policy, receipt ledger and final workspace. Preserve stopped-session history where the contract requires it. Reproduce the [earlier missing terminal receipt, probe timeout and scratch exhaustion](../../verification/rust-m11-development.md) as negative controls.

Use `opencode-rust/processes.py` for CPU, RSS, descriptors, threads and I/O. An independent sampler must collect data before ramp, every five seconds during resource trials, on lifecycle boundaries and 60 seconds after drain. Keep the queue heartbeat cadence separate from that sampler. Keep per-role measurements for owner, shim, board, connector, media and provider children. Track RSS sum separately from physical memory and label sampled peaks. Count logical and allocated bytes, files and inodes per store with hard links deduplicated. Separate mandatory history from reclaimable scratch. Require [resource limits](resources.md) and the stricter frozen control envelope. Post-drain processes, descriptors and threads return to the equivalent idle baseline. Compute the RSS slope over hourly medians after the first 30 minutes using equal-population samples. Split at process replacement and record before/after peaks. Run a separate uninterrupted 24-hour fixed population for the owner and idle shims so restarts cannot hide growth. Empty, stale, gapped or truncated telemetry cannot establish a pass.

Stop before endangering the host. Abort on critical pressure, less than 10% available memory, host free space below the larger of 5 GiB or 10%, or 75% process or descriptor use against the applicable limit. Apply queue-specific reserves in addition. Keep a separate 1 GiB test-volume recovery margin except for deliberate quota faults. Preserve a bounded redacted failure record outside the exhausted volume. Never fill the user's disk to trigger an error.

## Repair and promotion

Profile the shortest failing path first. Split a duplicated or expensive operation only after a reproducer establishes its cost. Keep platform identity checks in their existing owner, retain error classification and write ordering, update all consumers and fixtures, and repeat baseline, fault and performance trials. Keep unrelated formatting and file moves separate. Reject a refactor that improves a microbenchmark while losing a verified user-visible result.

Publish a per-platform record under `docs/verification/` tied to the exact release and helper hashes. Include the commands, seed, expected and completed counts, elapsed time, budgets, raw sample digests, terminal evidence, cleanup and any prior failures. Distinguish passed, failed, skipped and blocked. Never retain credentials, raw private traffic or actual voice audio in the repository. A second reviewer must replay one successful seed and one deliberately failing control. Unresolved data loss, duplicate effects, incorrect custody, leaked resources, missed gates or missing native evidence block promotion. Requalify changed paths and rerun the integrated workload on the frozen artifact.
