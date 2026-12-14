# Connect a local Swarm to Discord

## Enroll a personal dispatcher

Select a private place directory, a workspace, the owner's Discord user ID and an owner-readable bot token file. The account running the connector must own the file. Run these commands with the same per-user supervisor and state directory.

```sh
swarm discord connect --mode personal --manager codex --project-access enrolled \
    --owner-id "$owner" --token-file "$token_file" --workdir "$workspace" --state-dir "$place"
swarm discord doctor --state-dir "$place"
swarm discord run --state-dir "$place"
```

The example enrolls a personal Codex dispatcher with access to its registered workspaces. Select `--manager claude` for a qualified installed Claude Code. On a new placement, the historical default is `--project-access vm`; choosing `enrolled` restricts project operations to enrolled tools. The connect response reports the effective selection and the verified DM channel. Text the bot in that DM to start a discussion. Changing `--manager` later does not restart a running dispatcher: it keeps its provider, and the next replacement dispatcher (after an idle park, exit, direct terminal input or quota) starts under the new one as a fresh conversation. That switch needs `--project-access vm`, no calls, and a provider that `swarm discord doctor` would report as installed and logged in. Add `--manager-fallback claude` (or `codex`; `none` clears it) to fail over when the active provider reports its usage limit: the replacement runs under the other provider with the same requirements, and the message the exhausted dispatcher had accepted is sent to it once.

Use `--install` on `connect` to register the per-user service and `swarm discord status --state-dir "$place"` to inspect it. A failure during service activation can leave the place configured. Doctor checks the bot, selected discussion, supervisor and native provider. For a teammate in a guild, use `--mode teammate --guild "$guild"` and run the channel-specific check with `swarm discord doctor --state-dir "$place" --channel "$channel"`. [Service behavior](../verification/rust-discord-service.md) · [Retained Go state](../verification/rust-discord-retained-state.md)

When a DM is delayed, inspect the connector status. Use `prepared_admissions` to count queued messages and `sending_admissions` to count admissions awaiting confirmation. `manager_input` distinguishes waiting for native admission from waiting for the current turn and its publications to settle. A progress reply can reach Discord while the manager is still working. When a newer DM is queued, the next authenticated Discord tool result can ask the manager to finish at a safe point. For linked workers, return after delegating and let their mailbox notes wake the manager. If the bound manager exits, `manager_exit_held` reports that the connector is preserving the current admission and queued messages for reconciliation. `manager_startup_exit_held` identifies a confirmed exit before Swarm bound the manager.

## Diagnose a delayed discussion

Run `swarm discord status --state-dir "$place"`. The private `connector.routes` list shows the owner DM or primary thread first, then up to 16 linked threads. Match `channel_id` to the affected discussion. The original top-level counters still describe only the primary inbox. A missing count means the connector cannot inspect that inbox. An older connector may omit the route list entirely.

A thread waiting for confirmation might show this entry, with example IDs.

```json
{
  "channel_id": "22", "guild_id": "11", "provider": "claude",
  "state": "publication_unconfirmed", "last_failure": "send_unconfirmed", "history_ready": true,
  "prepared_admissions": 1, "sending_admissions": 0, "held_publications": 1,
  "next_action": "Check this discussion for the original post before replacing it."
}
```

The provider follows the selected dispatcher or the last recorded launch when unavailable. `held_publications` counts sends still awaiting proof. A positive count warrants checking the original thread even while a higher priority problem is displayed. Avoid sending a second copy while the first is uncertain.

| State | What to do |
| --- | --- |
| `unavailable` | Check the supervisor and provider with `swarm discord doctor --state-dir "$place"`, then wait for the connector to recheck. |
| `history_incomplete` | Verify bot access and history permissions with `--channel "$thread"` on the doctor command. |
| `reconciling` | Keep the existing session and inspect its terminal. Wait for evidence of the manager's state before replacing it. |
| `intervention` | Finish or clear the local draft. |
| `starting`, `waiting_for_turn`, `parked`, `ready` | These are normal phases. A parked manager waits for new work. |

## Avoid a blocked dispatcher at startup

On the machine that owns the dispatcher, use the exact working directory shown by `swarm ls --json`. This applies to new launches with the startup-trust patch. Older binaries through 1.0.16 can save the marker but do not apply it on launch.

```sh
swarm setup-trust status /absolute/workspace
swarm setup-trust on /absolute/workspace
swarm setup-trust on /absolute/workspace --profile-hooks
swarm setup-trust off /absolute/workspace
```

