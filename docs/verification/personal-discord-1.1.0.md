# Personal Discord candidate verification

Candidate branch [feature/discord-owner-1.1.0](https://github.com/Nathandela/swarm/tree/feature/discord-owner-1.1.0) starts from 1.0.22 at `13da4d27`. [Plan](../specifications/production/personal-discord-1.1.0.md) · [Spike and conditions](https://github.com/Nathandela/swarm/blob/2ce270e2/docs/verification/discord-owner-spike.md) · Beads agents-tracker-twyc.

## Scope and design reviews on 19 December 2026

The owner removed the mandatory 24-hour mixed run from this candidate. Retain shorter mixed calibration. The 72-hour program belongs to P2. Current authorization covers only testing in the private Perso-Swarm DM and local audio. No public or shared-room trial, live speech billing or changes to production installations are covered. The signed multi-platform, live consent, acoustic timing and one/eight-hour voice trials in [the qualification contract](../specifications/production/voice.md) remain open.

| Revision | Independent findings and outcome |
| --- | --- |
| `9ef76f02` | All four requested changes. Scope slot identity and reply routing, avoid indefinite deferred replies, move launch eligibility to the supervisor, separate watch aggregation from delivery, cancel media before callback I/O and specify durable ownership. |
| `9d33795c` | Astra cleared the design. Sol identified a REST version check incorrectly applied to incoming commands. Hydrogen requested an explicit queued launch guard and hangup ordering. Neon accepted the design subject to source inspection. The end of two review packets was truncated, including the code excerpts. Resupplied the plan with a shorter selection of whole contracts and targeted source. |
| `56ad44f4` | Separate REST registration from Gateway command data, recheck both launch paths at child creation and invalidate the old epoch before reconnect. Astra, Sol and Hydrogen cleared the revision. Neon found that refusal inside the new guard would have left an unknown operation and an unused manager reservation. It also requested storage of the verified REST command version. |
| `2e2c0b39` | Persist the registered REST version. Save a prepared intent and reservation identity before exposing the session. On a definitive pre-spawn refusal unwind the unused reservation and retain the terminal refusal. Preserve unknown outcomes after any possible start. Astra, Sol and Hydrogen accepted the changes. Neon requested an explicit recovery order after a crash and a cross-process check of hangup before launch. |
| `39dfb92f` | Record the reserved session ID before publishing its metadata, recover unfinished cleanup before accepting another launch, and verify a one-use voice permit with the connector at launch. Test both orderings of hangup. Neon accepted the design with cleanup first. Hydrogen flagged a sentence that still put the terminal record before cleanup. |
| `c6abd668` | Explicitly retain the prepared phase during cleanup, sync the directories and persist refusal last. |

Astra (`gpt-6.3-astra`), Sol (`gpt-6.2-sol`), Gemini Neon (`gemini-4-neon-xhigh`) and Gemini Hydrogen (`gemini-4-hydrogen-xhigh`) each returned **GREEN for implementation** on revision 6. This decision covers the design only. The reviewed plan SHA-256 is `39f982f11a9a89ea739c4430d723a0e0ed9a825d7ae1f23fe493acffe9728f75`. Review inputs contained the technical plan and relevant specifications and source. The reviewers did not receive private conversation transcripts, personal audio, live grants or bot tokens.

## Release baseline and fault isolation

On macOS arm64 the unchanged 1.0.22 source built with Cargo locked. Its ordinary workspace run passed 528 unit and 21 integration cases with 31 ignored. A second disposable source copy added five assertions across two runs. All five failed, as expected for the following regressions.

| Probe | Observed at 1.0.22 |
| --- | --- |
| Feed a correctly addressed new parent request to the deferred guild predicate | The predicate returned false. |
| Query the bridge while waiting for the Gateway | The response said connected. |
| Set a matching binding, then hold the exited manager | The primary still passed the voice-readiness predicate. |
| Inject an error after a successful inbox replace at checkpoint 101 | Disk readback confirmed 101. The old writer mistakenly accepted 102. |
| Force compaction during retirement after a confirmed prefix and before a throttled final | After reopening, the confirmed publication was missing even though the original input still named it. |

The linked-queue regression from the previous patch already passes. Preserve its counts and the pending manager identity while adding route health. The release branch has the settlement-aware outbox compactor, explicit VM grant files and a different upgrade lease protocol from the hardening branch. Port applicable changes selectively.

The local media baseline used the installed, matching lockfile, Node 24.17.0 and temporary copies of the helper and tests. All 15 baseline tests passed. The locked Rust proposal fixture and native DAVE exercise passed with two-way Opus, rekey and removal. No online service or microphone participated.

## Additional Linux environment

The local disposable ARM64 Linux guest uses a pinned LinuxKit kernel and a verified Debian userspace. The guest has no NIC, host shares, production state or user credentials. It runs as UID 65534 on a private ext4 volume. A separate preflight confirmed PTY input, process identity, signal and reap, namespace isolation, zero external routes and shutdown. This provides supplemental compatibility coverage. Native AMD64, systemd user-manager and hardware timing trials remain separate.

The first guest run on unmodified 1.0.22 had 19 failing unit cases and one failing Hermes integration case. The guest had no loopback interface enabled. After allowing only local loopback and rechecking the absence of external routes, the same binaries passed all 528 default unit and 21 integration cases, with 31 ignored. Result digest `d790b60eb776e3d13698933a863d2a4182ab13e73211685621e46c94e5868cda`. Cross-build used the existing Zig C wrapper and Rust toolchain LLD with undefined-behavior traps for debug C objects, avoiding a missing sanitizer runtime. Darwin formatting, Clippy with warnings denied and 13 release-tool tests also passed on the unchanged baseline.

The Linux AMD64 baseline also cross-built nine test executables with the same tooling. No native AMD64 run is claimed from that build.
