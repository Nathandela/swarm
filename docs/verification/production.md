# Production program verification

[Design and exit criteria](../specifications/production/README.md) · Beads `agents-tracker-xq9q`

## Intake on 2026-12-12

Rust 1.0.15 at `4ec6ba07` is the signed baseline. The checkout at intake was `c2a11b1a`. A fresh local native installation on the 16 GiB arm64 Mac used the verified 98,873,562-byte Darwin archive with the pinned public key. A single `/usr/bin/time -l` sample of `swarm upgrade install` into an empty private prefix reported 370,966,528 bytes maximum RSS and 33.64 seconds elapsed. This is a calibration sample on a busy host. It cannot establish the 10-run gate. The designated Linux x86-64 host was reachable and had about 7 GiB available on its 49 GiB volume. Recheck headroom before each run.

## Design review

Design approval and executable proof have separate dispositions. Resource reviewers required complete installed-member limits, digest comparison before executing a reused slot, no-replace publication and preservation of untracked readers. The Discord review required verified parent mentions during deferred intake and a hold on uncertain store commits. Qualification review retained the 64-session admission ceiling per owner, with independent owners for larger workloads. Release evidence must identify the actual outgoing activation protocol and exact target source.

Seven independent design reviews passed after revision on 2026-12-12. They covered staging, retention, continuity, Discord, voice, qualification and integration. The accepted changes include signed offline handoff evidence, ordered admission locks, an explicit disruptive fallback, service deferral, preservation of the stop-call latch across Gateway replacement, and fresh participant evidence. This approves implementation only.

## Engineering evidence on 2026-12-12

Implementation branch `production/hardening`, executable source `64ae1228`. The first independent Mac and Linux runs were made during integration. Where a result predates that checkpoint, it is identified below. The [scrubbed measurement samples](production-calibration.json) identify the installer and handoff binaries separately. These are development observations.

| Check | Result and limitations |
| --- | --- |
| Mac arm64 | Formatting, locked build, warnings-denied Clippy, 546 unit and 19 integration tests passed. 31 opt-ins were excluded from the default run. One intermediate test observed the socket still listening immediately after close under concurrent process launches. Fifteen isolated runs passed. The final test waits up to two seconds for the kernel to stop accepting connections before asserting that the conversation is available. Production retains the hold on ambiguous writer status. |
| Native Linux x86-64 | 547 unit and 19 integration tests passed under private process and network namespaces, including the saturated socket tests. 31 opt-ins skipped by default. Initial runs needed an owner-mapped interpreter and cleanup of leaked test ledgers. |
| Additional Mac checks | Eight opt-ins passed during integration, including the three pinned Go mailbox readers, packaged media permissions, synthetic OpenCode admission, TLS rate-limit response, manager quiet period and signed archive reader. The Python release verifier ran 13 tests. The five synthetic provider admission paths, replacement and retry controls, isolated schedule catalog and attach, touch, edit and deletion PTYs passed. |
| Live-provider binary with synthetic inference | With a temporary OpenCode 1.19.3 binary, the Mac lifecycle check passed. The 90-second mixed calibration on `fa354051` completed 15 exact inputs, 15 PTY interactions, 15 private Discord fixture receipts, six decision cards, three daemon restarts and two minute-boundary scheduled completions. The watchdog observed 63 resource samples and a clean drain. It did not reach an hourly pause. |
| Discord voice | 18 Node tests on each Mac architecture, with Intel under Rosetta. Local DAVE/Opus/RTP tests covered both encryption modes, replay, sequence wrap, rekey, removal and cancelling queued audio. Reusing an encoder after cancellation had leaked residual speech into silence. The fix drops that encoder on clear. Simulated Gateway, no hosted speech or live users. |
| Cold upgrade | Disposable signed Darwin-only test builds proved A → B → A rollback and A → B → C retention. A and its proof were retired, B and C survived with their exact authenticated proofs. Existing pre-bridge release trees were untouched. |

### Resource limits

The previous and optimized development installers each installed the exact signed 1.0.15 distribution into ten fresh private prefixes per platform, alternating order. All matching-platform member inventories were identical. Linux tmpfs median peak RSS fell from 213.12 to 9.77 MiB. Median wall time was 1.628 and 1.626 seconds respectively, p95 1.926 and 1.916 seconds. On Mac, median peak RSS fell from 385.98 to 12.69 MiB. Median wall times were 58.34 and 68.95 seconds. The machine slept during one run, with other tests competing for disk. Retain the full history including the 1,131.91-second outlier. The Mac timing gate is unqualified. Repeat fresh install and upgrade staging on quiet frozen hosts before promotion.