Choose one of the two `on` commands. The first authorizes the physical workspace and its project hooks. **The second also authorizes new or modified Codex user and plugin hooks.** Their approvals persist wherever that Codex profile loads them. Review that scope before opting in. Running `off` removes Swarm's consent for future launches. Native approvals already saved by the provider remain. A replacement directory or separate worktree needs its own enrollment.

Managed Codex uses the local app-server to save workspace trust and approve individual hook hashes. Claude Code can select and confirm the exact folder prompt before anyone attaches. Interactive agy receives session-only `trustedWorkspaces` alongside its existing settings. The scheduled agy ACP process has no such flag. Each provider retains its own authentication, tool permissions and other prompts.

If a running dispatcher remains blocked after you handled setup manually, inspect `swarm discord status` and `swarm peek SESSION --lines 12`. A terminal keystroke can leave a draft hold. Only when the connector reports this hold and the idle composer is visibly empty, use `swarm send SESSION --key enter` once. Allow at least ten seconds for the hold to clear. Enter on a menu or draft can approve an action or submit text.

## Link a running Antigravity worker

A personal Codex dispatcher enrolled with `--project-access vm` can link a standalone Antigravity PTY worker on the same supervisor. Start the worker on the same link-capable installed generation before making the offer. A managed 1.0.7 shim must stop before activation of the next generation and cannot gain this capability in place.

1. Ask the dispatcher to run `swarm mailbox request --session FULL_SESSION` in its own VM shell. It prints an operation ID before contacting the connector. Check the confirmation in your verified owner DM, use Discord **Reply** on that exact message, and type **Approve** within five minutes. The connector must verify the approval before that deadline. For an exact request retry, reuse the printed ID with `--operation-id`. The dispatcher can check `swarm mailbox status --operation-id ID` in an ordinary owner turn for the original issuance receipt and current attempt. A missing publication acknowledgement stays pending until the connector observes the exact card or the request expires. For the original exact-command workflow, inspect the worker with `swarm_mailbox`. Check the full session ID, incarnation and eligibility. Send `mailbox offer SESSION INCARNATION` as the entire owner DM. The dispatcher can check the returned operation receipt while the connector verifies the source.
2. At a normal prompt in the worker, ask it to run `swarm teammate pending` in its own tool shell. The worker can accept with `swarm teammate accept --attempt ATTEMPT --discussion DISCUSSION`. The offer expires after ten minutes. Acceptance waits up to 15 seconds by default. If it reports pending confirmation, repeat that exact command to check the receipt before sending a note.
3. Send a question with `swarm teammate message --attempt ATTEMPT --kind needs-input --text "Which path?"` or a completion with `--kind complete`. Keep the returned note ID. Use `swarm teammate receipt --attempt ATTEMPT --id NOTE` to check it and `swarm teammate reply --attempt ATTEMPT --id NOTE --wait 90s` to wait for the answer.
4. Revoke with the entire owner DM `mailbox revoke SESSION ATTEMPT`. Like other owner DMs, it can queue behind an active or uncertain turn. An admitted note keeps its native receipt. A later link requires a new offer and acceptance.

The link grants text notes and answers. It gives the dispatcher no access to the worker's conversation history or files. The worker's native session and work continue through the offer and revocation. The verified DM grants permission, and acceptance proves participation by the existing worker. If the worker cannot reach a normal prompt, the offer can expire without interrupting its turn. [Approved mailbox specification](../specifications/late-worker-mailbox.md)

## Personal voice room

A signed preview archive includes the pinned Node runtime and Discord media dependencies. Run `swarm release-check-media` from the installed generation before enabling voice. When running from source, install the pinned dependencies under `services/discord-voice` using `umask 077` and `npm ci --omit=dev`, run `./swarm-discord-voice --check`, and set `calls.helper_path` to that executable. The source override uses an installed Node 24.17 or later in the Node 24 series. [Packaged media and installation checks](../verification/rust-installed-pty.md)

Add a `calls` object to the private connector `config.json`, then restart the isolated foreground connector.

```json
{
  "mode": "personal",
  "guild_id": "GUILD_SNOWFLAKE",
  "room_id": "VOICE_ROOM_SNOWFLAKE",
  "discussion_id": "OWNER_DM_SNOWFLAKE",
  "speech_state_dir": "/absolute/path/to/private-speech-state"
}
```

Use the connector's exact `dm_channel_id` as `discussion_id`. The private speech directory holds the owner-only `openai.key` file. Give the bot access to view, connect to and speak in the room. Enter alone to consent to speech processing. The ready tone follows DAVE readiness. OpenAI processes finalized speech and exact readouts using the configured speech project. The verified publication remains in the owner DM.

