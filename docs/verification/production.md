# Production program verification

[Design and exit criteria](../specifications/production/README.md) · Beads `agents-tracker-xq9q`

[Personal Discord 1.1.0](personal-discord-1.1.0.md) records the 19 December design reviews, the owner’s mixed-run waiver, the 1.0.22 baseline and candidate evidence.

## Intake on 2026-12-12

Rust 1.0.15 at `4ec6ba07` is the signed baseline. The checkout at intake was `c2a11b1a`. A fresh local native installation on the 16 GiB arm64 Mac used the verified 98,873,562-byte Darwin archive with the pinned public key. A single `/usr/bin/time -l` sample of `swarm upgrade install` into an empty private prefix reported 370,966,528 bytes maximum RSS and 33.64 seconds elapsed. This is a calibration sample on a busy host. It cannot establish the 10-run gate. The designated Linux x86-64 host was reachable and had about 7 GiB available on its 49 GiB volume. Recheck headroom before each run.

## Design review

Design approval and executable proof have separate dispositions. Resource reviewers required complete installed-member limits, digest comparison before executing a reused slot, no-replace publication and preservation of untracked readers. The Discord review required verified parent mentions during deferred intake and a hold on uncertain store commits. Qualification review retained the 64-session admission ceiling per owner, with independent owners for larger workloads. Release evidence must identify the actual outgoing activation protocol and exact target source.

## Release status

No proposed version has passed production qualification. No native soak, signed candidate installation, real voice audience or release approval follows from the baseline evidence.

Seven independent design reviews passed after revision on 2026-12-12. They covered staging, retention, continuity, Discord, voice, qualification and integration. The accepted changes include signed offline handoff evidence, ordered admission locks, an explicit disruptive fallback, service deferral, preservation of the stop-call latch across Gateway replacement, and fresh participant evidence. This approves implementation only.
