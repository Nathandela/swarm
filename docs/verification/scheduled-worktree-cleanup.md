# Scheduled worktree cleanup

Decision: [ADR-043](../adr/ADR-043-scheduled-worktree-cleanup.md). Linux x86-64, Git 2.34.1, 2026-12-22.

```sh
cargo test -p swarm --bin swarm reclaim
cargo test -p swarm --test clean_worktrees
```

The tests use real temporary repositories with a bare remote, real linked worktrees and the real schedule catalog. The tick test runs in a separate process with its own home directory and the real ownership inventory.

## Red

Each group ran first against entry points that did nothing.

| Group | Result |
|---|---|
| Eligibility, removal, interruption and setting | 19 of 19 failed: nothing was listed, removed or saved |
| Background tick and the hold on new sessions | failed: the worktree stayed, and a session could start in it |
| `swarm clean --auto` | failed: `flag provided but not defined: -auto` |
| Damaged catalog must not hide the report | failed: no report was printed |

An earlier attempt at the first group failed because of a relative remote path in the test setup. It was corrected and rerun before the implementation was accepted.

## Green

| Behaviour | Checked |
|---|---|
| Removal | the directory and its registration go; the branch, run history and saved path stay; `node_modules` does not hold it |
| Limits | one per pass; the newest two and anything under 48 hours stay, also when the clock moves back |
| Kept | unfinished, unreleased or unknown runs; staged, unstaged and untracked changes; `.env` and other ignored files; hidden index entries; submodules; locks, unfinished operations and private refs; stashes; unpushed, detached and abandoned commits |
| Never touched | a symlink or another repository at the path; the source checkout; a worktree that a session, process or another job uses |
| Interruption | removal finished but unrecorded, removal finished with a stale registration, and a partly deleted worktree |
| Tick | off by default; a session without a verified exit keeps the worktree; a damaged setting does not fail the tick |

## Full suite

`cargo fmt --check` and `cargo clippy --workspace --all-targets --locked -- -D warnings` are clean. `cargo test --workspace --locked` ran three times on the final code: 818 passed twice, and once 816 passed with two failures. 39 opt-in tests were not run.

| Failed test | Seen on unmodified main |
|---|---|
| `an_app_server_still_listening_keeps_the_conversation` | yes, in one of three runs the same day |
| `more_than_sixty_four_withdrawn_questions_compact_without_inventing_discord_ids` | not in those three runs |

The second fails with "another instance is already running" when it reopens a lock. A child process starting in a parallel test can briefly hold a copy of that lock. This is the likely cause, not a proven one. The first version of these tests started many more Git processes and made it fail in two of three runs, so the tests now share repositories. They may still make it a little more likely.

## Not covered

- macOS. Open files are read with `lsof` there, and that code has not been compiled or run.
- A real automation host, a multi-gigabyte worktree, or a daemon upgrade during a removal.
- Discord discussions linked to a worktree. The inventory that reports them has no new test here.
