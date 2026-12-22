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

Not covered natively: a real background notification turn, and Codex or agy workers.