The 8,193rd fresh mailbox admission reproduced the full-store refusal. With 64 safely settled entries eligible for reclamation, sequence 8,193 was accepted without reusing a sequence. Deleted Bolt entries can leave a large backing file. A 31 × 8 MiB file workload still hit the physical size guard after logical pruning. Offline compaction remains separate under `agents-tracker-xq9q.7`. No live database is replaced. Discord retirement applies only to eligible unedited personal sources withdrawn before dispatch, after full ownership proof and seven days. Accepted, edited, shared and ambiguous data remain held.

### Signed handoff fixtures

The Darwin trial used test keys and synthetic source identities, with no production authorization. The original connection closed too early for the Mac peer-identity query. A standalone probe reproduced 30 failures in 30 attempts. Keeping the negotiated connection through readiness eliminated that race. Two runs exceeded the original 240-second provisioning limit during concurrent installations. Only the setup timeout was increased. The activation deadline remained unchanged.

The corrected pair admitted a supervisor change with 30 synthetic Claude workers, preserving all 30 worker, shim and PTY identities, 60 exact inputs and the prior terminal contents. A competing administrator and an attachment both deferred the switch. A new worker used the destination. A target without forward authorization retained the original owner, all 30 workers and 60 exact inputs. Both trials ended without survivors. The successful command took 10.69 seconds including verification. That is not the control outage. These fixture builds predate the final dedicated reaper, include no real production approval and do not qualify an upgrade from 1.0.15.

### Fifty-session pressure and recovery

The native Linux debug fixture at `fa354051` used 55 daemon threads for 50 launches and five after supervisor replacement. The old implementation spawned one waiting thread per shim. At `64ae1228` a dedicated reaper periodically checks only its own child handles. It starts before adoption readiness, independently of provider reconciliation and transaction locks. Both Mac and Linux calibration runs with 50 sessions then reported six threads and nine open descriptors at the initial census and after reconnect, with the same 50 shims and 50 worker identities. Neither cleanup required external reaping. Linux separately verified deletion after failed launches and an abrupt driver exit. One earlier run stopped on memory pressure. One failed reading procfs during process churn. The sampler now retries one transient permission error only after checking the birth identity, and still fails on persistent denial.

Reproduce the short test from the checkout with a trusted build digest and no ambient Swarm state.

```sh
python3 -B scripts/verification/pressure.py --candidate "$CANDIDATE" \
  --candidate-sha256 "$DIGEST" --smoke --sessions 50 --out "$OUT/pressure.json"
```

This exercises two warm cycles. It cannot establish the full 100-cycle gate or safety at 100 or 250 aggregate workers. The Mac preflight initially refused to create the workload under heavy system load. The successful run used the unchanged guard when load subsided.

### Scheduled work under slow storage

The first Darwin arm64 trial of `64ae1228` stopped on schedule tick 18 after 21 exact inputs, 17 completed occurrences and two daemon replacements. The worker had recorded `outcome_unknown`, the probe timed out waiting for a receipt and cleanup passed. The old harness had no retained native start count. It cannot establish whether that occurrence started. No recovery step replayed it. The watchdog had also obscured the failure behind a duration assertion. At `8ff38fc5` a failed stage reports its primary cause first and retains filtered probe and receipt fields for the exact attempt.

Two disposable builds delayed the scheduled path by 2.5 seconds immediately after persisting its initial receipt. Both used OpenCode 1.19.3 with offline inference, the same synthetic Codex and Claude workers, a three-second interval and a restart every four inputs. This injects a known delay at the observed failure boundary. It cannot prove what consumed the time in the original run.

| Mac trial | Observations |
| --- | --- |
| Original runtime at `99ebade2` with delay | First tick reached prepared intent, zero native starts, no delivery and an unknown receipt. The run stopped, retained its diagnosis and cleaned up. |
| Runtime changes from `3b86601e` with delay | 93.473 seconds of workload, two scheduled completions with one native start each, ten exact inputs, ten PTY interactions, ten fixture publications, four decisions, two daemon replacements and 57 resource samples. Cleanup passed. In a separate overlap trial, a concurrent Enter received a busy error in 2 ms. The scheduled turn and recovery after a supervisor crash completed with no surviving fixture process. |
| Unmodified `3b86601e` | The generated cold timer, one and two failed version probes, and crash recovery between stop intent and worker exit passed in three isolated trials. The cold test reaped one fixture process. No survivors. |

