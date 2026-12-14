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

## Field preview on 13 December 2026

The operator selected a shorter integration run and requested a voice preview for personal testing. This changes the scope of the preview. The sustained runs remain incomplete.

| Trial | Evidence |
| --- | --- |
| Mac mixed workload at `12da866b` | The earlier run completed 124 interactions, 96 scheduled turns and 12 daemon recoveries before clamshell sleep at 19:36:29 CET on 12 December. Across one sampler interval, wall time advanced 601.222 seconds while monotonic time advanced 5.012 seconds. The watchdog reported stale telemetry and the driver reported a missed minute. Cleanup passed. A later long run was stopped by request and drained. |
| Linux mixed workload at `64ae1228` | Host pressure stopped the earlier run after 223 interactions, 171 scheduled turns and 22 daemon recoveries. The last readable sample showed 23.23 MiB for Swarm daemon and shims combined and 836.5 MiB for OpenCode. The failing pressure reading was unavailable. No terminal result was written. No verified process survived. |
| Short mixed run on each platform | Runtime `12da866b`, watchdog `acfbff6c`, native OpenCode 1.19.3 with offline inference. Mac completed 18 inputs, 18 operator interactions, 18 fixture publications, four restarts, eight decisions and one scheduled completion. Linux completed 22 of each interaction, five restarts, ten decisions and two scheduled completions. Both passed 90 seconds and cleanup. No extrapolation to a full day. |
| Darwin signed fixtures | An unauthorized pair retained 30 PTYs and 60 exact inputs. Explicit carry resumed a synthetic Claude session with a matching transcript and started a fresh worker for the missing transcript. Repeated restore preserved the successor identities. Disposable keys and versions only. |
| Voice components | Native arm64 and Intel under Rosetta passed 47 Rust call and routing checks and 18 Node checks each. Two DAVE peers exchanged 200 synthetic frames across both encryption modes and architectures. Hosted speech rendered a two-word synthetic marker and transcribed the exact words in 3.85 seconds for the entire test. This measures no listener latency. |
| Live Discord | Two private-thread messages and a CSV were verified on the enrolled owner's designated test guild. Archival and read-only recheck passed with an unchanged receipt. The bot lacked permission to create a private voice room. The owner selected the existing ordinary test room and confirmed that the bot never joined. Effective view, connect and speak checks passed. The separate Gateway listener timed out without media readiness or an accepted marker. The installed text service stayed in place. No successful personal or team voice call is claimed. |

The opt-in tests are `discord::rest::live_transport::owner_voice_room_access`, `discord::call_speech::tests::hosted_synthetic_speech_round_trip` and `discord::call_runtime::tests::personal_live_media_marker`. The last one needs a test binary built with the exact media pins beside its verified media bundle. It accepts a fresh solo entry, sends no text or manager work and only queues the fixed marker reply. A queued reply still needs listener confirmation.

### Signed 1.0.16 preview

[Rust 1.0.16](https://github.com/Nathandela/swarm/releases/tag/rust/v1.0.16) was published as a prerelease on 13 December 2026 at 16:23 UTC from `a7ff4e8cb428e4575fb31ea877633e8f76e06cc4`. The frozen code passed formatting, locked build, warnings-denied Clippy, 550 unit and 19 integration tests on Darwin arm64. The default run excluded 35 opt-ins. All 13 release-verifier tests passed. The no-join attempt above used the integration test before the version bump and the additional media diagnostic messages.

The clean detached build used the pinned Rust compiler, Zig 0.14.1 for Linux and all four checksum-verified Node 24.17.0 archives. The signer matched the pinned Ed25519 public key. The signed manifest SHA-256 is `29568ae05d09f6b13b94205355a36e95474e6c0867fdc540ef3bdc7e835afded`. Both the draft and the public release returned nine byte-identical files.

| Signed package | SHA-256 |
| --- | --- |
| Darwin universal | `82731a4e3e3b39f0ddfd1fa73f243e176ce710da1e2675efb710b1d4ff190b66` |
| Linux amd64 | `aa6150e5793e9d14fd6c9e28f054ec79d220ea61b6a05e93b74c9296a3f4fc13` |
| Linux arm64 | `7b0454edf56c8cd2d0ed4a5ece37d571fe094d26075e5d70631265b0b757cce0` |

The standalone Mac installation passed signature and packaged media checks on arm64 and x86-64 under Rosetta. A separate private managed installation staged and activated the signed update from 1.0.15, enrolled the active bridge proof and rolled back to 1.0.15 before new work. The Linux archives passed digest, manifest and member verification. Installed Linux behavior remains open for these exact packages.

## General release disposition

**Hold general promotion.** The production allowlist is empty. The 1.0.16 preview ships bridge admission and explicit restart-and-resume. Runtime 1.0.15 retains its original activation behavior and remains GitHub Latest. Neither the managed update feed nor the Cask changed.

For sustained verification run the [bounded queue](../../scripts/verification/opencode-rust/README.md) with `--mixed --stage 24h`. Inspect final status, actual elapsed time, stage result, sampler hash, missed samples, receipt counts, growth and cleanup. A running queue or a host suspension never counts as a pass.

Remaining gates include the native soak results, 72-hour mixed stage on a fresh root, full pressure and lifecycle seed matrices, quiet-host timing, current signed candidate staging and crash windows, all five provider families during handoff, enrolled Discord recovery on an isolated application, real hosted personal and team conversations with consenting listeners, and target-specific signing, rollback and canary checks. See the [release contract](../specifications/production/README.md) and the separate Beads workstreams for the required evidence. No live voice trial is permitted to reuse a production audience as a fixture.

## Workspace startup consent on 14 December 2026

Patch `ee6157d8`, Beads `agents-tracker-lsxq`. The installed 1.0.15 manager was idle with an empty composer after manual setup. A durable direct-input draft blocked two pending Discord admissions. An empty Enter through the CLI released the hold. Both admissions were accepted. A read-only Discord message lookup confirmed delivery by the enrolled bot, with the exact saved reply. No session restart was needed.

In disposable Mac homes, Swarm's managed Codex 0.177.3 app-server saved only the project hook hash for workspace enrollment and both user and project hashes for explicit profile enrollment. The test replaced the viewer with sleep, so no model or signed-in account was needed. The extra file sandbox refused local app-server startup. The successful socket checks used a separate empty HOME outside that sandbox. Claude Code 2.1.346 initially selected exit. The patched launch selected the exact folder approval, verified its redraw and stopped at the separate API-key question. A 100 ms wait had been too short for reliable keyboard readiness. The patch waits for 500 ms of quiet and limits intervention to startup.

An agy fixture verified that the launch combined trustedWorkspaces and statusLine. Native agy 1.5.30 accepted the inline argument and stopped for sign-in, so signed-in behavior remains unverified. The scheduled ACP command does not advertise this setting. The 1.0.16 marker interchange harness passed. Formatting, locked build, warnings-denied Clippy and 554 unit plus 19 integration tests passed on Mac, with 35 opt-ins excluded. This patch postdates the signed preview. See [startup trust](../ops/discord.md#avoid-a-blocked-dispatcher-at-startup).
