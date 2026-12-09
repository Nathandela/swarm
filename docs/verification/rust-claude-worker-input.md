# Rust Claude Code native worker input

Claude Code 2.1.329 is qualified on macOS arm64 for ordinary worker input bound to a private Discord place. A new worker installs the same sender and independently named queue guard used by the Go adapter. The shim waits for two live, authenticated native registrations for the same conversation. The guard retires on a conversation-changing native command or session end. Prior receipts remain readable after retirement.

The owner semantic endpoint requires an exact durable connector cutover for the operation, target incarnation, rendered text and origin. The shim rechecks the active installation and cutover while holding the connector guards at native handoff. It writes an uncertain receipt before handing out the operation once. It holds authority through the sender's immediate submission acknowledgement, with a bounded expiry enforced by the sender. Native rejection is retained separately. The input goes through Claude's own prompt queue while Claude controls its permission dialog.

```bash
python3 scripts/verification/rust_claude_worker_input.py /path/to/swarm /path/to/claude
```

The guarded witness copies the installed executable, validates the native provider sandbox's allowed and denied paths, uses a synthetic Claude API key and serves synthetic inference on the only allowed TCP endpoint. It binds a private synthetic personal installation without connecting to Discord. The script stages the exact connector cutover on disk to isolate the owner and shim behavior. It refuses a forged body and a caller with no cutover, accepts an exact retry without another queue entry, leaves a genuine native Bash permission dialog pending, waits for local denial, and observes the exact same message in the real provider's next model request. The requested sentinel file stays absent. Native `/clear` retires readiness and keeps the exact old receipt readable.

The Go modal and lifecycle witness `SWARM_NATIVE_ADMISSION_FIXTURE=1 go test ./internal/claudeinput -run '^TestNativeClaudeModalAdmission$' -count=1 -v` passed against a copied installed 2.1.329 in 23.81 seconds with the same loopback isolation class. That reference also observes stale enqueue exclusion after `/clear`, exact native interrupt, and separation of identical human and plugin text. These are distinct from this Rust witness.

The combined Rust witness can also use the public dispatch producer. Build the candidate and the unit test executable with `cargo build --workspace --locked` and `cargo test --workspace --locked --no-run`, then pass the executable printed for `src/main.rs` as the third script argument. The test admits an explicit worker-addressed synthetic personal message through the production inbox, obtains its actual worker incarnation through owner IPC, and exercises the actual connector cutover and receipt settlement. The provider-only witness still tests the missing cutover and exact retry paths directly. Neither fixture opens a real Discord account.

The combined serial Rust run passed 102 tests with three opt-in cases ignored. Clippy passed with warnings denied. Manager nonce/turn/tool custody, native permission decisions, other provider versions and live Discord or Anthropic accounts remain outside this evidence.

## Personal and guild delivery on macOS and Linux

Installed Claude 2.1.329 passed three independent runs on macOS arm64 and Linux x86_64. The personal DM admitted the owner’s explicitly addressed text. An enrolled guild thread admitted the owner’s mention and verified its audience again at the native effect. A separate guild run withdrew the audience at that recheck. Its native receipt was rejected and the subsequent real model request included a fresh local operator message with zero occurrences of the withdrawn text. In the accepted cases, the model observed the addressed message exactly once. All six runs preserved the pending Bash dialog and its protected file, then revoked the installation's native readiness on `/clear`.

The producer, owner IPC, receipt store, guild proof socket, native Claude plugin and PTY ran as real processes. The Discord message lookup and membership result were synthetic, as were the Claude inference responses. Use the optional native test executable argument to [the worker witness](../../scripts/verification/rust_claude_worker_input.py) with `--guild accepted` or `--guild revoked`. Run Linux through the scratch-only launcher with the staged test executable named `producer`. Live Discord delivery and a real encrypted call have separate release gates.

## Enrolled worker transcript startup

