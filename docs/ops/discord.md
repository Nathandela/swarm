# Connect a local Swarm to Discord

See [personal Discord controls](personal-discord.md) for the 1.1.0 owner commands, structured choices, worker summaries, private voice discussions and upgrade boundary.

## Enroll a personal dispatcher

Select a private place directory, a workspace, the owner's Discord user ID and an owner-readable bot token file. The account running the connector must own the file. Run these commands with the same per-user supervisor and state directory.

```sh
swarm discord connect --mode personal --manager codex --project-access enrolled \
    --owner-id "$owner" --token-file "$token_file" --workdir "$workspace" --state-dir "$place"
swarm discord doctor --state-dir "$place"
swarm discord run --state-dir "$place"
```

The example enrolls a personal Codex dispatcher with access to its registered workspaces. Select `--manager claude` for a qualified installed Claude Code. On a new placement, the historical default is `--project-access vm`; choosing `enrolled` restricts project operations to enrolled tools. The connect response reports the effective selection and the verified DM channel. Text the bot in that DM to start a discussion. Changing `--manager` later does not restart a running dispatcher: it keeps its provider, and the next replacement dispatcher (after an idle park, exit, direct terminal input or quota) starts under the new one as a fresh conversation. That switch needs `--project-access vm`, no calls, and a provider that `swarm discord doctor` would report as installed and logged in. Add `--manager-fallback claude` (or `codex`; `none` clears it) to fail over when the active provider reports its usage limit: the replacement runs under the other provider with the same requirements, and the message the exhausted dispatcher had accepted is sent to it once.

### Run a Claude dispatcher through a gateway

By default a Claude dispatcher requires the native Claude login. To use a subscription gateway instead:

1. Let the running dispatcher park, or stop it with `swarm kill`. An existing private voice discussion cannot move to another account and stays refused after the switch.
2. Put `ANTHROPIC_BASE_URL` and `ANTHROPIC_AUTH_TOKEN` under `env` in `~/.claude/settings.json`, and run `chmod 600` on it. Keep other `ANTHROPIC_*`, cloud provider, proxy and trust-store variables out of the file and out of the service environment.
3. Disconnect the connector. `connect` refuses to change a place while its `bridge.sock` exists, and stopping the service alone leaves that file behind. `disconnect` stops the connector, removes the socket and any installed service, and keeps the configuration and conversations.
4. Enroll the same URL, exactly as written in the settings file. Use `--install` if the connector ran as a service; otherwise leave it out and start `swarm discord run` again.
5. Check the reported manager, supervisor and project access, then run doctor and send a test message. Doctor cannot prove that the gateway accepts the token.

```sh
swarm discord disconnect --state-dir "$place"
swarm discord connect --manager-gateway "$gateway_url" --install --state-dir "$place"
swarm discord doctor --state-dir "$place"
```

While a gateway is enrolled, the native login is refused. Conversations parked under the previous login start fresh on their next message. The same happens after a token rotation. To return to the native login, remove both variables from the settings file and repeat steps 3 to 5 with `--manager-gateway none`.

Versions without this option refuse a configuration that contains it, so `--manager-gateway none` is needed before a rollback. It is not sufficient: activation still refuses to go back once the newer version has written state, unless the older version is a qualified rollback source.

If the provider refuses the login or token, the requester gets one notice in the thread, and `status` and `doctor` report `authentication_failed` for that discussion until Claude answers a later message. This applies to the native login too. The notice asks people to check the status before resending, because a worker may already have started. Claude Code retries a 401 before giving up, so the notice can take about three minutes.

To recover:

1. Renew the credential. For the native login, sign in again with the same account. For a gateway, replace `ANTHROPIC_AUTH_TOKEN` in the settings file.
2. If the settings file or the account changed, stop every dispatcher that is still running with `swarm kill SESSION`. A running dispatcher keeps its old identity: it is held, takes no Discord input and cannot park. Dispatchers that are already parked need nothing. The gateway URL is unchanged, so do not enroll it again.
3. Send a new message. The conversation continues after a renewed native login and starts fresh after a changed token. The warning clears once Claude answers.

[ADR-042](../adr/ADR-042-manager-gateway-credentials.md)

Use `--install` on `connect` to register the per-user service and `swarm discord status --state-dir "$place"` to inspect it. A failure during service activation can leave the place configured. Doctor checks the bot, selected discussion, supervisor and native provider. For a teammate in a guild, use `--mode teammate --guild "$guild"` and run the channel-specific check with `swarm discord doctor --state-dir "$place" --channel "$channel"`. [Service behavior](../verification/rust-discord-service.md) · [Retained Go state](../verification/rust-discord-retained-state.md)

When a DM is delayed, inspect the connector status. Use `prepared_admissions` to count queued messages and `sending_admissions` to count admissions awaiting confirmation. `manager_input` distinguishes waiting for native admission from waiting for the current turn and its publications to settle. A progress reply can reach Discord while the manager is still working. When a newer DM is queued, the next authenticated Discord tool result can ask the manager to finish at a safe point. For linked workers, return after delegating and let their mailbox notes wake the manager. If the bound manager exits, `manager_exit_held` reports that the connector is preserving the current admission and queued messages for reconciliation. `manager_startup_exit_held` identifies a confirmed exit before Swarm bound the manager.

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
