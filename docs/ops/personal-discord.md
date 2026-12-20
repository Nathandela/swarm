# Personal Discord controls

This guide covers Rust 1.1.0 and the [follow-up voice fixes](../verification/rust-discord-personal-calls.md#private-command-voice-retest). [Results and limitations](../verification/personal-discord-1.1.0.md) · [Enrollment and voice configuration](discord.md)

## In your DM

Send ordinary requests to the bot as usual. Use the Discord command picker in the private bot conversation for controls. Only the enrolled owner can use these controls. Each bot answers for its own machine. A command can reach the connector while the manager is busy. If the machine, network or connector itself stops, the local connector cannot answer. Check the machine's service and storage in that case.

| You want to | Use | What to expect |
| --- | --- | --- |
| Check a delay | `/swarm status` | Primary provider and phase, waiting count, unconfirmed inputs and posts, voice state, next step and recent launch or action receipts. Selected discussions appear here on failure. Stale observations are marked. |
| Inspect saved work | `/swarm queue` | A link to each original message, its age and its phase. A saved message may show a temporary cancellation code. |
| Withdraw one message | `/swarm cancel code:…` | Paste the current code from Queue. This cannot interrupt a running turn. An edited message needs a new code. |
| Understand a hold | `/swarm recover` | See the primary and selected discussions and safe next steps. This command cannot press Enter, dismiss a permission dialog or repeat an uncertain task. |
| See local agent sessions | `/swarm agents` | A short identifier, name, provider and last observed state, including exited and unconfirmed sessions. This requires the existing VM grant. |
| Open a separate agent | `/swarm spawn cli:codex prompt:Check the failing test name:Tests` | Starts one ordinary session in the enrolled project with the provider's normal permissions. Use the board to attach. The optional name is for display. |
| Find questions | `/swarm pending` | A link to the confirmed card, or to the original request if delivery is unconfirmed. Native permission prompts still need local review. |
| Change update frequency | `/swarm watch mode:hourly code:…` | Use the code on an existing worker summary. Modes are `changes`, `hourly`, `details` and `stop`. Stopping updates leaves workers running. |
| Talk to a provider | `/swarm voice agent:codex` or `/swarm voice agent:claude` | Opens that provider's retained private discussion and arms the configured room after it is ready. Requires separate setup. |
| Leave a call | `/swarm hangup` | Ends the current call or pending start. Accepted tasks continue and can return written results. |

Use the optional `page` argument on Agents, Queue and Pending. The CLI choices for Spawn are `codex`, `claude`, `agy`, `hermes` and `opencode`. Availability and authentication depend on the selected machine. Supply the task as natural language. Leading flags and slash commands are refused. No command accepts an arbitrary executable, working directory, permission override or existing terminal as a voice target.

### When a request seems stuck

Suppose you asked for a build and the bot has gone quiet.

1. Run `/swarm status`. If the manager is waiting for local input, use `/swarm queue` to tell which messages are still saved. If one of those is obsolete, use `/swarm cancel` with the displayed code.
2. To start an unrelated check, use `/swarm spawn cli:codex prompt:Explain the failing test without editing files name:Tests`. The manager can keep its original task. Swarm checks the current machine grant and starts a separate board session. The prompt is an instruction to that agent. Its existing permissions still apply.
3. Use `/swarm agents` to match the name and short identifier. A successful launch confirms a session exists. A missing result or an unconfirmed launch calls for checking the existing session first.
4. Use `/swarm pending` when the decision concerns the original build. A new DM still goes to the primary discussion. Use **Reply** on a labeled provider result to continue that discussion.

If a session seems to have finished in silence, try `/swarm recover`. For 30 minutes after the latest completed primary request, it can link to that request if the connector has no written reply on record. The link depends on a fresh snapshot and repaired history. After history repair, the link stays hidden if the source changed, a later worker answered or a watch covers that work. Check the session before retrying. Finishing without a written reply does not tell you whether the agent changed anything.

### What a quieter update looks like

Here is a synthetic example of one watch after three workers finish.

> Watching 3 agents · 0 running · 0 waiting · 3 finished<br>
> Checking staging · Build verified<br>
> Use /swarm watch with code `<current code>`.

**Details** opens the summary information. **Changes only**, **Hourly digest** and **Stop watching** change the frequency for just that watch. The worker needs to be linked to the original request. Starting an unrelated session does not automatically subscribe you to its output.

A decision stays separate. For example, a paid proposal that grows from two checks to six might read as follows.

> Paid work · 6 items · No verified spending cap. Estimated cost $60.00.<br>
> Staging tests<br>
> Manual review only. This message cannot grant permission.

The six-item card replaces the earlier estimate. Both require manual review. For an ordinary steering question, only the buttons on the current version accept an answer.

### What has actually happened

- While controls are active, a 📥 reaction can confirm an eligible new DM was saved. This cue is best effort. A missing reaction alone does not mean the message was lost.
- **Received** acknowledges the interaction. Check the follow-up or Status for actual acceptance or failure. **Saved** means it is queued. **Unconfirmed** means the connector cannot safely assert the outcome.
- If a launch reply is lost, check Status and Agents before doing anything else. The connector asks the supervisor about the same operation. Repeating the slash command manually creates a **new request**.
- A reply to a verified earlier message follows that discussion. If the reference cannot be verified, send a new message. New unthreaded DMs go to the primary discussion even during a call. The selected Codex and Claude discussions stay with their chosen provider, including when that provider reaches its usage limit. Do not paste a generic “yes” as a substitute for a scoped choice.
- Choose an option on the exact question. For an eligible steering question without functioning buttons, reply directly with `choice 1` through `choice 4` for an offered option. A recorded answer still needs a delivery receipt. A superseded question cannot approve a changed request. Payment, deletion and native tool permissions require separate review. The existing **Approve** mailbox workflow remains separate.
- Ask the manager to watch specific linked jobs. A routine text-only worker update can contribute to a single summary. Requested results, concrete risks, decisions, files, and uncertain deliveries remain distinct. The connector cannot turn arbitrary prose or terminal output into a verified worker update.

## What stays available when something stalls

A separate task on the same Gateway answers the read commands from the last verified local snapshot. When the manager waits for a tool, you can still see the age of a message, open it or withdraw it before handoff. The supervisor checks a new launch separately, so a busy manager can stay busy. During history repair you can read the partial counts. Cancellation, answers and new voice starts wait for their own checks. A failed callback never starts a job. Hangup still acts immediately on the active call.

You can reply directly to an earlier labeled Claude result to continue that conversation while Codex works. If the original message changed or its audience cannot be checked, Swarm keeps the reply out of the other conversations. A missing or changed command registration pauses the controls. The connector rechecks registration without rewriting it.

| What you see | What to do |
| --- | --- |
| **Clock uncertain** | Check the time on the Swarm host. Read commands and a matching Hangup can still work. Correct the clock before retrying a new action. |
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

The linked enrollment example uses `--project-access enrolled`. Direct launches, the agent roster and command voice require `--project-access vm` with current authorization on that machine’s workspace. Choose it only if you want the enrolled owner to have that broader access. Checking status or sending a DM never grants it.

### Enable command voice separately

**Experimental.** Version 1.1.0 rejects some regional Discord voice addresses. A follow-up Mac build established an encrypted connection in a private room. A separate hosted test rendered and transcribed a synthetic phrase. A complete spoken exchange on a phone and listener latency still need verification. Enable voice only for an agreed private test with a spending limit.

Configure the [private voice room and isolated speech project](discord.md#personal-voice-room) on a qualified installation. Confirm the private speech key and billing scope, room permissions, helper identity and native CLI login. Check the installed bundle with `swarm release-check-media`. In this candidate the Mac Node runtime declares macOS 13.5 even though the terminal executable declares 12.0. The Linux media helper needs glibc and the C++ runtime. End any call and stop the existing connector before changing modes.

```sh
swarm discord controls install --state-dir "$place" --voice-command --dry-run
swarm discord controls install --state-dir "$place" --voice-command
```

Restart the connector. This replaces automatic room entry with explicit command mode. Only one voice room can be active.

1. Start outside the room. In the bot DM, use `/swarm voice` and choose a provider.
2. Wait until the bot says the provider is ready. Open the linked room and select **Join Voice** if prompted. The link alone can open a preview. Enter **alone and unmuted within 30 seconds**. If you were already connected, leave and re-enter.
3. Wait for the ready tone. Speak one request and pause for a second. If the audio cuts out, wait for a quiet second and repeat the complete request. Check the DM for a receipt before repeating work.
4. Leave or use `/swarm hangup`. Muting or another participant joining also stops personal audio. The idle limit is 120 seconds and the absolute limit is 30 minutes.

Swarm uses Discord room audio. The configured OpenAI speech project processes finalized utterances and readouts and is billed for them, including when you choose Claude Code. Coding-agent usage follows the selected CLI’s account. Choosing a provider does not automatically set up a spending limit.

The selected Codex or Claude Code manager receives a final transcript through the same authenticated admission path as written work. The connector never types a provider’s `/voice` command or redirects the computer microphone. [Claude Code’s own dictation](https://code.claude.com/docs/en/voice-dictation) uses a local microphone and cannot run over SSH. Its hold and tap settings can stay as you configured them.

After confirming delivery of the final written reply, Swarm can speak its first line if it passes the readout checks. That line must be plain text, at most 240 characters, and end in sentence punctuation. Further lines stay in writing. The label under the message identifies the discussion. Use **Reply** on that message to continue it after the call.

`swarm discord stop-call --state-dir "$place"` suspends media through Gateway reconnects until an intentional connector restart. A text request remains available through the usual DM. For a team room, each participant must give separate fresh consent before the addressed join request. Personal controls cannot grant team consent.

## Disable or recover

```sh
swarm discord controls remove --state-dir "$place" --dry-run
swarm discord controls remove --state-dir "$place"
```

Removal revokes local command authority before remote deletion. Retry removal if the response was lost. If you selected command voice, removing controls leaves automatic voice joining off. The existing text service and accepted work remain subject to their enrolled authority.

If a hold persists, inspect the original session on the board and check `swarm discord doctor`. For a stalled Claude tool, wait for its authentic completion or inspect the local prompt. For an unverified Codex resume, preserve the original session. Swarm can automatically replace a failed resume only when it can prove the failure occurred before the replacement could act. Usage-limit handoffs follow a separate rule. Check free space before attempting storage recovery. Keep the ledger, attachments and command receipts intact.

### Upgrading an older installation

The first successful activation of personal history writes inbox version 4. This applies even if you never enable slash commands. Older 1.0.16 and 1.0.22 readers reject it. Preserve a consistent private backup before first use.

A managed installation may block rollback as soon as you enter the application. In the rehearsal, even `swarm discord controls --help` marked a possible write. If the new version might have written data, keep it available and repair forward. Never copy individual control files between machines or replay an earlier inbox over newer work.

Check current sessions, queued work, calls, pending decisions and available disk space first. Avoid running two connectors for one application. Keep the previous installation intact and keep unresolved work with its original owner.

- **1.0.19 or 1.0.22 managed installations** can stage a signed package. In the cold Mac rehearsal a writer lock deferred activation. Clean rollback worked before a possible write. Check the reported outcome before restarting services. Restaging an abandoned release can return a hold.
- **1.0.16 managed installations** refused direct staging. The in-place path through 1.0.19 left a legacy generation pin that blocked rollback. Never delete a pin to force a switch. Rehearse with a separate private installation directory and isolated state. Installing another copy does not transfer live sessions, bot grants or pending work.
- **Homebrew installations** use `brew upgrade --cask Nathandela/swarm/swarm-rust`. The same backup and inbox compatibility limits apply.

In the [parallel installation rehearsal](../verification/personal-discord-1.1.0.md#signed-upgrade-trials), the old supervisor stopped first. A separate 1.0.22 installation was upgraded to 1.1.0, then started against the same drained test state. The original stopped row remained visible, and new work succeeded across a subsequent restart. This used synthetic sessions. Test your service paths, owner permissions and recovery procedure separately before changing a production launcher. See [managed update and recovery](../operations/rust-preview-release.md#managed-rust-updates).