Claude 2.1.329 can create its native transcript with only a header before the first conversation row. The worker read stays pending while that bounded prefix is valid. After conversation records arrive, completion still requires the original transcript inode, expected prompt hash and linked assistant response. The parser refuses a conflicting conversation or checkout, malformed complete JSON and a scan that exhausts the size bound.

Six isolated enrolled worker runs per host completed the original prompt envelope and manager tool call, then recorded the expected reply. Darwin arm64 ran `46dd3b10`. Linux x86_64 ran `17de672c`, which also makes the test create its transcript with explicit `0600` permissions. The focused test passed on Linux under both the VM default umask and `077`. An earlier separate manager custody error was absent in the repeated runs. These runs qualify the transcript startup change and leave that custody error open.

| Native evidence | SHA-256 |
| --- | --- |
| Darwin enrolled runs, ordered list of six log digests | `13471f458b9993e8047e23676440b8e0f6a35c729b766160cd3dc5a518d96c4e` |
| Linux enrolled runs and focused file-mode tests | `b226aff0f3b69bdc5bad61586b47008d8b0ef50b785289c8a397be12692216a6` |

## Linux x86_64 Claude Code 2.1.332

The Linux x86_64 witness mounted the installed Claude Code 2.1.332 executable read-only in a private network namespace and supplied only loopback inference and synthetic Discord authority. The personal DM and enrolled guild thread each delivered one native message after local denial of the pending Bash request. Withdrawing the guild audience rejected the receipt, and the next native model request contained the local operator's follow-up and no withdrawn text. All three runs preserved the permission dialog until the local denial, kept the sentinel absent, and retired native readiness on `/clear`.

The enrolled manager used the same installed release to receive the original envelope, prove the native main-loop MCP tool call, and publish the expected reply. The private broker descriptor records the exact admitted release. Both sender and guard must report that release, even when both versions are individually qualified for the host. The Linux test exercised this distinction by attempting to join a 2.1.329 broker with 2.1.332 roles.

The joined `d9577d2f` Linux candidate passed the enrolled manager and the source-deletion control with an updated synthetic response fixture. Its first scoped read finds the Claude worker pending. After the exact transcript records a native close, the next read verifies the worker instance, job, attempt and result. The final logs have SHA-256 `16f0b00d2aa745b8e51c79ca107a167e0a3d88fc5354c97eb19efbc20fbc0268` and `91b321242a91ba5c5393b0c0beb6880c0262c8a53b1ea504c6d0054ac5681311`. The native issuer replacement and schedule passed with log SHA-256 `73961775751c8adc0eb7e6860b4413b26a9dbf966d027cfc7430dc2f6aacfafb` and `6d2a24c6931400f2e4b4aef79c544811342b817dae8617008b6e429a42406e69`. Two earlier runs refused account custody before the model tool calls. The cause of that transient refusal remains unresolved and the custody check is retained.

The private MCP bridge reads the agent and tool from the authenticated request's nested `call`. It gives enrolled Codex and Claude creates their supervisor launch budget plus two seconds, with five seconds for ordinary calls. The exact Darwin arm64 manager regression used real Claude 2.1.329 and Codex 0.172.0 over loopback, reached the replaced issuer process, and observed zero worker follow-ups or publications. Log SHA-256 is `f54ac7e1c28c5a536ed9b2f7b7569dbf2d0e3a434b40a5ce82735d9d334571a7`. The macOS fixture stages the native worker and its one private Codex socket under scratch. For the Linux manager witness, stage the Rust app and test as `swarm` and `producer`, with `rust_claude_manager.py`, `rust_claude_worker_input.py`, `native_fixture_sandbox.py`, `parity_runtime.py`, `parity_ipc.py` and `parity/swarm-parity` in their original relative layout. [Linux fixture launcher](../../scripts/verification/provider_native_linux.sh)

The budget regression and all default workspace tests passed on both native hosts, 282 on Darwin arm64 and 281 on Linux x86_64, with 26 separately guarded checks. The Mac test log SHA-256 is `e8bc62fcf53df2063754f1aa1099888287c725b07e8fbbd1959eec79e4067859`. The Linux log SHA-256 is `ce83cfced65696d160e7eca1d10757cfd2caa90ab655f84badac56d91c95e234`. Strict Clippy passed on Mac with log SHA-256 `36c313155b28f0f01c4d38a5bd20cbdf4eb30e84dbe08be1bdd6cc696e0a7dfb`.