Use `swarm discord stop-call` with the same state-dir selection as the connector to close media and suspend calls until restart. Hangup leaves accepted native work in the existing discussion. Remove the `calls` object before restarting to disable calls. Release status and remaining trial gates are recorded separately. [Personal call verification](../verification/rust-discord-personal-calls.md)


### Reconnects, team calls and readouts

A Gateway reconnect cannot undo `stop-call`. Restart the connector deliberately to enable calls again. For a personal call, leave the room and re-enter if Swarm has lost evidence of your entry. Calls end after 120 seconds idle or 30 minutes total. Accepted work can continue in the written discussion after hangup.

For a [linked team discussion](../verification/rust-discord-team-calls.md), use `mode` set to `team`, the exact linked thread ID as `discussion_id`, and an explicit `user_ids` allowlist in the call configuration. Each participant in the voice room must send `@Bot voice consent` in the linked thread using a real bot mention. One must also send `@Bot voice join`. Any participant can send `@Bot voice leave`. After a membership change, check permissions and renew consent. Everyone who consents should expect isolated transcription for address detection. Address work to “Dispatcher” or “Hey Dispatcher”.

“Request accepted.” confirms admission only. For a spoken result, lead the verified final reply with one self-contained sentence on its own line, up to 240 characters. Put essential qualifications in that sentence and keep code, identifiers, attachments and technical detail in writing. The connector can withhold speech for unsuitable content or an expired room. Its wording filters cannot recognize every private value. Never include secrets in voice work. Check the original discussion before repeating a request after an interruption.

The [voice acceptance matrix](../specifications/production/voice.md) separates offline qualification from the hosted personal and team trials.

## Other connector modes

Each connection belongs to one local Swarm place and uses its own Discord app identity. Choose personal mode for an owner-only direct message or teammate mode for a bot that joins server discussions on demand. Existing configurations can still use legacy directory mode.

In teammate mode, `trusted_webhook_ids` lists incoming Discord webhooks that may address the teammate. The list defaults to empty. An ordinary mention from a listed webhook can start a discussion, and its later posts in that discussion can continue it. Everyone with the webhook URL can speak for that integration. Discord interaction follow-ups and messages followed in from another channel are excluded. Keep reply-mirroring integrations off that list to avoid a loop.

In a linked guild text discussion, pass `recipient_id` to `publish` to address a verified participant. Include their `recipient_message_id` if they did not start the active turn. Swarm checks the original message and the recipient's message before sending, and allows only the selected user mention. The 1,900 UTF-16 unit post limit includes the mention. Repeat the original arguments for an exact retry. If Discord has not confirmed a submitted reply, check the discussion before sending a replacement.

The native manager requires known participant IDs. General discussion history lookup, `ask`, and automatic multi-post splitting remain migration gaps.

The main board groups managers under **DISPATCHER**. Dispatched workers get the **DSP** tag by default. Select a dispatcher and press **Ctrl+X**, then **Y**, to stop a running session or delete an ended one. The connector remains available for future messages.

## Scheduled run notices

Set `discord_installation` to the teammate installation ID shown by `swarm discord status` and `discord_channel` to a text or announcement channel in one of its configured guilds. Add both fields to the job's JSON specification and save it with `swarm schedule edit JOB --spec-file FILE`. Remove both fields to stop notices for future runs. Each run uses the destination saved when it was claimed.

The connector sends fixed text for incomplete, exhausted, blocked or missed runs. A ready run can include its completion summary and up to five web links. A run waiting for workspace access or further attention can still recover and does not produce an outcome notice. Mentions stay disabled. The destination does not gain permission to address the teammate.

`swarm discord status` reports `held`, `failed` and `expired` notices under `schedule_notices`. Check the destination before manually replacing a held notice, since Discord may already have received it. The connector reuses the same nonce only within the original retry window.

## Native Rust connector

Use the [Discord migration contract](../specifications/rust-migration/discord.md) for the retained personal, guild and voice surfaces. The [qualification ledger](../verification/rust-migration.md) records which operations have been observed through a live account, installed provider, or private fixture. File pinning, manager delivery and live media have separate evidence.

The Go setup, commands and recovery procedures are in the [v0.29.31 operator guide](https://github.com/Nathandela/swarm/blob/f6b0dfd514b4bf7dd08bef7202530981d984d253/docs/ops/discord.md).
