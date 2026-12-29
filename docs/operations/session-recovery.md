# Recover a stopped conversation

These instructions describe the Rust recovery candidate. Released 1.1.0 and 1.1.1 lack the reboot inventory and the new conversation chooser. Check `swarm restore --help` on the installed build.

## Start on the board

Open a running row to reconnect. A terminal close or daemon restart normally leaves the original worker alive.

After a Linux reboot, press `R` to review interrupted sessions. Press `v`, read the number of verified sessions and press `y` to reopen those conversations. You can navigate while the workers start. Quitting twice leaves unstarted rows for later. Press `R` again to check what remains. `Enter` locates one row on the board. Use `r` on a stopped row for a deliberate reopen. Press `d` and then `y` in the recovery panel to dismiss a stopped row while retaining its files.

If the terminal switched conversations, review the checkout, file modification times in UTC and full native IDs. Select with the arrow keys, then press `y`. Escape cancels. A missing Claude settings receipt needs separate attention. Confirm only after reviewing the checkout and its current project settings.

**Recovery opens a conversation.** It sends no task, continuation message or approval. Check the last turn and any effects it may already have had before giving further instructions.

## Antigravity conversation names

Swarm keeps an explicit launch or board name across resume and CLI refresh. A verified agy title can fill a default name such as `agy` or `agy-<directory>`. A repeated status update or a recognized placeholder such as “Read Handoff Instructions” cannot displace a meaningful name. A later distinct native title updates the board. If the two names agreed before stopping, Swarm also accepts a meaningful native edit made while stopped.

On agy 1.6.4 and 1.6.5, an ordinary interactive session can apply a board name through agy's local `/rename` command. The terminal must be detached, idle and empty, with a fresh status-line report for the same conversation. Swarm checks that the command fits on one line and verifies its echo before pressing Enter. If that check fails, the command may remain unsubmitted. Swarm waits for a native title change before sending another rename. If agy never confirms the command, later board edits stay local until a native title change or a new session. Swarm never edits agy's private files.

Other versions, disabled status hooks, a draft, or an unfamiliar prompt can leave the two names different. Use `/rename` in agy to set the native title in those cases. If both sides already saved a placeholder, supply the intended name once. Swarm cannot reconstruct a lost name from the placeholder.

## Inspect from the command line

```sh
swarm restore --last-boot --dry-run
swarm restore --last-boot --json
swarm restore --session "$session_id" --json
swarm doctor --json
```

Use the full local Swarm ID from `sessions[].id`, including the endpoint and slash. The native UUID in `conversation` or `choice.threads` identifies a provider history. The preview reads saved evidence without starting a daemon or provider. It cannot prove that a future login or launch will work.

| Action | What to do |
|---|---|
| `resume` | Eligible for `swarm restore --last-boot --apply`. Inspect the returned rows for partial failures. Apply returns a nonzero exit code if the inventory is incomplete, a launch is pending or an attempted reopen failed. |
| `running` or `successor` | Attach to the existing row. The `successor` field names the newer attempt. |
| `pending` | Check `swarm spawn --status "$operation_id"`. After a reboot, apply can start the daemon to reconcile a pending launch. A timeout alone never authorizes another writer. |
| `review` | Read `reason` and `next`. Check the last turn, stop history and outstanding requests. Use the single-session command below if you want it back. |
| `choose` | Select an offered native UUID. Include `--confirm-settings` only when `choice.settings` is true and you trust the reviewed settings. |
| `repair` or `held` | Follow `next`. Preserve the original directory, native history and session receipts. Refresh the preview after a repair. |
| `managed` or `skipped` | Use the owning workflow or open a retained stopped row deliberately. Bulk recovery excludes these rows. |

Use only the applicable command below. Copy the revision from a fresh single-session preview. A change in the evidence can invalidate a choice.

```sh
swarm restore --session "$session_id" --apply --revision "$revision"
swarm restore --session "$session_id" --apply --revision "$revision" --thread "$native_uuid"
swarm restore --session "$session_id" --dismiss
```

In a local Pilot context use `swarm pilot --context "$context" recovery "$session_id"` to inspect a decision. For `review` and `choose`, the matching `resume` command requires the revision. Use the same thread and settings flags when requested. Obtain the owner's decision before selecting a history or accepting settings. Use `launch-status` with the operation ID to reconcile an interrupted response.

## Common repairs

* A recent Codex `/recap` or temporary side chat can leave an older viewer marked as changed. Choose the verified original if that is the history you intended. A real `/new`, `/fork` or `/resume` may leave more than one saved history. Swarm preserves the old marker.
* For a missing checkout, restore the original worktree or use the board's relocation flow when offered. For missing history, check the original native home, archive and backups. An unused viewer can have an ID before any history exists. Use `n` only if you want a separate new session.
* For a compressed Codex viewer history, preview `swarm reattach --cli codex --session "$native_uuid" --app-server --restore-zstd --dry-run`. Check the exact identity, checkout and writer before any explicit takeover. Unarchive an archived history in Codex first.
* If Claude reports project hooks or plugins, inspect the named file and its checkout. The file can be in an ancestor directory or managed settings. A settings confirmation cannot override active unsupported hooks, changed recorded authority, a missing transcript or a live writer.
* If another writer may be active, inspect the running terminal or standalone provider. Avoid taking over a history while it is open anywhere else. Swarm's file locks coordinate cooperating writers. A standalone client can ignore them.

## Upgrades and rollback

`swarm restore --dry-run` without a scope shows the last **upgrade carry** and its recording time. `swarm restore` finishes that carry. The reboot inventory is independent. Finish an outstanding upgrade or provider maintenance claim before applying reboot recovery.

The outgoing version controls `--carry`. In the 1.1.0 transition trial it opened a new conversation for an unused viewer. For the first fixed build, preserve native histories and retained rows, finish active work and use the signed [cold activation procedure](rust-preview-release.md) when no writers remain. Avoid `--carry` on that old release. Intentionally stopped rows remain available through `r` or `--session`. Review legacy records individually. Never remove evidence to force an automatic match.

A rollback also requires cold custody. Keep the state directory and provider homes intact. Older releases lack the recovery decisions and may still use their former carry fallback. [Implementation and limits](../specifications/rust-migration/session-continuity.md) · [Linux verification](../verification/rust-session-recovery.md)
