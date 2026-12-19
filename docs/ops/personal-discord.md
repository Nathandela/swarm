# Personal Discord controls

This guide covers the Rust 1.1.0 candidate. [Verification and open release checks](../verification/personal-discord-1.1.0.md) · [Enrollment and voice configuration](discord.md)

## In your DM

Send ordinary requests to the bot as usual. Use the Discord command picker in the private bot conversation for controls. Each bot answers for its own machine. A command can reach the connector while the manager is busy. If the machine, network or connector itself stops, the local connector cannot answer. Check the machine's service and storage in that case.

| You want to | Use | What to expect |
| --- | --- | --- |
| Check a delay | `/swarm status` | The connection, manager phase, queue counts, voice state and latest action. Stale observations are marked. |
| Inspect saved work | `/swarm queue` | A link to each original message, its age and its phase. A saved message may show a temporary cancellation code. |
| Withdraw one message | `/swarm cancel code:…` | Paste the current code from Queue. This cannot interrupt a running turn. An edited message needs a new code. |
| Understand a hold | `/swarm recover` | Safe next steps for the observed condition. This command cannot press Enter, dismiss a permission dialog or repeat an uncertain task. |
| See running agents | `/swarm agents` | A short identifier, name, provider and state from the local board. This requires the existing VM grant. |
| Open a separate agent | `/swarm spawn cli:codex prompt:Check the failing test name:Tests` | Starts one ordinary session in the enrolled project with the provider's normal permissions. Use the board to attach. The optional name is for display. |
| Find questions | `/swarm pending` | Links to the original decisions and their current delivery state. Native permission prompts still need local review. |
| Change update frequency | `/swarm watch mode:hourly code:…` | Use the code on an existing worker summary. Modes are `changes`, `hourly`, `details` and `stop`. Stopping updates leaves workers running. |
| Talk to a provider | `/swarm voice agent:codex` or `/swarm voice agent:claude` | Opens that provider's retained private discussion and arms the configured room after it is ready. Requires separate setup. |
| Leave a call | `/swarm hangup` | Ends the current call or pending start. Accepted tasks continue and can return written results. |

Use the optional `page` argument on Agents, Queue and Pending. The CLI choices for Spawn are `codex`, `claude`, `agy`, `hermes` and `opencode`. Availability and authentication depend on the selected machine. Supply the task as natural language. Leading flags and slash commands are refused. No command accepts an arbitrary executable, working directory, permission override or existing terminal as a voice target.

### What has actually happened

- A 📥 reaction is a best-effort indication that the connector saved a message. No reaction is required for delivery.
- **Received** acknowledges the interaction. Check the follow-up or Status for actual acceptance or failure. **Saved** means it is queued. **Unconfirmed** means the connector cannot safely assert the outcome.
- If a launch reply is lost, check Status and Agents before doing anything else. The connector asks the supervisor about the same operation. Repeating the slash command manually creates a **new request**.
- A reply to a verified earlier message follows that discussion. If the reference cannot be verified, send a new message. New unthreaded DMs go to the primary discussion even during a call. Do not paste a generic “yes” as a substitute for a scoped choice.
- Choose an option on the exact question. For an eligible steering question without functioning buttons, reply directly with `choice 1` through `choice 4` for an offered option. A recorded answer still needs a delivery receipt. A superseded question cannot approve a changed request. Payment, deletion and native tool permissions require separate review. The existing **Approve** mailbox workflow remains separate.
- Ask the manager to watch specific linked jobs. A routine text-only worker update can contribute to a single summary. Requested results, concrete risks, decisions, files, and uncertain deliveries remain distinct. The connector cannot turn arbitrary prose or terminal output into a verified worker update.

## What stays available when something stalls

A separate task on the same Gateway answers the read commands from the last verified local snapshot. When the manager waits for a tool, you can still see the age of a message, open it or withdraw it before handoff. The supervisor checks a new launch separately, so a busy manager can stay busy. During history repair you can read the partial counts. Cancellation, answers and new voice starts wait for their own checks. A failed callback never starts a job. Hangup still acts immediately on the active call.

A backlog in one selected discussion does not own the primary inbox. For example, reply directly to the earlier Claude result to continue that conversation while Codex works. If the original message changed or its audience cannot be checked, Swarm keeps the reply out of the other conversations. A missing or changed command registration pauses the controls. The connector rechecks registration without rewriting it.

