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

## Release disposition

**Hold promotion.** The production allowlist is empty. The bridge admission and rollback changes, including explicit restart-and-resume, are available on the implementation branch only. Runtime 1.0.15 has its original activation behavior. No new release version, signed production pair, public archive or update-feed change has been authorized by this evidence.

Two isolated 24-hour mixed development trials started on 12 December 2026 against `64ae1228`, on Darwin arm64 and Linux x86-64. Both first heartbeats showed native OpenCode 1.19.3 with offline inference. Run the [bounded queue](../../scripts/verification/opencode-rust/README.md) with `--mixed --stage 24h`. Inspect final status, actual elapsed time, stage result, sampler hash, missed samples, receipt counts, growth and cleanup. A running queue or a host suspension never counts as a pass.

Remaining gates include the native soak results, 72-hour mixed stage on a fresh root, full pressure and lifecycle seed matrices, quiet-host timing, current signed candidate staging and crash windows, all five provider families during handoff, enrolled Discord recovery on an isolated application, real hosted personal and team conversations with consenting listeners, and target-specific signing, rollback and canary checks. See the [release contract](../specifications/production/README.md) and the separate Beads workstreams for the required evidence. No live voice trial is permitted to reuse a production audience as a fixture.