Admission still expires at two seconds. Only a scheduled opening with the exact attempt and a confirmed idle native session can use seven additional seconds for its journal. A stalled operation remains uncertain. Manual input on that worker now refuses contention instead of waiting behind the journal until the caller has timed out.

### Large automation histories

The local CLI read all 4,320 synthetic occurrences. A compact catalog reply for the original sample crossed the one-frame limit at 696 rows. A second 4,320-row fixture reproduced the refusal on a real supervisor socket at `3b86601e`. The supervisor at `12da866b` returned all 6,285,601 bytes in 96 ordered chunks. Every row matched local history. The next query succeeded on the same connection. The ordinary one-frame client still received a bounded error. Both fixtures ended without survivors.

The board uses a separate reader tied to the same endpoint for history. The owner checks the total stored row bytes during collection and the serialized response before transfer, each with a 16 MiB limit. The receiver checks the decoded byte budget, sequence, endpoint and completion. The original 1 MiB frame limit remains. These limits do not bound total process RSS. The local CLI still loads and sorts the whole history. The dedicated board PTY and CLI catalog tests passed, including recovery after a blocked timer read.

### Mailbox copy proof

In a two-key disposable database, the locked `bbolt-rs` 1.3.10 compaction helper returned success with a missing bucket at transaction limits 0 and 8,192. At 8 the reopened destination held only the first key. No production path uses that helper for reclamation.

At `43782076`, five [pinned Go oracle checks](../../scripts/verification/worker_mail_oracle/README.md) passed twice on macOS. With 31 files of 8 MiB and one retained publication pin, pruning left 269,123,584 allocated bytes. A separately created, verified Go bbolt copy occupied 16,842,752 bytes before admission. Both readers recovered the pinned bytes. The copy rejected the original inode identity and accepted a new attachment at sequence 33. Go saw sequence 32 before 33. The original remained unchanged. Safe replacement under legacy readers and existing Discord intents remains open under `agents-tracker-xq9q.7`. The 256 MiB guard stays in force.

### Integrated checks at `12da866b`

On 12 December 2026 the Mac arm64 workspace passed formatting, locked build, warnings-denied Clippy, 550 unit and 19 integration tests. All 13 Python release verification tests and the local queue, process and reconciliation checks passed. The Mac executable SHA-256 was `cdb48e702741ba221f24aa77136f729346911058ab438a0e5aafb958727d7154`.

The Linux x86-64 test executables were cross-compiled from an independently checked source snapshot and ran on the native Linux host in isolated namespaces. All 551 unit and 19 integration tests passed. Both platforms excluded 32 opt-ins from the default count. An earlier build that included a partial history patch was excluded from the evidence. The final Linux executable SHA-256 was `d495e80ca6fdc494c2a263928b110f14c401635be0a4bad2c8fee3dfc9bd0f70`.

## Release disposition

**Hold promotion.** The production allowlist is empty. The bridge admission and rollback changes, including explicit restart-and-resume, are available on the implementation branch only. Runtime 1.0.15 has its original activation behavior. No new release version, signed production pair, public archive or update-feed change has been authorized by this evidence.

The Linux x86-64 development trial started on 12 December 2026 at `64ae1228` and reached 36 completed ticks while running. Darwin restarted on a fresh root at `12da866b` after the first failure. These are different revisions. Neither running trial qualifies a release. Run the [bounded queue](../../scripts/verification/opencode-rust/README.md) with `--mixed --stage 24h`. Inspect final status, actual elapsed time, stage result, sampler hash, missed samples, receipt counts, growth and cleanup. A running queue or a host suspension never counts as a pass.

Remaining gates include the native soak results, 72-hour mixed stage on a fresh root, full pressure and lifecycle seed matrices, quiet-host timing, current signed candidate staging and crash windows, all five provider families during handoff, enrolled Discord recovery on an isolated application, real hosted personal and team conversations with consenting listeners, and target-specific signing, rollback and canary checks. See the [release contract](../specifications/production/README.md) and the separate Beads workstreams for the required evidence. No live voice trial is permitted to reuse a production audience as a fixture.
