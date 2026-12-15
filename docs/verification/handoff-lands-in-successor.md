# Handoff lands in its successor

Decision: [ADR-040](../adr/ADR-040-handoff-lands-in-successor.md). Linux x86-64, 2026-12-15. Synthetic inference only, in the native provider sandbox: Claude Code 2.1.347, Codex 0.177.3.

```sh
sh scripts/verification/provider_native_linux.sh FIXTURE CLAUDE rust_cross_provider_handoff.py MODE CODEX
```

The `supervised` and `supervised-codex` modes open the real board in a PTY. They submit the supervised method and check that the source received the instruction. Then they run the instructed `swarm handoff` as the source, because the loopback model cannot run tools. The witness passes only when the board shows the successor attached (`<name> ctrl+q returns to swarm`). The hands-off modes now check the same thing.

## Red (installed Swarm 1.0.16)

| Mode | Result |
|---|---|
| `supervised` | failed: `deadline waiting for board landed in the supervised successor`. The board stays on the roster with the source selected and the successor listed as `from CrossSource`. |
| `hands-off` (temporary screen probe) | already attached to the Codex successor |

With only the board change, the candidate failed 2 of 4 `supervised` runs. The board showed `attach: No such file or directory (os error 2)`: the successor was listed before its shim socket existed. The supervisor's attach now waits for a session that is still starting.

## Green (candidate)

| Mode | Runs | Result |
|---|---|---|
| `supervised` (Claude source, Codex successor) | 7 | passed |
| `supervised-codex` (Codex source, Claude successor) | 7 | passed |
| `hands-off` | 1 | passed, including the new attach check |
| `hands-off-codex` (board change only) | 1 | passed the attach check, then failed the existing `<pointers>` assertion. This is the known newline collapse (bead swarm-nfjo), unchanged by this work. |

One `supervised-codex` run failed in the witness itself: the form opened before the Codex source was idle, so it suggested hands-off. The witness now waits for an idle source and selects supervised explicitly. Two runs before that change and five after it passed; all seven are counted above.

Unit tests: `board::tests::supervised_handoff_lands_on_its_new_successor`, `handoff_follow_ignores_existing_and_delegated_children`, `unfollowed_handoff_child_does_not_attach`, `supervisor::session::starting_attach_tests` (2). Failing first: the methods and fields did not exist.

Gates: `cargo fmt --check`, `cargo clippy --locked --workspace --all-targets -D warnings`, `cargo test --locked --workspace` (485 unit plus integration suites), `test_release_rust.py`.
