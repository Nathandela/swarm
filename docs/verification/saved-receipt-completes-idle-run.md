# A saved receipt completes an idle scheduled run

Decision: [ADR-041](../adr/ADR-041-saved-receipt-completes-idle-run.md). Linux x86-64, 2026-12-22. Claude Code 2.1.355, synthetic inference only, in the native provider sandbox.

```sh
sh scripts/verification/provider_native_linux.sh FIXTURE CLAUDE rust_claude_schedule.py
```

The unmatched variant is the same witness with one line changed: the model closes with "Everything is finished." instead of the receipt's summary.

## Red

| Check | Result |
|---|---|
| Native witness, unmatched variant, installed Swarm 1.1.0 | failed: the run never reached `ready` although the worker reported `running`, `idle`, `none` |
| `saved_receipt_releases_an_idle_worker_without_a_matching_closing_message` | failed: `needs-input` instead of `ready` |
| `a_later_claude_turn_proves_idle_without_replacing_the_opening_reply` | failed: `scheduled worker is not verifiably idle` |

## Green (candidate)

| Check | Result |
|---|---|
| Native witness, unmatched variant | passed |
| Native witness, unchanged | passed; the receipt alone still leaves the run `working` while the worker is busy |
| Both tests above | passed |

The engine test covers a working run and runs already in `needs-input` and `attention`. It also checks that an idle worker without a receipt, and idle proof for another attempt, complete nothing.

The shim test replays the hook order of the blocked nightly run: the opening prompt stops with a progress message and a background notification starts a second turn that carries the closing message. It checks that the probe is refused for an active turn, a pending permission, typed terminal input, an attached controller, another attempt and a changed conversation, and that it never claims a stop.

## Review follow-up

An independent review of the first version found that the probe ignored a worker that was exiting, and that a Codex worker reaching its usage limit after saving its receipt was never stopped. Both tests below failed first.

| Check | Red | Green |
|---|---|---|
| `an_exiting_worker_is_not_idle_even_with_an_idle_observation` | the probe accepted a worker being stopped | passed for stopping, exited and reaped workers |
| `an_unmatched_receipt_lets_the_next_occurrence_start_after_the_worker_exits` | a worker at its usage limit was never stopped | passed for running and usage-limit workers |

The second test uses a recurring job without overlap. It also starts a new turn between the idle proof and the saved completion: the run keeps its slot and no other run starts until the worker exits. Then the next occurrence starts.

Both native witness variants were repeated on the corrected build with Claude Code 2.1.355 and passed.

A second review suspected that a late reply about the Codex opening turn could hide a newer one. `late_opening_history_never_hides_a_newer_turn` reproduced it through the real send path: after a follow-up was accepted, the reply cleared it and the thread read as idle, so completion and the automatic stop could end active work. The reply now settles only the opening turn. The test covers a follow-up sent through Swarm, one started in the terminal, one seen only as a status change, and an opening turn whose completion event was missed.

Not covered natively: a real background notification turn, and Codex or agy workers.
