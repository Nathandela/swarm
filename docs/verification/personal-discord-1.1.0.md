# Personal Discord 1.1.0 verification

**19–20 December 2026.** The signed packages come from [`c6426b81`](https://github.com/Nathandela/swarm/tree/c6426b81d4af50141a8eb004276ea8f39faa0dea). The frozen source passed the 770 default tests on macOS arm64, native Linux AMD64 and a Linux ARM64 guest. All three packages reproduced byte for byte. Both installed clients retained context across two turns using local speech fixtures. The single live Discord transport check was a quiet private DM with a disabled control. [Signed upgrade trials](#signed-upgrade-trials) · [Timing results](#additional-mac-timing) · [Limits](#remaining-release-conditions).

The implementation branch [feature/discord-owner-1.1.0](https://github.com/Nathandela/swarm/tree/feature/discord-owner-1.1.0) starts from 1.0.22 at `13da4d27`. [Plan](../specifications/production/personal-discord-1.1.0.md) · [Spike and conditions](https://github.com/Nathandela/swarm/blob/2ce270e2/docs/verification/discord-owner-spike.md) · Beads agents-tracker-twyc.

| Decision | Evidence |
| --- | --- |
| Keep the DM usable while a manager is busy | [Stalled controls and queue limits](#responsiveness-during-stalls-and-saturation) · [Independent launches](#direct-launches-while-the-primary-writer-is-busy) |
| Reduce noise without hiding requests | [Watch summaries and scoped choices](#what-the-user-visible-checks-establish) · [Missing-reply recovery](#a-reply-that-arrived-before-the-recorded-turn) |
| Choose a retained voice discussion | [Two-turn test with both installed clients](#two-spoken-turns-on-the-same-manager) · [Local media](#installation-and-local-voice-media) |
| Decide whether to distribute | [Startup measurements](#first-paint-echo-and-idle-cpu-on-the-mac) · [Upgrade boundaries](#cold-upgrade-and-rollback) · [Open checks](#remaining-release-conditions) |

## Scope and design reviews on 19 December 2026

The owner explicitly waived the 24-hour mixed run. This candidate uses a short mixed calibration. The 72-hour program belongs to P2. Current authorization covers only testing in the private owner DM and local audio. No public or shared-room trial, live speech billing or changes to production installations are covered. The [consented listening, timing, one-hour and eight-hour voice trials](../specifications/production/voice.md) remain open.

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

The linked-queue regression from the previous patch already passed. The change preserves its counts and the pending manager identity while adding route health. The release branch has the settlement-aware outbox compactor, explicit VM grant files and a different upgrade lease protocol from the hardening branch. The candidate ports these changes selectively.

The local media baseline used the installed, matching lockfile, Node 24.17.0 and temporary copies of the helper and tests. All 15 baseline tests passed. The locked Rust proposal fixture and native DAVE exercise passed with two-way Opus, rekey and removal. No online service or microphone participated.

## Additional Linux environment

The local disposable ARM64 Linux guest uses a pinned LinuxKit kernel and a verified Debian userspace. The guest has no NIC, host shares, production state or user credentials. It runs as UID 65534 on a private ext4 volume. A separate preflight confirmed PTY input, process identity, signal and reap, namespace isolation, zero external routes and shutdown. This provides supplemental compatibility coverage. Native AMD64, systemd user-manager and hardware timing trials remain separate.

The first guest run on unmodified 1.0.22 had 19 failing unit cases and one failing Hermes integration case. The guest had no loopback interface enabled. After allowing only local loopback and rechecking the absence of external routes, the same binaries passed all 528 default unit and 21 integration cases, with 31 ignored. Result digest `d790b60eb776e3d13698933a863d2a4182ab13e73211685621e46c94e5868cda`. Cross-build used the existing Zig C wrapper and Rust toolchain LLD with undefined-behavior traps for debug C objects, avoiding a missing sanitizer runtime. Darwin formatting, Clippy with warnings denied and 13 release-tool tests also passed on the unchanged baseline.

The earlier Linux AMD64 baseline cross-built nine test executables. The [native AMD64 follow-up](#native-linux-amd64) below covers the final frozen release.

## Integrated implementation review

The [frozen implementation](https://github.com/Nathandela/swarm/tree/c6426b81d4af50141a8eb004276ea8f39faa0dea) is `c6426b81d4af50141a8eb004276ea8f39faa0dea`, tree `c9c477cf96fe8fe23a825702aecb431476733f24`. [Changes from the shipped branch](https://github.com/Nathandela/swarm/compare/13da4d27...c6426b81) · [Operator guide](../ops/personal-discord.md). Later verification notes are separate from the executable source.

Astra and Sol returned **GREEN for the implementation** on this revision after the following review and repair cycle. Neither reviewer cleared distribution. Both Gemini approvals above cover the plan. The subsequent Neon implementation review timed out after 15 minutes without a verdict. Automatic approval review declined sending private implementation source to Hydrogen because the authorization for external review of the design did not clearly extend to that source. No private implementation source was sent to Hydrogen. Separate local subsystem reviews contributed findings on messages and choices. Two further subsystem review attempts stopped before completion. Neither counts as approval. The final independent reviews by Astra and Sol checked the positive and negative evidence on the same source.

| Source | Finding and correction |
| --- | --- |
| `8f79e58e` and `2b3636a4` | Reproduced the five 1.0.22 failures above, protected sent publication prefixes during retirement and repaired the affected readiness and storage paths. Speech cancellation invalidates the call before transport shutdown. A canceled thread keeps its slot through actual retirement. A stalled system name lookup can still outlive the media shutdown deadline. |
| `d9ce7ed9` → `31a80dc4` | Integration reviews caught hangup reporting success before local revocation, a disconnected launch, stale choice and watch authority, and insufficient startup recovery. Added one-use launch authorization, ordered pre-spawn unwind, supervisor negotiation, exact worker answer and receipt checks, and isolated throttling. Included regressions for primary and selected discussions. |
| `7fe641fe` | Repair reply edits and deleted references across restart. A confirmed echo can release its own stored reference without another Discord read. A stale answer cannot become a new instruction. Preserve later, independent messages. |
| `3167e754` and `3fcbc62a` | Bind status and new input to the repaired Gateway connection. Hold a new wake while history is incomplete. Keep the same operation for work that already crossed its admission boundary. Recheck the selected discussion against the actual supervisor. Exercise delayed callbacks and the two provider selections. |
| `b0830436` | Differentiate worker delivery already prepared by the native provider from new delivery. Verify call authority immediately before provider input. A withdrawn direct voice turn can be retired only with the provider's exact proof that no envelope or native turn was sent. |
| `1e329a8b` | Sol identified a crash between saving that proof and saving the rejection. A status read can recover the exact refusal from the proof while the receipt is absent or still contains the original pending outcome. Changed binding, conflicting outcome and legacy evidence stay held. |
| `d2bb9085` | Sol then identified a failed lookup of the old rejection after advancing the next operation. The regression failed on `1e329a8b`. Before starting another input, the native writer finishes the verified receipt and syncs its directory. Repeated failures on either side of rename keep the next input from advancing. An uncertain native write requires reopening. All 20 focused cases and warnings-denied Clippy passed. Astra and Sol rechecked the fix. |
| `4fe250e4` | The first packaged Node start under Rosetta exceeded the common three-second limit. A fresh installed trial that checked Node identity separately took 16.96 seconds for that step. The existing codec check and terminal recovery then passed. The release builder now stamps the Node version. Only `release-check-media` validates the pinned runtime version, OS and architecture in its own bounded process before the three-second functional test. The live path is unchanged. Both reviewers cleared the fix. The unmodified installation test subsequently passed under Rosetta. |
| `f551028e` | The installed handoff fixture caught Claude reporting a completed error before its rate-limit hook and idle signal. A newer input read could silently retire a source from a still-running runtime snapshot. The new regression reproduced that loss. Unanswered completion now needs matching snapshots with a settled outcome. An outstanding failure is visible. No published turn or uncertain effect becomes replayable. One late-mail trial also reported a private-file refusal. A deterministic open/replace test proved the atomic-write race. Only an otherwise private, unlinked owner descriptor can cause a single reopen. A missing replacement stays an error. Descriptor-only reads remain strict. Initial Claude guard loading can now wait for the original startup deadline. |
| `192d88a8` | The real Claude manager accepted a voice prompt before reporting its first turn. Treat an exact prepared input as pending while its previous runtime view is idle. Verify the source, binding, nonce and supervisor observation. This state grants no new input or lease renewal. An external edit, competing turn or permission request still stops delivery. |
| `0224ccb1` | Astra identified a race between confirmed delivery and the selected manager becoming idle. A deterministic regression reproduced it. Keep that exact input while waiting for the idle signal. A pending observation cannot extend the call lease or authorize another utterance. |
| `590de885` | Codex can report busy before the selected native turn first appears. Accept this wait only with a matching operation, session instance, thread and native acceptance. Added a private read-only link for a recent completion with no publication. |
| `00c056e3` → `6b5ec599` | Astra identified a cancellation followed by a later edit, a DM deleted during disconnection and a reply arriving from a worker. Reconcile the most recent source during history repair and retain at most one later final for the 30-minute window. Sol then found an older warning reappearing after the newer source was withdrawn. The workspace test also found one settled watch row left behind. Reproduced both failures on `00c056e3`. Rank all completion receipts before testing state and use the existing watch record as evidence. All 63 local regression cases passed, including expiration, tied timestamps, offline deletion and all 15 watch rows released after stop. |
| `c6426b81` | A very fast publication can reach the connector before Codex reports the matching user message. A disposable 500 ms delay reproduced an unconfirmed response despite the correct input. Only a prepared Codex publication can use the existing one-second native proof wait. Before preparing the reply the connector then requires the exact input to be running on that same turn. The task and the tool are never issued a second time. Astra and Sol cleared the change. |

## What the user-visible checks establish

- A Gateway read uses a local snapshot and reports stale or unavailable state. The test for direct launch sends an interaction through a loopback Gateway and REST server to an installed candidate and a real temporary supervisor. The absent manager cannot block it. A lost acknowledgement never becomes a reason to start the same operation twice. A separate invocation is a new request.
- The watch fixture sends 15 verified synthetic worker finals from three producers, 21,570 characters in total, reopening between updates. It checks one current view under 350 characters with suppressed notifications, six substantive revisions and three finished jobs. No ordinary outbound posts are queued for those finals. The original results stay pinned until verified settlement or stop. This is a test of typed worker summaries. It does not predict notification counts for unstructured conversations.
- The staged decision fixture changes a proposal from two tests to six, supersedes the old revision and keeps the deletion decision separate. Spending estimates are visible. Paid work without a verified cap, deletion and native tool permission present no generic approval button. Answer retries require the original question, worker, authenticated response and current recipient. A recorded answer and delivery are separate events.
- The synthetic call test selects Codex and Claude Code, exercises setup failure, retained discussion reuse, subsequent calls, fresh room entry, cancellation and hangup while the primary writer is held. It uses a real connector codec and local peers with simulated room, manager and media readiness. Separate tests withdraw a transcript both before native preparation and at the last handoff. The local realtime and speech experiments are recorded on the [spike branch](https://github.com/Nathandela/swarm/blob/2ce270e2/docs/verification/discord-owner-spike.md).
- Command voice sends a final transcript to the selected manager and can speak a verified short sentence after written delivery. No terminal microphone routing or automatic provider `/voice` command is involved. Independent low-latency native audio streaming remains outside this candidate. The single real Discord witness was a notification-suppressed, disabled-control post in the private owner DM, followed by an edit and a readback of that same message. It establishes no live interaction, slash command or room approval.

### Direct launches while the primary writer is busy

A second test-only harness exercised `/swarm spawn` through local Gateway and HTTP peers while the primary writer was held. The daemon, shim, session roster and PTY board were the actual development build. Each version below identifies a simulated provider interface. For every row the harness submitted a multiline Unicode prompt with literal punctuation, then separately the one-word prompt `resume`. Each request was dispatched three times under the same interaction ID. This yielded **48 dispatches, 16 acknowledgements, 16 launch receipts and 16 sessions**. The two additional direct CLI controls brought the total to 18 successful sessions. All 18 appeared with the correct label in the actual terminal, kept the same worker through a supervisor restart and exited with no surviving child. The fixture recorded 74 process identity and exit checks.

| Provider fixture | Interface | Owner text | Requests |
| --- | --- | --- | ---: |
| agy 1.1.0 | classic | literal argument | 2 |
| agy 1.5.12 | classic | framed argument | 2 |
| claude 2.1.353 | classic | literal argument | 2 |
| codex 0.149.0 | classic | literal argument | 2 |
| codex 0.179.0 | managed | literal argument | 2 |
| hermes 0.22.4 | classic | literal argument | 2 |
| hermes 0.22.5 | shared-native | literal argument | 2 |
| opencode 1.19.3 | managed | TUI Prompt.set + submit | 2 |

An initial check compared the entire agy 1.5.12 argument to the prompt and failed. The existing input broker adds registration instructions. Independent comparison with two ordinary CLI launches matched the expected launcher path, per-session configuration and the exact owner text once. The framing is the same on both paths. The OpenCode check used the actual generated plugin against a synthetic TUI API.

[Launch and voice counters](personal-discord-1.1.0-data/launch-and-voice.json). Private report `ed4904a52168335cf0864516aaebd7370ac553594de854d4a6062e7501eb519f`. The test overlay SHA-256 is `d5d06582726ede2bc05e52c43694287f385e3e3ff304742039e54876dd2df490`. The separate harness SHA-256 is `830a1525e61ced8f559410dd55e5acff155550d0a0df53ab47d90b34e1cf1199`. These checks establish launch and prompt handling. Authentication and model completion on a live provider remain separate.

## Locked source checks

For `c6426b81`, use a clean short private `TMPDIR`, a separate Cargo target directory and no inherited Swarm or provider session variables. Formatting, locked build, warnings-denied Clippy and the locked workspace run used the [project commands](../../AGENTS.md). Rust 1.99.1, macOS arm64, 8 cores, 16 GiB. Counts below exclude re-executions of a filtered test inside another case.

| Environment | Outcome | Evidence SHA-256 |
| --- | --- | --- |
| Mac arm64 | 748 unit and 22 integration passed with three test threads, 39 opt-ins excluded. All eight selected launch, quiet return, pinned helper, TLS and OpenCode fixtures passed. All 13 release-verifier tests passed. | `5c0e174a7954721aea0fe4d3b0359209d56e0da8743ac1ab9b973fd0153cb267` |
| Linux ARM64 guest | 748 unit and 22 integration passed, 39 opt-ins excluded. Four selected installed launch, voice refusal and quiet-return cases passed. Zero remaining guest jobs, clean shutdown. | `a38485482ad80334f2190f32bb5b84a42befd624ebf65548f4892d306f5d6c46` |
| Linux AMD64 under QEMU user mode | Cross-built all nine test executables. The prior published 1.0.22 control and the 1.1.0 release binary returned the expected version, release card and help. Three exact tests passed for slot separation, cancellation through restart and cross-slot handoff through crash and repeated deletion. | `68faafc75b0a86a28a09eb3007145d924d1a7ef1dd8ca058bf821e224210677d` |

On an earlier candidate (`d2bb9085`), one three-thread Mac run passed 735 unit cases and failed `an_app_server_still_listening_keeps_the_conversation` immediately after dropping the test listener. The same executable then passed 100 out of 100 isolated attempts and the full one-thread suite. The final candidate passed on its first full run. The transient cause was not established. No timeout, assertion or production ownership check was relaxed. The locked debug checks above used unmodified candidate source. The Mac test binary SHA-256 was `e049f1a671f39d5c7984cceb35c82cdca9c88338e9d453710884ef30be70dd2c` and the corresponding CLI was `42cf31c8846952b616f893fd94cc900144fb08d6d50c39d75972911ca1d36ff1`.

The Linux guest ran on a real ARM64 CPU with no network device. A guest image created for `6b5ec599` lacked empty mount directories and could not boot. After restoring the directories, the pinned self-check confirmed private PTY operation, local-only networking, process cleanup and shutdown. The same test programs subsequently passed. The guest CLI and unit test executable for `c6426b81` came from the same cross-build. The unit test SHA-256 was `da0f3e7de87c4434ebd9a5ca79fd201f89f4abe0a26353e76c2497aa6dbe06c0`. The static AMD64 interpreter was Debian QEMU 7.2.22, digest `16ce7dbb6626f3c0e1f932f831817dbf3b506c848a168d16f2172151e9666594`. Translation checks neither native AMD64 process behavior nor timing. The intended Linux AMD64 machine had critically low free space on both filesystems. At 23:40 UTC on 19 December the 8-vCPU machine had about 225 MiB free on its root filesystem and 282 MiB free on the data volume. Both reported 100% use. No load test, cleanup or deployment ran there during that initial attempt.

### The 39 opt-in tests

[Inventory by exact test name and scope](personal-discord-1.1.0-data/opt-in-inventory.json). The default workspace totals exclude these cases. The additional exercises cover **30 in their stated local scope** and parts of three more. Those three used retained guild preparation for the gap cases only, a Darwin worker fixture without its Linux-specific assertion, and the real release verifier with disposable signatures. Six were excluded. These were live room media, billed synthetic speech, the optional enrolled-worker issuer subprocess, replay of a copied production ledger, a real guild voice permission check and a real private guild thread. No blanket run of ignored tests was used. The subsequent signed trials also passed the real release verifier against the production signatures. The other two partial cases and the six exclusions remain distinct from the default suite.

## Provider and historical state checks

All model replies in these installed CLI cases were local fixtures. Each used a fresh home, separate private supervisor and restricted loopback under the macOS test profile. The CLI checks used no real provider account. Environment and fixture corrections are distinguished from source changes below.

| Installed executable | SHA-256 | Result |
| --- | --- | --- |
| Claude Code 2.1.329 | `8c1729568b19cdadedd0a978bf692f9f279ef554c8a333c4e132b94fd8725550` | Parked worker return and enrolled project launch passed. |
| Claude Code 2.1.353 | `c4b5965ddbc5a048f030e4a4ffc7afe572c85de113ecaf26f1ed1dbe2b125de5` | 18 manager runs passed, plus three worker runs on the Mac fixture. |
| Codex CLI 0.179.0 | `dff4bebb18d09865a49a8175b4872cbeebeef752e60cdce0d061fa94ad5ab7bf` | The 18 cases include cross-provider enrollment, missing result, send, revocation and both directions of quota handoff. |

- The 2.1.353 manager cases also cover plain delivery, parking, status line, enrolled projects, deleted input, VM, VM revocation, VM worktree files, two project fault boundaries and eligible versus revoked forwarded attachments. The initial failover harness omitted the Mac listener reservation used elsewhere for Codex. Both directions failed before successful communication. Reusing the isolated fixture launcher fixed the tests without expanding network scope. Each direction observed one rate-limited request, a retirement checkpoint, one successor turn with the handoff, and one publication. Transient inability to prove retirement kept the next provider waiting.
- Three worker scenarios exercised the actual installed Claude prompt with synthetic DM, accepted guild and revoked guild sources. The original tool permission stayed visible. A test operator declined it locally. The sentinel never ran. The first two scenarios each delivered once and the revoked case delivered zero times. The original receipt remained readable after `/clear`. A disposable Darwin copy omitted the Linux-only `/proc` subdirectory hook assertion. It was not counted as passed. The separate plugin lifecycle checks passed with Node 24.17.0 on the frozen source.
- Rebuilt Go fixtures offline using Go 1.26.5 for Darwin arm64. The v0.29.25 Discord fixture, v0.29.26 general-file fixture and `f26648d6` mailbox, supervisor and synthetic worker fixtures passed **29 scenario runs, 41 test executions** across 17 distinct opt-in tests. Cases include quota, manual intervention, parking, attachments, worker wake, cancellation, late replies, stale proposals, expiry and interrupted handoff. Log SHA-256 `52b9fcf5dca7ab45db08b6e119df8f3cdbc75927c3dbc060453ff5b7b108f972`.
- The old supervisor accepted the original 1.0.22 control. It lacks the new inbox capability, so a 1.1.0 connector must refuse before sending input. The quota test now checks a visible `resume_unverified` hold, an unchanged predecessor, no live successor on the wrong account, one successor when the original synthetic account returns, and clearance of the hold. This replaces the earlier assertion on the raw failure string.
- A separate offline Linux ARM64 job used the original Go v0.29.25 fixture inside a distinct network namespace with only loopback. Seven incomplete or damaged history attempts left the Go ledger unchanged. One capture and one reread preserved its gap marker, compacted receipt and one new prepared item. There were zero Discord POSTs. Ten retained-state tests also passed. Result SHA-256 `50d6bcd17fc35700ee50ef0f36092c48adbbc3cfb5bc2ffb56b39bd805078431`.
- Source-built, unchanged `Inbox::open` readers from 1.0.16 and 1.0.22 opened six writable test ledgers twice each. All eight v2/v3 opens passed. All 16 v4 opens refused before mutation, including both provider slots. Content, identity and metadata of 21 filesystem entries stayed unchanged. Input manifest `2e93bc7e61b34d998c2a79a7c835bd8356824cc3998ce02157b599f5d17650a8`, result `82203e9c3f99963d3b02459e12b9d80e758949a43c8998ee032be279c2cc15a4`. These refusals protect the new inbox. They rule out treating an older executable as a general recovery option after activation.

The unmodified connector and supervisor also passed six installed handoffs with simulated quota exhaustion. Four moved from Claude to Codex and two moved in the reverse direction. Two cases were already part of the 18-case manager suite. Each recorded one rate-limited request, one successor generation, one turn with the original request and predecessor note, and one published result. The deliberately delayed observer controls below form a separate group.

A test-only variant of the park and status-line fixture preconfigured Claude Code's `voice.enabled` with `hold` and `tap` in two disposable homes. The 2.1.353 CLI completed its typed task and the original settings remained identical in both. This measures coexistence with those settings. It does not demonstrate native microphone transcription or changing `/voice` during a call. [Claude Code dictation](https://code.claude.com/docs/en/voice-dictation) needs a local microphone and a Claude.ai account. SSH is unsupported for that feature.

| SHA-256 of private summary | Fixture |
| --- | --- |
| `4d3c465d6ef14610cbff75211d469bcdbfc9239419114cc657cf2bac0ab437bd` | 18 manager runs, 2.1.353 |
| `744389d82bb22548085358f3a72216438ba45eef11fbcbdbc944e48aba4fffa5` | Two manager runs, 2.1.329 |
| `9b1d2af7da640480225ebc6b0514fa28c67ac402ce91848e7dc4e063d0ebf896` | Three worker scenarios |
| `4835b5b4a0b80a674f9d63e67b3c264a6784b4b9478dc2d838f3f1540be54e4b` | Four additional quota handoffs |
| `b813c57a35a39afab82087e4204ca04f2a8941cec2e80d2bf1e189c46dda58ec` | Two voice-enabled settings profiles |

### A reply that arrived before the recorded turn

One installed Claude-to-Codex handoff on `f551028e` had a successor, a single matching prompt and a closed native `publish` call, yet no outbound publication. Two further forward handoffs, a reverse handoff and four traced repetitions succeeded. The first failure did not retain the tool result. The original cause cannot be proved retrospectively.

On `6b5ec599`, two independent controls reproduced the same failure pattern. A test-only dispatcher case presented the exact admission as prepared on the first read and running on the next. The old bridge returned unconfirmed. In a disposable source copy, the Codex observer waited 500 ms before recording the first admitted user message. With the installed clients, the private bridge read a prepared input while the actual native call was already waiting. It rejected the call in 144 ms and retired the turn with zero publications. The old fixture’s wait was shortened to 45 seconds in this negative control. The model stub closes the turn even on a failed tool result.

The new path uses the existing bounded wait for an exact active Codex call. It verifies a fresh matching running turn before preparation. Unknown input, a different turn and replay of a retired publication still fail. With the same delayed supervisor and the corrected connector, three independent runs acknowledged exactly one published result each. The simulated model saw a prepared receipt in 549, 573 and 571 ms. That interval measures the native tool exchange. The dispatcher does not retry a submission.

| Local evidence | SHA-256 |
| --- | --- |
| Unmodified behavior plus new dispatcher test | `a1edc3781b7e3315222a005a600296076ad6b218437df3c7cc133c5269cb8a4d` |
| Delayed observer before the fix | `bb3ec1bfbfdb3cb114e375b55ab45c1cbf38e5680f9628720b0b5fc0e220d26f` |
| Three focused Rust tests after the fix | `3b85dfeb91a9822afe89ce5ed5e7b37d3b36e6da79baed0c162c00fbf83cea9c` |
| Three delayed installed-client handoffs after the fix | `546944b35a5f3fb41a872ede6b31c728886510706b74bced178258a68a33f45f` |

### Two spoken turns on the same manager

Each provider ran once with its installed client, an unmodified development supervisor, a test connector and a blocked primary writer. Five synthetic 20 ms frames started the first question. The fixture asked the manager to remember amber, then asked for the color without naming it again. The local model checked that both the previous question and the previous reply were in context. The second question used a distinct frame value. The checks required distinct operations, input nonces, native turns, publication tool calls and delivered message IDs. The Discord call ID, generation, speaker and target stayed the same. Both exact frames arrived in order. The same manager remained active after hangup. No controls were missed. No test process or socket survived.

| Installed client | Private command ACK | Armed | First reply and frame | Follow-up to second frame | Hangup and continuity checks |
| --- | ---: | ---: | ---: | ---: | ---: |
| Claude Code 2.1.353 | 8 ms | 5,327 ms | 8,276 ms | 2,581 ms | 17 ms |
| Codex CLI 0.179.0 | 12 ms | 1,923 ms | 4,600 ms | 2,698 ms | 13 ms |

The first three columns of timings start at the command. The follow-up and hangup have their own clocks. A frame reaching a local sink establishes the delivery order. The simulated Gateway, REST, room helper, speech services and model have no listener, device latency or network cost. These single local observations cannot establish live conversation or tail latency. The deterministic regression separately forces early publication, since an installed client can finish without hitting that ordering.

The archive at `c6426b81` had 428 files. After the supervisor build the harness checked that only the five expected test additions differed. Private manifest of 36 artifacts `bddeb858f0ed0adaa22c96a55c99818c97083ee640a5f1d1d5a294acf4d6e6e8`. The independently built development CLI was `f0d9424047be07f9e41e9a0328ff67ef93cb2a295b2f48c5e853a568c9af0724`, test executable `788afce44a1f7c91d1f6439e78787bc05320d1e428f6d53c4c21d0dfc972aed0`. A prior run on `00c056e3` timed out in the fixture's process inventory before any native manager started. The reaper verified no surviving children. It was excluded from the successful samples.

### User service lifetime

A second no-network ARM64 guest used the same LinuxKit kernel and test executable. It started systemd 252.39 as PID 1 with a non-login fixture user, a delegated user manager and D-Bus. The stock `a_scoped_child_outlives_a_oneshot_unit` test ran its helper inside a transient oneshot service. The child in its own user scope survived service completion. Its ordinary sibling did not. The short-lived sibling's PID came from the helper, since the independent sampler saw only the survivor. At drain, neither child nor a transient scope remained. The user manager stopped and the VM shut down. Result `ccab09e6733dfeeb57a0baaee964d219b4d5b3e7971f0d2451fb0fd57d72acd4`. This is a service-lifetime check. It exercises neither a PAM login nor an actual package transition on a production machine.

## Responsiveness during stalls and saturation

The [loopback runner](../../scripts/verification/discord_controls.py) exercised 100 separate integrated trials and 100 saturation trials per platform. Each integrated run held the primary writer, stalled a simulated supervisor and a REST request, seeded 30 synthetic agent rows, sent five actual read commands and injected a failed launch callback. Each platform returned 500 of 500 integrated reads, with all 100 injected failures counted and no additional misses. A separate saturation fixture measured five sequential canned replies with the action queue full. It then filled the read queue and tested hangup and heartbeat independently of the blocked callbacks. Each of 100 runs counted three unserved requests, one per queue, for 300 rejections per platform. The test makes no successful-status claim when the read queue itself is full.

All times are milliseconds, **median / p95 / worst**, with 100 observations per cell. P95 uses nearest rank. Saturation measured the slowest of six local hangups per trial separately. The Linux ARM64 VM shared its host with build work. Local callback times exclude the public Discord network and rendering on a user device.

| Operation | Mac, held | Linux, held | Mac, action queue full | Linux, action queue full |
| --- | ---: | ---: | ---: | ---: |
| Status | 6.96 / 10.67 / 15.01 | 3.56 / 11.54 / 25.18 | 1.96 / 4.14 / 23.12 | 2.42 / 4.96 / 21.34 |
| Queue | 11.40 / 15.07 / 29.52 | 5.14 / 20.71 / 33.74 | 1.74 / 2.66 / 5.72 | 2.64 / 6.52 / 34.25 |
| Pending | 15.15 / 19.79 / 43.26 | 7.00 / 25.41 / 36.16 | 1.74 / 2.81 / 35.99 | 2.76 / 5.83 / 36.15 |
| Agents | 19.06 / 24.44 / 45.28 | 9.17 / 29.97 / 43.96 | 1.75 / 3.22 / 15.17 | 2.84 / 4.29 / 12.81 |
| Recover | 22.07 / 37.87 / 46.50 | 11.65 / 36.16 / 47.25 | 1.74 / 3.81 / 16.07 | 2.76 / 4.29 / 120.15 |
| Heartbeat | 0.47 / 0.98 / 6.13 | 0.19 / 1.98 / 4.18 | — | — |
| Local hangup fence | 0.84 / 5.25 / 9.93 | 0.92 / 8.51 / 13.07 | — | — |
| Hangup receipt | 6.01 / 9.01 / 26.26 | 3.08 / 10.65 / 32.33 | — | — |

| Host | Held RSS MiB | Held CPU s | FDs sampled | Shortest hold ms | Saturated RSS MiB | Saturated CPU s | Slowest of six hangups ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Mac | 26.59 | 0.236 | 24 | 165.88 | 20.52 | 0.070 | 0.12 / 0.18 / 0.69 |
| Linux guest | 100.39 | 0.165 | 24 | 156.37 | 100.39 | 0.095 | 0.26 / 0.55 / 1.08 |

RSS and CPU are maxima per test process. The FD column is the maximum of the in-test descriptor samples. The measurements do not quantify full provider resource use. [Recomputed summary](personal-discord-1.1.0-data/controls.json) · [Mac samples](personal-discord-1.1.0-data/controls-darwin-arm64.jsonl) · [Linux samples](personal-discord-1.1.0-data/controls-linux-arm64.jsonl). Each sample contains only test names, counters and timings.

To rerun, supply the unit executable from the locked workspace build. Use a new private output directory and a short temporary path for Unix sockets. The driver selects only its named synthetic tests.

```sh
python3 -I -B scripts/verification/discord_controls.py "$test_binary" "$fresh_output" --trials 100
```

## Terminal and workload checks

### Shuffled PTY comparisons

The final trials used the [existing PTY driver](../../scripts/verification/parity/README.md) with a disposable timing change. They compared the executable from each package with signed Go 0.29.32 at `6a796e58927cba2341d2a1764d14f4707095470b`. Seed 20261219 shuffles the 100 distinct seeds 1–100. For each seed, generate seven delays from `random.Random("pty-v1-" + str(seed))` with `choice([0, 1, 3, 8, 16, 32, 64])` milliseconds. Apply the same delays on both sides before spawn, attach, echo, resize, detach, board exit and termination. One timing schedule tests the existing terminal fixture, with separate homes, no real providers and a clean supervisor per arm. This is one lifecycle scenario. Additional races and OS-specific service behavior require separate evidence.

Each platform passed all 100 comparisons and the Go/Go control. The deliberately different echo failed at the expected worker-echo observation. All 700 requested delays per platform matched between reference and candidate. Neither side reported a surviving process after any run. The separate harness controls on both platforms also detected a driver timeout and forced driver exit. On macOS the echo mismatch was replayed from its original receipt. The signed ARM64 Linux and universal Mac Go archives were checked against the signed checksums.

| Test host | Run time including two controls | Receipt SHA-256 | Samples |
| --- | ---: | --- | --- |
| Mac arm64 | 669.76 s | `e4005dad95634e2b27bf16d4f35f57019556d71be8114239453738b569d50522` | [Mac](personal-discord-1.1.0-data/pty-darwin-arm64.jsonl) |
| Linux ARM64 guest | 555.20 s | `02fcf7b33c0d6815afbfde22df59d15e65c65b2c09bd018b2142a7c5877bac2f` | [Linux](personal-discord-1.1.0-data/pty-linux-arm64.jsonl) |

These comparisons used the same timing driver on both platforms. Its SHA-256 is `67a7e5cc6714ffcb495701d5856faf6f0132f42d9e1eb846f1d1f8d0de501e2b`. Each published sample includes the seed and result, requested waits in milliseconds, observed waits in nanoseconds for Go then Rust, process cleanup counts, and the private receipt digest. The Linux VM ran concurrently with package work. Duration is recorded for reproducibility and does not establish comparative speed.

### First paint, echo and idle CPU on the Mac

**The public PTY first-paint budget was missed.** The [standard comparison](../../scripts/verification/m11_performance.py) alternates order and measures from before the PTY helper starts until all 50 session labels are visible at 120 rows by 200 columns. The [post-dial probe](../../scripts/verification/m11_post_dial.py) measures the distinct subscription, roster and first render interval. Both ran after builds ended. This was the working Mac, so the runs are calibration data and have no quiet-host certification.

| Measurement | Go 0.29.32 | Rust 1.1.0 | Target |
| --- | ---: | ---: | ---: |
| 25 full launches, ms p50 / p95 / p99 / max | 92.11 / 140.73 / 162.88 / 162.88 | 68.64 / **112.98** / 115.92 / 115.92 | p95 below 100 |
| 25 post-dial renders, ms p50 / p95 / p99 / max | Separate historical test | 1.25 / 2.15 / 7.69 / 7.69 | p95 below 100 |
| 1,000 PTY echoes after 64 warmups, ms p50 / p95 / p99 / max | 0.063 / 0.084 / 0.097 / 0.153 | 0.033 / 0.041 / 0.048 / 0.096 | p95 below 10 |
| 60 seconds idle, daemon and three shims, percent of one core | 2.78% | 0.53% | at most 5% |

Both sides also completed 100 attach and detach cycles. No timeout or surviving process was recorded. [Original sample arrays and diagnostics](personal-discord-1.1.0-data/terminal.json) preserve the missed budget. Test source and thresholds were unchanged.

A follow-up used the same unmodified paint method, sandbox and session count, with 25 launches per executable. The two Rust versions paired directly measured 69.39 ms p95 for 1.0.22 and 66.64 ms for 1.1.0. Paired separately with the Go control, they took 114.07 ms and 106.03 ms. Both showed the longer tail in the latter setup.

Two additional diagnostic passes changed only the disposable PTY helper. A timestamp immediately before executing the guarded command showed that in the Go and candidate pairing, the time **before launching the guarded program** was 95.05 ms p95. The remaining interval, including the timestamp write, sandbox entry and the board, was 16.07 ms p95. Percentiles are calculated independently. In the other pass the helper performed only the controlling-terminal setup and the same guarded exec. The candidate measured 85.06 ms p95. This locates a large source of variability before the board starts. It does not establish a cause for every slower sample or replace the original result. Recheck on quiet native systems under `agents-tracker-twyc.8.7`.

### Short mixed calibration

A native macOS run with the exact archived executable and installed OpenCode 1.19.3 used loopback inference, simulated Codex and Claude workers, a synthetic Discord receiver and manual schedule ticks. A copy of the [existing guarded runner](../../scripts/verification/opencode-rust/queue.py) used one 90-second stage at three-second intervals with a restart every fourth input. The scratch sandbox also denied access to host user profiles and login services and removed third-party shell paths from provider launch. The watchdog, cleanup, budgets and result checks stayed enabled.

The run covered **92.536 seconds**, 21 inputs, 21 operator attachments, 21 simulated Discord publications, 10 cards, 28 local provider calls, two observed schedule ticks with two completions, and five restarts. Maximum dispatch time was 269 ms and maximum rejoin time was 380 ms. Cleanup passed. The peak sampled RSS was 12.17 MiB for the daemon, 12.63 MiB for the main shim and 1,216.61 MiB for the separate OpenCode provider process. [Summary](personal-discord-1.1.0-data/mixed.json) · [27 resource samples](personal-discord-1.1.0-data/mixed-samples.jsonl).

This is the shorter replacement for the waived mixed test. It gives no evidence about 24-hour resource growth, real timers or Discord network latency.

## Distribution rehearsal

Two local builds from `c6426b81d4af50141a8eb004276ea8f39faa0dea` produced seven identical unsigned files. Pass A took 726.265 seconds and B took 679.750 seconds, including their independent target builds. The four targets are the arm64 and x86-64 Mac slices in one universal archive and the ARM64 and AMD64 Linux archives. Both Darwin slices passed the strict ad hoc code signature check. These were the unsigned inputs for the [production signature checks](#signed-upgrade-trials).

| File | SHA-256 from both passes |
| --- | --- |
| `checksums.txt` | `8253595f4ac6279f709bb4f25c2386acb8571b9b759538d1ab800e57a4d6ab98` |
| `rust-native-preview.json` | `7eb376f093da936905477196405dc069749d11bd796da7be1f5a186686fb630d` |
| `swarm-rust_1.1.0_darwin_all.tar.gz` | `c81cdab75eb07d5341d3478009399611ad66794c7fa01bfb75a902a0c302ecb9` |
| `swarm-rust_1.1.0_linux_amd64.tar.gz` | `3e90031480c3bf5630e72d5e53b403c4c2f2fc1a22649e44215875d811c55832` |
| `swarm-rust_1.1.0_linux_arm64.tar.gz` | `bb2d53c1c83f868f855214233a4d948fb4ddc7a7590a63594cf859a61c2fb420` |
| `swarm-rust-install.md` | `aaf0bb8881237860737faa9d559c30202014d2d618cf15968598b2f8035f95fe` |
| `swarm-rust-install.py` | `e0cd1eeed0f40fc4f17ca6d29f1684a498d2ae4f8fe61dc86e0e705e7b805869` |

Preflight `acf9bdc02753f2f23403411f8d013805ffe328b2a60cfa62cc900d8b70eb2611`. Comparison `107ca8f40306eb9c2c8f4be6c8fd1113c4369da3c519e112b323dad36bd6588b`. Per-slice and module inspection `25f09ff454e30f95bde3c461badf540251860fc78dfeb708ed89c8cc81900cc7`. Binary hashes, file counts and tool versions are recorded in the [package evidence](personal-discord-1.1.0-data/packages.json). These are comparison values for the test builds. Use only a verified signed release for installation.

### Package contents and platform floor

The [unmodified build script](../../scripts/release-rust.py) at `e0cd1eeed0f40fc4f17ca6d29f1684a498d2ae4f8fe61dc86e0e705e7b805869` ran twice on a private detached checkout. Each pass had an independent Cargo target and Zig caches. Both used the locked source, checksummed registry inputs, the pinned four Node archives and upstream DAVE input. The disposable build environment used three Cargo jobs, no inherited Swarm or provider configuration, offline Cargo and lock-resolved npm with lifecycle scripts and links disabled.

| Input | Recorded value |
| --- | --- |
| Host and compiler | macOS 27.2.1 build 26B131 arm64, Rust 1.99.1 `58cf8f9c35b355199727627d07ae34a4e2846d67` |
| Tools | Apple clang 15.0.0, SDK 14.4, ld 1053.12, Rust LLD 23.1.1, Zig 0.17.1, Python 3.11.2 and OpenSSL 3.6.2 |
| Dependency graph | 216 registry records for Swarm, 231 for DAVE, 412 distinct locked archives, 30 npm lock records and 660 notice files. No third-party version changed from 1.0.22. Only Swarm's own version changed in Cargo.lock. |
| Cargo and npm locks | `d36d68a7a4a3b5b59806ac45fdbc53cc27ea0210aa2e4d40c60dbf0a8e6f707f` and `737a3dc1724ac600280e5c714d2896e56d49d830b0c17814262f3e88bff2f479` |
| Media | Node 24.17.0. Embedded media pin digest `fe25a9b33cf2395c2c07fc2c8728be9b5bb837da61b7363425b7099d2eef1409`. The repository public root digest stayed `64f2cb58d33e9dc89706f1a8f4237b91e129d728cddb48dfff55e7b0cf2c8a71`. |
| Release card | 1.1.0, `rust-native-preview`, runtime 2, protocol, media protocol, shim wire and state ABI 1. Forward adoption and rollback source lists remain empty. |

Both Mac executable slices declare macOS 12.0. Their bundled Node binaries declare 13.5. The DAVE modules declare 11.0 on ARM64 and 10.13 on x86-64. The external load commands name system libraries only. The addon’s upstream build path is its own Mach-O identifier. The inspection initially counted it as a dependency until the load commands were checked separately. Full voice requires a machine suitable for the bundled runtime.

Both Linux Swarm executables are static musl builds with no dynamic loader or dependencies. The Linux Node binaries require GLIBC 2.28, GLIBCXX 3.4.21 and CXXABI 1.3.11 in their symbol tables. Their ELF notes list Linux ABIs 3.2.0 on x86-64 and 3.7.0 on ARM64. The DAVE modules reference GLIBC versions up to 2.14 and 2.17 respectively. The ELF notes for the CLI give no kernel floor. This is a static inspection, with no claim of support on the oldest versions. The inspector used the original bytes and treated binary data inside ELF notes separately from the text fields.

### Installation and local voice media

The first installer checks used temporary root and delegated signing keys. They verified that the original seven files were unchanged and discarded the private test keys. Both archive verifiers and the [installed board harness](../../scripts/verification/parity/installed_board.py) ran on temporary prefixes. All three PTY runs confirmed media startup, successful reattachment to the same surviving worker after daemon replacement, a held writer until exit, terminal restoration and an empty surviving-process list.

| Machine | Installation and PTY receipt SHA-256 | Fresh separate media check |
| --- | --- | ---: |
| Mac arm64 | `c9eb67e1a245b5700081a5b684d0e856dab9bcd9e43a1ac2ee238e40f59c6a60` | 2.387 s |
| Mac x86-64 under Rosetta | `dbba826214136636f335b8bc6c8f57ab31c072004c6c8ce557e093374e8f478a` | 25.592 s |
| Linux ARM64 guest | `4d2ff9522c1e1c31ba706e652d42f717d3a2d35e1301e8310aaf171e521d358b` | 0.593 s |

The separate media check measures elapsed time from the command through both phases, including the first Node startup. The actual post-start codec check still has its original three-second deadline. The longer translated result demonstrates why measuring a warm process alone would miss a startup problem. Physical Intel performance remains open.

All three environments also passed the matching architecture check, restricted helper test, 18 Node media tests and a native membership fixture with encrypted two-way Opus in both RTP modes, key rotation and removal. The two ARM64 test binaries checked the runtime pin separately. The translated slice ran its own release self-test and the pinned Node through Rosetta. These checks used local peers without a live Discord voice server. Media receipts for Mac and Linux respectively are `b12134ac518be5ce39b0055f29174f8c872372205f37a2f5e3ff874ff9545aac` and `b83a214cda45c08454bc64cfb36ee6b795a1c1c21e9683f71784839445dfa740`.

### Cold upgrade and rollback

Before the trials the verifier authenticated the earlier releases using the repository trust root. The following steps ran on clean prefixes in a Mac arm64 home and a Linux ARM64 guest. Each held a real writer across activation, checked deferral, released the writer, activated offline and checked the selected executable and bundled media. The synthetic trust hierarchy authorized copies for testing only.

| Starting point | Observed on both systems |
| --- | --- |
| 1.0.16, original managed prefix | Direct staging refused the newer capability without changing the current installation. Going through 1.0.19 activated the candidate. Rollback then refused the existing older generation pin and left the candidate selected. |
| 1.0.16 retained beside a clean 1.0.22 prefix | The original stayed unchanged. The separate prefix completed activation and rolled back to 1.0.22 before new writes. |
| 1.0.19, clean prefix | Activation waited for writer release. Clean rollback returned to the expected 1.0.19 generation. |
| 1.0.22, clean prefix | Activation and clean rollback passed. Trying to restage the abandoned version returned a hold. A separate installation recorded a possible write, then correctly refused rollback. |

The trigger for the last marker was `swarm discord controls --help`. The managed entry point conservatively records potential effects before reaching that subcommand. An earlier harness expected automatic restaging after rollback. The subsequent test explicitly requires the hold, then uses an independent prefix to verify post-effect refusal. Nothing overrides a generation pin or clears a hold. The translated Intel release and media check also passed after activation from 1.0.22. These checks make no claim about migrating a populated production installation or recovering a newer inbox with an older binary. [Per-case receipts and source identifiers](personal-discord-1.1.0-data/cold-transitions.json).

Private transition digests for the Mac and Linux guest are `34e2fdf27686fb2805a1bc0894873ec4fcb9b34314ddcdb93a4156bce29d5c27` and `9573e0556e9021a3c8345429f47fc9941c89bdbcc34589c3b3b11a6ccda1fffb` respectively.

## Signed upgrade trials

These follow-up checks used the two matching builds of `c6426b81`. The locally trusted public key matched the tracked PEM. The previous authorization was verified against that root and expires on 7 March 2027 at 00:00 UTC. The release signer signed the exact checksum file from the two builds. A separate Rust verifier unpacked every archive and rejected deliberately incorrect digests. [Signed package hashes and results](personal-discord-1.1.0-data/signed-trials.json).

The Mac trials used a fresh managed installation, a real terminal and a synthetic worker. The packaged helper passed, the terminal was restored, and the worker survived supervisor replacement. The writer lock remained held until the worker exited. The same trial passed under Rosetta. Gatekeeper rejected a quarantined copy. This release has ad hoc Mach-O signatures and a separate release signature. The tests establish neither notarization nor a physical Intel Mac result.

Two isolated Homebrew installations used a private tap and a local download cache. The first installed 1.1.0 directly. The second installed 1.0.22 and ran a Cask upgrade to 1.1.0. Both selected the same executable as the signed Darwin archive and passed `release-check-media`. Native self-update refused the Cask installation with `refused-owner`. The temporary prefix was classified as `unknown`. Homebrew retained responsibility for updates.

The Linux ARM64 guest used an isolated LinuxKit kernel, unprivileged user, ext4 test volume and no network device. An initial guest setup lost directory permissions, then lacked a Python executable on the synthetic worker's restricted PATH. Restoring the pinned userspace and its standard Python path fixed the fixture. The installer rejected a non-private parent as intended. After verification of the archive, the CLI and Python installers independently installed it in private directories. Both returned the frozen release card and passed the media check. The Python-installed managed prefix also passed terminal and supervisor recovery.

### Managed installation and recovery

On macOS the original published 1.0.16, 1.0.19 and 1.0.22 packages and the new packages all verified against the pinned public root. These trials used the production signatures. The earlier [rehearsal under temporary keys](#cold-upgrade-and-rollback) is retained for comparison.

| Starting state | Signed result |
| --- | --- |
| Clean 1.0.19 or 1.0.22 | The writer lock deferred activation. After release of the lock, offline activation, media verification and clean rollback passed. Restaging the abandoned release on 1.0.22 returned a hold. |
| Separate 1.0.22 trial with a potential effect | Even opening `discord controls --help` created a conservative write marker. Rollback refused and the new version stayed selected. |
| 1.0.16 in place | Direct staging refused before switching. Passing through 1.0.19 activated 1.1.0 but retained an old generation pin that blocked rollback. Keep the pin intact and avoid recommending the in-place bridge. |
| 1.0.16 with a separate, clean 1.0.22 prefix | The independent prefix activated 1.1.0 and rolled back to 1.0.22 before any new effects. The original prefix stayed on 1.0.16. |

A further Mac trial used a real 1.0.16 supervisor, a synthetic worker and a populated state directory. After the worker and supervisor stopped, the harness saved a private copy and compared the content and modes of the regular files. A separate, signed 1.0.22 prefix was upgraded to 1.1.0 and reopened the drained state. The old stopped row remained visible. A second worker ran and stopped. The updater refused rollback after possible effects. Restarting on 1.1.0 retained both stopped rows and admitted a third worker. The original installation's content and modes were unchanged.

In a separate test-only build from the same source, the real inbox code opened synthetic version 2 and 3 histories. Version 3 held a pending voice request as well as text. The activation path upgraded each to version 4, preserved the messages and pending counts and admitted one additional text request. A second reopen and replay did not duplicate the request or change the saved bytes. No live connector or customer history was used. This evidence covers forward restart and a separate offline inbox transition. It does not establish live transfer of grants, restoration of production backups or a safe downgrade after writes.

## Additional Mac timing

Two further full calibrations measured 100.72 ms p95 with Python 3.12.12 and 132.07 ms with the system Python 3.9.6. A subsequent batch fixed the interpreter at 3.12.12 and ran three complete trials in sequence. Each used 25 cold board launches at 50 sessions, 1,000 echoes, 100 attach cycles and 60 seconds of idle observation per executable. The release executable, Go reference, scripts, timer boundaries and thresholds were unchanged. [Samples from all five runs](personal-discord-1.1.0-data/terminal-rechecks.json).

| Batch run | Rust first paint p95 | Go first paint p95 | Rust echo p95 | Rust idle, one core |
| --- | ---: | ---: | ---: | ---: |
| 1 | 91.25 ms | 116.08 ms | 0.066 ms | 0.44% |
| 2 | 97.75 ms | 112.05 ms | 0.054 ms | 0.44% |
| 3 | 86.77 ms | 112.07 ms | 0.088 ms | 0.43% |

Rust met the numerical budgets in all three batch runs. Go exceeded the first-paint target in each. Neither left surviving processes. These are shared-host calibrations. The operator did not assert that no concurrent workload was present. The [earlier misses](#first-paint-echo-and-idle-cpu-on-the-mac) remain part of the result.

## Native Linux AMD64

The release trial used the signed Linux AMD64 archive and nine separately cross-built tests from the same frozen source. The CLI for integration tests is a test build. The installer, terminal recovery and packaged media used the release binary. [Test identities, previous attempts and results](personal-discord-1.1.0-data/linux-amd64.json).

The initial fixture exposed missing directory birth times on tmpfs, remapped owners of system executables, and an unavailable OpenSSL configuration. A later service test could not find the copy utility used by the simulated service manager. The corrected fixture added the missing utilities, included the system OpenSSL configuration, used a private verified copy of the system shell and ran as an ordinary user on a temporary ext4 volume. The Linux network namespace had only loopback. The host's live Swarm state and project volume were absent. Both the outer and nested PTY environments passed directory and regular-file birth time checks. The service-manager integration test used stand-ins in the test namespace.

The shared machine had limited persistent storage. The test volume used shared memory with more than 5 GiB available after formatting. Each test scope limited memory to 1,200 MiB and CPU to three cores. The signed installer run used 242 MiB of the private volume. The volume was unmounted and its backing image removed at exit. This is a native process and filesystem check. It does not qualify persistent storage growth, a dedicated performance host or a production service cutover.

All 748 unit and 22 integration tests passed on the same binaries, plus eight selected opt-ins. The bundled helper passed 18 Node tests and the DAVE exercise with bidirectional Opus, both RTP modes, counter wrap, replay handling, rekey and removal. Both the native CLI and Python installers verified the release and ran the packaged media check. The release cards matched. The managed Python installation passed supervisor replacement and recovery to the same worker, terminal restoration and writer release with no surviving processes.

The [100 shuffled x86-64 comparisons](personal-discord-1.1.0-data/pty-linux-amd64.jsonl) used the same timed PTY driver, seed order and seven-delay schedule as the Mac and ARM64 checks. All 100 matched the Go behavior. The control matched Go against itself, and three deliberate failures detected an echo mismatch, a timeout and a killed driver. Both sides received the same 700 requested delays. The measured waits varied with scheduling. The watchdog checked memory, memory pressure and test-volume space between runs. The minimum available memory observed at those boundaries was 9,713 MiB. The minimum test-volume reserve was 5,682 MiB. No trial reported a surviving process. The 102 runs including the positive and echo controls took 466.6 seconds in total. These schedules vary the timing of one attach and recovery scenario.

The [native control samples](personal-discord-1.1.0-data/controls-linux-amd64.jsonl) include 100 integrated stalled-manager cases and 100 separate overload cases. All 500 integrated reads returned with zero unexpected misses. The largest p95 across the five operations was 34.61 ms and the slowest single read took 45.29 ms. The run counted 100 deliberately injected failed callbacks and 300 overflow rejections. The slowest logical hangup among the saturated cases took 8.98 ms. These are loopback results.

The unmodified [50-session comparison](personal-discord-1.1.0-data/terminal-rechecks.json) measured **135.78 ms** p95 from PTY start to first complete board for Rust and 439.66 ms for Go on this shared machine. Rust exceeded the 100 ms budget. After connection the Rust render probe measured 3.73 ms p95. The Rust echo p95 was 0.195 ms and idle use was 0.33% of one core. The short render measurement does not replace the full launch result. Both harnesses completed cleanup.

Using the official Linux 1.0.22 archive and release trust root, the clean managed prefix staged 1.1.0, deferred activation with a held writer, activated once released, verified packaged media and rolled back before any possible writes. Restaging returned a hold. The test volume retained at least 5,250 MiB free.

## Distribution checks

[Rust 1.1.0](https://github.com/Nathandela/swarm/releases/tag/rust/v1.1.0) was published at 10:49 UTC on 20 December 2026 and confirmed as GitHub Latest. The tag resolves to the frozen source. [Distribution receipts](personal-discord-1.1.0-data/distribution.json) · [Release procedure](../operations/rust-preview-release.md)

| Channel | Post-publication check |
| --- | --- |
| GitHub | All nine files downloaded independently from the draft and again from the public release matched the signed set. The verifier accepted all three archives. A new managed Mac installation from the public download passed media startup, terminal recovery and writer cleanup. |
| Homebrew | [The tap update](https://github.com/Nathandela/homebrew-swarm/commit/a90906deae26b76a239e34275c6283ed8024f40b) changed only the version and digest in the Rust Cask. A fresh checkout of the public tap, an empty download cache and a new Homebrew installation directory fetched and installed the exact Darwin archive. The executable digest matched and the media check passed. |
| Managed updates | The three new versioned archives matched before metadata changed. The checksums file was replaced last. All 39 prior versioned archives were retained. The nine current files on `rust-native-preview-v2` matched the public release. The feed remained a prerelease. A fresh 1.0.22 managed Mac installation discovered, staged and activated 1.1.0 from the actual feed with no distribution override. The trust root stayed unchanged. The selected executable and media check passed. |

The checks used disposable prefixes. They did not change running production services or register any commands with a live application.

## Remaining release conditions

The [original candidate decision](https://github.com/Nathandela/swarm/blob/9836c5b5395dbbcd88c91d74fe8dc188ab858bc6/docs/verification/personal-discord-1.1.0.md#remaining-release-conditions) predated production signing, native AMD64 trials and the separate-prefix recovery drill. The scope of this release is the tested packages with optional private controls. It does not certify every production workload or a migration of an existing service.

- **Voice and Discord** remain subject to the [live validation program](../specifications/production/voice.md). There was no live slash-command registration, hosted speech test, consenting listener trial, team call, long call or mobile playback measurement. Treat command voice as experimental.
- **Platforms and load** still need physical Intel Mac evidence, an idle dedicated host for timing, sustained production workload coverage and broader service-manager trials. The Mac tests used Rosetta for x86-64. Neither a clean local signature check nor the Cask installation establishes Apple notarization.
- **Migration** from a live older service, recovery of external side effects and real-world backup restoration still require operator-specific testing. No legacy pin was removed. There is no qualified automatic adoption or rollback source in this release.

The 24-hour mixed trial was explicitly waived. The short calibration above is the only mixed duration claimed here.
