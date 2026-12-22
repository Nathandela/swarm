# ADR-043: Finished scheduled worktrees can be removed automatically

- Status: Proposed
- Date: 2026-12-22
- Decider: owner

## Context

Each isolated scheduled run gets its own Git worktree, and nothing removes it. On one automation host they filled the root disk: about 2 GB per run, mostly `node_modules`. The nightly job then stopped running.

The [storage cleanup contract](../verification/rust-storage-cleanup.md) covers only the diagnostic log and hook spools, and never touches a checkout.

## Decision

`swarm clean --auto on` lets the existing schedule tick remove finished scheduled worktrees. It is off by default, and `--auto off` turns it off. `swarm clean` previews every scheduled worktree with a reason, a run ID and its allocated size, without a path or file name. `swarm clean --apply` does not remove worktrees.

A worktree is removed only if all of this holds. Any doubt or failed check keeps it.

- **Record.** The schedule catalog says the scheduler created it as an isolated worktree, and it sits at the exact path assigned to that run, in the scheduler's private directory. A source checkout is never a candidate. A run in a subdirectory is judged by its whole worktree.
- **Identity.** It is a real directory of this user, not a symlink, and a linked worktree of the recorded source repository.
- **Finished.** The run is `ready` with a recorded release, or `incomplete` or `exhausted`, which follow only a verified stop or a refused launch. No attempt has an unknown outcome.
- **Age.** It is not among the newest two of its job that still exist, and the run ended at least 48 hours ago.
- **Unused.** No job or active run points into it. The read-only inventory behind `swarm checkout inventory` links it to no discussion and only to sessions with a verified exit. No visible process works in it, runs from it or holds one of its files open.
- **Clean.** It has no staged, unstaged or untracked change, no submodule and no index entry hidden from `git status`.
- **Idle in Git.** It has no lock, unfinished operation, private ref or worktree-specific setting, and no stash was made from its branch or from a detached HEAD.
- **Pushed.** Its HEAD, and every commit in its own reflog, is reachable from a remote-tracking branch or from the branch checked out in the source repository.
- **Ignored files.** Every ignored file is rebuildable, as defined below.

Removal is `git worktree remove`, never with `--force`, so Git repeats its own checks. The branch, run history and session history stay.

### Ignored files

`git worktree remove` deletes ignored files without a word, and they can be the only copy of a `.env` file or a database. Only paths inside `node_modules`, `__pycache__`, `.pytest_cache`, `.mypy_cache`, `.ruff_cache` and `.turbo` are treated as rebuildable. Common names such as `build`, `dist` and `target` are left out because people also keep results there.

Repositories that generate other ignored files can name them in the source checkout:

```sh
git config --local --add swarm.rebuildable apps/server/bin
```

Each value is an exact path from the repository root, and covers everything below it.

### Never delaying a run

The tick finishes its scheduling first, then starts one background pass, which removes at most one worktree. A pass that removes nothing rests for an hour. While a pass checks or removes a worktree, no session can start in it. A failure is logged and never fails the tick.

### Interruption

The run records `workspace_removal_started_at` before removal and `workspace_reclaimed_at` after it. If Swarm stops in between, a later pass finds the worktree gone and completes the record. If only part of it was deleted, it is kept and reported as interrupted, because Git now sees missing files. The owner then decides whether to remove it with `--force`.

## Consequences

- A finished run can no longer be resumed in place once its worktree is removed. The session says so, and the branch can be checked out again.
- Commits that were amended or rebased before pushing stay in the worktree's reflog, so they keep it. So does a branch that was squash-merged and whose remote-tracking branch was pruned. Both can be relaxed later if the preview shows they matter.
- "Pushed" relies on local remote-tracking branches. Swarm does not contact the remote.
- One unreadable session record or connector state keeps every worktree, since ownership is then unknown.
- Processes of other accounts, and protected processes, cannot be inspected.
- Worktrees that something else already removed are neither listed nor marked.
- An older Swarm keeps the new record fields but does not act on them.
- Sessions, Discord links, a free-disk minimum and login warnings are separate decisions.
- Evidence: [scheduled worktree cleanup](../verification/scheduled-worktree-cleanup.md).
