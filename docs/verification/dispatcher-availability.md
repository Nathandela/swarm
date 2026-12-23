# Dispatcher availability

Issue swarm-gxih. Linux x86-64, 2026-12-23. The rules are in the [Discord specification](../specifications/rust-migration/discord.md), protocol 2.

## What went wrong

On 22 December a Claude dispatcher took a worker note from its queue and dropped it 2.8 s later. From then on its connector logged `Claude native input is retired`, and an owner message sent the next morning stayed `prepared` behind a process that was still alive.

1. The guard plugin asked the broker to check the prompt. The mail lock taken at handoff expires after 3 s, and the broker answered 409 once it had. The guard retires for good on any refusal.
2. The Rust connector replaces a dispatcher only when its process has exited, its provider is exhausted, or a person steered a Codex one. A retired dispatcher is none of these. The Go connector also replaced one on `custody_lost`.

What stalled the host for 2.8 s is not known. The retained evidence does not show it. The other accepted prompts in the retained logs took 0.02 s at the median and 0.094 s at most. At the time of the investigation the root disk was full, swap was nearly full, and 63 of 64 session slots were in use.

The same investigation found other ways to lose a message, all from code except the first:

- A full supervisor made the connector discard the conversation and wait five minutes. This happened on 22 December, for about 30 minutes.
- A mail lock that was briefly busy at claim, a handoff that expired before submission, or a supervisor check made during a late heartbeat left a plain message waiting behind a healthy dispatcher.

## Red

The tests ran against stubs that kept the old behavior.

| Run | Result |
|---|---|
| First design | 11 failed, 3 passed. The three describe behavior that must not change. |
| Attach while stopping | 1 failed: the attach went through |
| After the first independent review | 12 failed |
| After the second | 5 failed |
| After the third | 3 failed |
| After the fourth | 1 failed |
| Guard plugin | failed on the first busy reply, and later on a prompt canceled while it waited |

Two tests were corrected before they passed. `a_dm_the_live_dispatcher_never_received_is_sent_again` had expected a new nonce, but the nonce is derived from the message and its binding, so a new attempt has the same nonce and a new operation. Its later check on the growing wait measured from the wrong clock, and passed without the fix until it was corrected together with the implementation.

## Green

Format, clippy, build, the guard tests and the full workspace suite pass: 796 tests in the binary and 22 in the integration targets, with 0 failures and 39 ignored. The ignored tests need installed providers or an isolated host.

## Installed Claude

Claude Code 2.1.357 ran with the production plugins, a stand-in broker and a synthetic model, in a sandbox without a network and with one writable scratch directory. `Asks` counts `/manager-prompt` requests.

| Guard | Broker | Asks | Model requests with the prompt | Dispatcher |
|---|---|---|---|---|
| Old | one 409 or one 503 | 1 | 0 | retired for good |
| New | admits at once | 1 | 1 | alive |
| New | 12 busy replies, 3 s | 13 | 1 | alive |
| New | 20 busy replies, 5 s | 21 | 1 | alive |
| New | first reply takes 8 s | 1 | 1 | alive |
| New | first reply takes 5 s, then 8 busy | 9 | 1 | alive |
| New | always busy | 21 | 0 | retired, input reported `rejected` |
| New | one 409 | 1 | 0 | retired, input reported `rejected` |
| New | handoff already expired | 0 | 0 | alive, input reported `expired` |

The sandbox replaced the broker and the connector. No run joined all the real parts, and no live dispatcher was used.

## Independent review

Codex `gpt-6.3-astra` diagnosed the failure separately, then reviewed the design and each version of the change. It found no duplicate delivery and no lock cycle. Its confirmed findings were fixed, except those listed as known limits. The refusal kept when a first receipt cannot be saved has no test of its own.

## Known limits

- A Claude dispatcher that is lost before its connector has bound it is still held, not replaced.
- A dispatcher that exits after its connector has recorded a retirement, but before the supervisor has, needs a manual step.
- A person who steers a Claude dispatcher from its terminal still holds Discord input. The connector reconciles this by itself only for Codex.
- A lost dispatcher that keeps drawing without finishing its turn, or that is waiting on a question for a person, is not stopped.
