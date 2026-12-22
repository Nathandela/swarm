# Rust scheduled Claude Code witness

The Go v0.29.22 schedule route starts Claude with a reserved native session UUID and submits the opening prompt through its private composer. Claude reports through `swarm schedule complete` using the existing attempt-scoped Unix receipt endpoint. The scheduled route uses the configured Claude permission mode. The matching closing assistant response, or proof that the worker is idle, is a separate completion condition.

The Rust shim qualifies the idle composer and native hook payload for Claude Code 2.1.329 and for 2.1.332 on Linux x86_64. It checks the exact reserved attempt, operation, session UUID and opening content hash before submitting the prompt. The scheduler writes its durable Begin first. The shim sends one bracketed paste while the owner input lease is free. It checks the exact durable attempt again and waits for Claude’s matching native draft indicator before issuing Enter. A changed screen or missing draft leaves the attempt in Attention with no replay. Tabs, carriage returns and other terminal controls produce a permanent Claude route refusal before a worker is reserved, so the scheduler can try the next configured agent. A native UserPromptSubmit hook joins the exact paste hash to the native prompt UUID. The closing Stop event must belong to the same main-loop native conversation and prompt UUID. The scheduler requires the scoped receipt and either the closing message containing its summary or a worker that is verifiably idle ([ADR-041](../adr/ADR-041-saved-receipt-completes-idle-run.md)).

Run the local witness with absolute paths to a built candidate and an installed Claude executable.

```bash
python3 scripts/verification/rust_claude_schedule.py /path/to/swarm /path/to/claude
```

On macOS arm64 with installed Claude Code 2.1.329, the witness copied the executable into an isolated scratch directory. The Seatbelt checks first proved denial of writes beyond scratch and TCP connections to an unrelated loopback listener. Only the local synthetic inference endpoint was allowed. The script observed a single opening turn, a shell tool call to the scoped receipt endpoint, Working while the model's final response was withheld, and Ready after its actual Claude Stop hook. Retrying the public manual run with the same operation ID retained one occurrence and one attempt. A second disposable workspace reached a real folder-trust prompt. Swarm reported Needs input and submitted no opening request. Completion invoked outside the worker scope was refused. Public CLI jobs containing literal tab or carriage return recorded a Claude refusal with no worker or prompt and attempted the next configured route. A deterministic executable painted a new folder-trust modal immediately after receiving the bracketed paste. The run entered Attention and the executable observed no Enter.

Local verification passed `cargo test --workspace --locked -- --test-threads=1` with 72 passing tests and one existing opt-in test ignored. `cargo clippy --workspace --all-targets --locked -- -D warnings` passed. Live account inference, schedule reopen after exit, exact Claude quota fallback, recovery through a manual trust decision and Claude Discord/manager native input are separate open cases. The current route keeps the opening fenced after owner terminal input. A different Claude version needs its own composer and hook witness.

See the [Go scheduled-agent qualification](https://github.com/Nathandela/swarm/blob/f26648d69086e329132ac7849954d2f29a895387/docs/verification/scheduled-agents/README.md) and [Claude hook reference](https://code.claude.com/docs/en/hooks).

## Combined runtime on two native hosts

The build at `576e182b` passed the same scheduled Claude 2.1.329 scenario on native macOS arm64 and native Linux x86_64. Each run reached exactly one occurrence, one model tool call and one final model answer. An early receipt left the occurrence working until the native Stop/closing message arrived. A new trust dialog between paste and submission received no Enter. Tab and carriage-return prompts followed the explicit fallback route. The macOS executable SHA-256 was `d488ffe16b4e7d47fa910fa0fce4647f7af1346a2143caf78fb8572eee50f3a0`. The Linux executable SHA-256 was `d803e21580887c9315303c60c04690f42da54f63bb2c6faa3a2cc46d4f908dd1`.

To rerun on Linux x86_64, stage the candidate as `swarm` beside `native_fixture_sandbox.py` and `rust_claude_schedule.py`. Pass the directory, installed Claude executable and witness filename to [the Linux launcher](../../scripts/verification/provider_native_linux.sh). It creates fresh process, network and mount namespaces, brings up loopback, and drops its capabilities before running the test. It mounts the source files read-only and uses an ephemeral home and terminal. The model endpoint and keys are synthetic. No installed service participates.

## Linux x86_64 Claude Code 2.1.332

The same Linux launcher passed with the installed Claude Code 2.1.332 executable. The native composer submitted one opening prompt and the synthetic model observed one Bash completion call and one final answer. The receipt alone left the occurrence Working. The matching closing Stop and assistant response advanced it to Ready. Manual replay kept one occurrence. The real folder-trust gate, injected late modal, and unrepresentable control prompt checks also passed. The late-modal fixture used the same version banner as the native run.

The Rust candidate SHA-256 was `36c09cbf196995cdb576ec30f0d219a981d4aa1b1c1149b58e0dd48ebe171988`. The log SHA-256 was `6d2a24c6931400f2e4b4aef79c544811342b817dae8617008b6e429a42406e69`.

The same change passed the full scheduled witness with installed Claude Code 2.1.329 on Darwin arm64. The candidate SHA-256 was `4160a548a39c0260dc20e42f77b1727bb6bc4ed6db96c82952104424cd773826`. The log SHA-256 was `e6f2217e29dbaa6d2274ee77ac35eeb5ef7262d8c6dd73f56f6a731e17de6af6`.
