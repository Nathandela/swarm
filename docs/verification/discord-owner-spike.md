# Owner controls and voice experiment

19 December 2026, Darwin arm64. Source `331a194f7839764af8f363f657543696776011cc` on the test-only branch, product baseline `8d62d0db`. These experiments exercise the feasibility of the [1.1.0 design](https://github.com/Nathandela/swarm/tree/feature/discord-owner-1.1.0/docs/specifications/production). No runtime command is registered by this branch.

## What passed

- The real Gateway driver advanced through an unsupported interaction. Initial ingestion and repair skipped an ordinary personal type-19 reply. The same text as a new DM entered once. A parked view could coexist with a route hold. These are reproductions of limitations.
- An isolated control consumer shared the real Gateway codec with a loopback peer. With the writer held and a callback paused the Gateway still answered a heartbeat. Twenty seven-command bursts gave 140 successful HTTP 204s. Values below include receive and HTTP handling in burst order. They exclude external networking and native jobs. Roster and launch handoff were synthetic. Cancellations rechecked an exact prepared row under the existing writer and survived reopening. Changes, accepted or claimed input, foreign scopes, stale interactions, lost callback acknowledgements and stale snapshots did not authorize new effects.
- Fifteen real proof-validated synthetic final publications (21,570 characters) and separate typed observations yielded one compact summary and two independent questions (147 characters total). This demonstrates structured presentation, not natural-language extraction. Scope change, cost proof loss, replay, expiry and mismatched identities were tested. The prototype has no production action or billing authority.
- The installed Codex CLI 0.179.0 on a real managed Swarm PTY admitted one opening after duplicate reliable launch. A second client selected that verified thread using the experimental realtime protocol. Pinned Node 24.17.0 and Opus converted synthetic frames from 48 kHz to 24 kHz mono. A local realtime peer received each of 32 frames and returned two unequal chunks per frame. The assembled PCM matched all 32 frames before outbound Opus encoding. P95 measured 45 ms with deliberate 20 ms pacing on this run. Stop was acknowledged, the thread and processes stayed unchanged, and subsequent explicit cleanup verified exit. This measures a local echo, not a speaking model or a human listener.
- Claude Code 2.1.353 on a real Swarm session accepted the exact second prompt once. The model server was local. A repeated launch and semantic send produced one session, one opening and one follow-up. A conflicting launch, no cutover record and altered text were refused. The native prompt, request, assistant and turn completion matched. The worker receipt was only submitted, so delivery needs the stronger manager turn and publication proof. A second run used Unicode and markup.
- One auxiliary synthetic file trial used macOS file synthesis, pinned Opus, CPU Whisper tiny.en, the installed Claude fixture, then synthesis, Opus and transcription again. The 86 input and 78 output packets recovered the intended words, with a capitalization difference in the final transcript. Total time was 15.869 s including model load, guarded launch, retries and cleanup. No hardware, production speech service or encrypted room was exercised by this trial.
- With explicit authorization for a single owner DM, the opt-in transport witness checked the active enrollment, exact bot and human-only DM. It sent one synthetic message with suppressed notifications, no mentions and a disabled control. It edited the same message and confirmed the result by a new GET. No second Gateway, commands, service edits, user speech or live calls. It does not establish callback or media delivery on Discord.

| Callback | Median ms | P95 ms | Worst ms |
| --- | ---: | ---: | ---: |
| Status | 2.76 | 4.39 | 5.29 |
| Agents | 3.92 | 8.81 | 11.22 |
| Queue | 5.39 | 10.59 | 15.03 |
| Pending | 6.94 | 16.30 | 16.50 |
| Recover | 8.36 | 17.48 | 19.08 |
| Launch defer | 9.59 | 18.80 | 22.19 |
| Cancel defer | 10.95 | 20.59 | 24.15 |

## Reproduction

Use private short paths and a clean environment without inherited Swarm session selectors. The macOS Codex wrapper prepares an isolated fixed-ID fixture build solely to preauthorize the exact scratch Unix socket alias. Neither the release build nor the production daemon gains a fixed-ID override. Supply a tested media bundle with its pinned Node binary and dependencies. Use only synthetic prompts.

```sh
cargo test --locked --offline -p swarm --bin swarm owner_spike
cargo test --locked --offline -p swarm --bin swarm decision_spike
scripts/verification/run-macos-live-go-codex.sh "$CODEX" --discord-voice "$MEDIA"
python3 -B scripts/verification/discord_claude_spike.py "$SWARM" "$CLAUDE" 'Please check the blue notebook.'
```

The initial Mac sandbox blocked an undeclared Codex socket. The existing fixed-ID wrapper permitted that test coordinate only. The initial exploratory shutdown observed the child still exiting. A later verified process and birth check allowed only the dead test listener to be retired. The checked fixture waits for the exit evidence. The first peer check compared an integer with a PID and UID pair. The corrected check verifies both values. These are harness corrections. No unknown launch was repeated against a user session.

Locked workspace build, formatting and all-target warnings-denied Clippy passed. With the test modules enabled the ordinary Rust gate passed 563 unit tests and 19 integration tests with 36 opt-ins excluded. The private DM case was exercised separately. The prototype callbacks, actual isolated launches and DM transport are distinct experiments. The shipping candidate requires the combined path, the failure matrix and the separate platform, listener, upgrade and release evidence.