| What you see | What to do |
| --- | --- |
| A stale count or incomplete history | Check the time of the last observation. Let the connector repair the gap before using a cancellation code. |
| A supervisor update request | Update and restart the supervisor on the owning machine. Keep the queued messages. |
| A session refresh request | Inspect the bound session on the board. Refresh that session locally when the current turn is safe to interrupt. |
| An unconfirmed decision | Open the linked request. An answer may already be saved. Verify the result before sending a new one. |
| The bot does not answer any command | Check the machine's free space, network and connector service. A suspended machine cannot receive a Discord interaction. |

## Enable controls on one machine

Use the same account, supervisor and private state directory used for [personal enrollment](discord.md#enroll-a-personal-dispatcher). Set `place` to that directory. The bot must be guild-installed, authorized for application commands, and receiving interactions over the Gateway. Use a separate application for each machine. Swarm checks the registered bot, owner DM, command identity and permissions. It refuses a conflicting command name or an existing interactions webhook.

```sh
swarm discord controls show --state-dir "$place"
swarm discord controls install --state-dir "$place" --dry-run
swarm discord controls install --state-dir "$place"
swarm discord status --state-dir "$place"
swarm discord doctor --state-dir "$place"
```

Installation publishes a global command restricted to the bot DM context. The connector also checks the enrolled owner. Swarm uses an individual command ID and verifies the registration by reading it back. Repeat the same install command to finish an interrupted registration. If the local status reports a required restart, restart the existing connector once. For a stopped foreground installation, start it with `swarm discord run --state-dir "$place"`. Never start a second connector for the same bot.

Status and ordinary DM work do not grant VM access. Direct launches, full roster access and command voice require explicit, current VM authorization on the enrolled physical workspace. Choose that access only if you intend the owner to have the corresponding machine authority.

### Enable command voice separately

Configure the [private voice room and isolated speech project](discord.md#personal-voice-room) on a qualified installation. Confirm the private speech key and billing scope, room permissions, helper identity and native CLI login. Stop the connector and let the current call end before changing modes.

```sh
swarm discord controls install --state-dir "$place" --voice-command --dry-run
swarm discord controls install --state-dir "$place" --voice-command
```

Restart the connector. This replaces automatic personal room entry with explicit command mode. Only one room target can be active. After choosing the provider, enter the configured room **alone and unmuted within 30 seconds of arming**. If you were already there, leave and re-enter. Wait for encrypted media readiness. Leaving, muting or another participant joining stops personal audio. Idle and hard limits are 120 seconds and 30 minutes.

Swarm uses Discord room audio, isolated speech transcription and verified readout. The selected Codex or Claude Code manager receives a final transcript through the same authenticated admission path as written work. The connector never types a provider's `/voice` command or redirects the computer microphone. It can speak a short, independently verified first line of a confirmed written result. Long or unsafe responses stay in writing. The label under the message identifies the discussion. Use Reply on that message to continue it after the call.

`swarm discord stop-call --state-dir "$place"` suspends media through Gateway reconnects until an intentional connector restart. A text request remains available through the usual DM. For a team room, each participant must give separate fresh consent before the addressed join request. Personal controls cannot grant team consent.

## Disable or recover

```sh
swarm discord controls remove --state-dir "$place" --dry-run
swarm discord controls remove --state-dir "$place"
```

Removal revokes local command authority before remote deletion. Retry removal if the response was lost. If you selected command voice, removing controls leaves automatic voice joining off. The existing text service and accepted work remain subject to their enrolled authority.

If a hold persists, inspect the original session on the board and check `swarm discord doctor`. For a stalled Claude tool, wait for its authentic completion or inspect the local prompt. For an unverified Codex resume, preserve the original session. Only a definitive, contained pre-terminal refusal can enable automatic recovery. Check free space before attempting storage recovery. Keep the ledger, attachments and command receipts intact.

**Upgrade boundary.** The first successful personal history activation writes inbox version 4, including on an existing installation without slash commands. Older 1.0.16 and 1.0.22 readers reject it. Keep a consistent private backup before first use and use a compatible forward repair if rollback has not been qualified. Never copy individual control files between machines or replay an earlier inbox over newer work.