The installed x86_64 executable SHA-256 was `a2df1f41bb00250992926420d0063f89b127cb81abdd284dbefb80c50ff1d026`. The Rust candidate SHA-256 was `36c09cbf196995cdb576ec30f0d219a981d4aa1b1c1149b58e0dd48ebe171988`.

| Linux fixture log | SHA-256 |
| --- | --- |
| Personal worker | `9baf58e23837bc84a82bb50910e860a127ccdd14e066aee154d03fceb4dd97ed` |
| Enrolled guild worker | `01bae57bd2762574b6c294a11417495c94fc50455ace0f44f6ac869fb3b631bd` |
| Withdrawn guild worker | `c25b3117e45ff9e4400c69125429340902dc393142f2b33adc35fdf81fc3abb3` |
| Enrolled manager | `16f0b00d2aa745b8e51c79ca107a167e0a3d88fc5354c97eb19efbc20fbc0268` |

The same Linux candidate exercised the replaced-issuer refusal with native Codex 0.172.0. The Claude manager proved its main-loop tool call, but the replacement invalidated the original issuer and the Codex worker received no follow-up. The log SHA-256 was `c4a97286aa7ace7acd2ae3ea40aa401e347fcd8d5fdec5759e4028909db591f6`.

The Darwin arm64 candidate passed the personal worker and enrolled manager witnesses with installed Claude Code 2.1.329. The focused Claude unit tests also passed on both platforms. The Darwin candidate SHA-256 was `4160a548a39c0260dc20e42f77b1727bb6bc4ed6db96c82952104424cd773826`. The personal worker and enrolled manager log SHA-256 values were respectively `b5b730a7b31b398373509bc07fef2af40b580ed7a5531bc5449b03abc3006a8d` and `c8837b2d128e8decaa66748a6e4cd8772df177683f9ac4b3f2772f6f0da01451`.

## Transient guard observation recovery

Go v0.29.30 (`02fc87ee`) supplies the Claude guard and its lifecycle interleaving fixture. The fixture failed against the prior Rust guard because a missed ordinary observation retired the conversation. It passes with the pinned guard and the unchanged Rust sender.

An ordinary worker pauses native input after an observation is lost. The same guard and sender establish fresh proof, then the guard confirms readiness in a normal heartbeat before pending prompts can continue. Old observations remain fenced, and a canceled, expired or unverifiable prompt stays dropped. Manager observation loss still retires the guard, and an explicitly retired ordinary guard requires a session refresh.

Run the no-provider spike with `node crates/swarm/assets/claude/plugin_lifecycle_test.mjs crates/swarm/assets/claude/plugin.js` and the broker checks with `cargo test --locked --bin swarm providers::claude_input::tests`. These scenarios use synthetic hooks and private broker state.

## Hook scope after `cd` and conversation changes

Claude Code keeps a `cd` across tool calls and switches its session ID on `/clear`, `/resume` and when a compacted conversation continues. The shim refused hooks from a subdirectory and every hook after a conversation change, closing the connection without a reply. Claude then showed `hook: failed to fill whole buffer` on each later hook, and Swarm's status for the session stopped updating. Over 14 days on the office VM, 2,915 failed hook calls in 42 transcripts came almost entirely from these two cases.

The shim now accepts a hook reported from the checkout or below it. After a conversation change it still records `claude-thread-changed.json`, so resume refuses an ambiguous source and native input readiness stays revoked. An ordinary session keeps reporting status; a manager still refuses. A refused hook now gets the reason in reply. On 2026-12-09 the worker witness with Claude Code 2.1.332 failed first ("status observed after /clear", screen showing `SessionStart:clear hook failed`), then passed twice with the fix, including a direct `swarm hook PreToolUse` from a subdirectory.
