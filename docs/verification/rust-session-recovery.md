# Native session recovery on Linux

The December 25–26, 2026 trials cover the [recovery workflow](../operations/session-recovery.md) on Linux x86_64. The implementation and executable tests are at `8109a23a`, based on `2e4425ea`. The installed 1.1.0 binary provided the earlier behavior. All launches used disposable homes, session roots and loopback model responses. The [continuity specification](../specifications/rust-migration/session-continuity.md) defines the admission rules.

## Results

On Linux x86_64 with Rust 1.100.1, formatting, the locked workspace build and Clippy with warnings denied passed. The workspace tests ran twice, once with four test threads and once with default parallelism. Each run passed 807 main tests and 22 integration tests across nine targets. The default suite skips 39 opt-in tests. Nine focused tests covering boot evidence, file descriptors, process liveness and socket ownership passed 20 consecutive parallel runs. An earlier parallel run reported a live socket during simulated Discord shutdown. The fixture could release its lease while it still held the listener. It now closes its one-shot listener after accept.

Two previews on a separate copy of session metadata returned identical results. The recovery findings in `doctor --json` matched the last-boot warnings. The preview left file hashes, sizes and modification times unchanged.

## What the trials established

| Trial | Result required by the test |
|---|---|
| Codex 0.179.0, fresh and resumed PTYs | `/recap` keeps the root. A side pane holds automated input. A later `/new` or `/fork` requires a choice. Selecting the original or the fork verifies the actual native ID and rollout. No recovery sends a task. |
| Codex 0.151.0 | Two history and resume runs each kept one original task across a viewer switch. Five consecutive Context Guard runs reached 86% occupancy, waited for controller detach and issued one expected compaction continuation across daemon restart. |
| Owner selection | A changed revision, stale history selection or missing required confirmation refuses. A blank viewer that used `/resume` can expose a verified saved history. Neither a same-name row nor an unverified ID can supply one. |
| Native history | A never-written viewer, missing history, an archive and a compressed rollout have different actions. Explicit single-history repair preserves the backup. A replaced rollout or unsafe credential route refuses. |
| Lost replies and concurrency | A delayed app-server remains pending across daemon death. After release, the daemon settles the original operation without polling. Concurrent callers share one attempt. A competing state root cannot acquire a second open writer. |
| Claude Code 2.1.358 | Real CLI runs cover hooks, project and ancestor settings, subscription changes, a worktree, relocation, the board and external acquisition. A missing project receipt requires owner confirmation after the current project passes checks. |
| Boot and directory races | An intervening legacy boot demotes both groups to individual review. The same rule applies to a worker shut down before the first inventory update. A retry distinguishes a new or deleted session from a permanently unreadable record. |
| Stop and deletion | If no stop evidence can be saved, the provider stays alive. If exit persistence fails later, the acknowledgement waits. Deletion preserves an unsettled launch on receipt contention or write failure. A failed attempt cannot dismiss its predecessor unless the owner stopped it. |
| Activation and crash restore | The two saved conversations keep their native IDs, names and tags. Repeat restore stays idempotent and respects an owner stop. The candidate reports an unused viewer as unresolved. An outgoing 1.1.0 worker still creates a new viewer for that row on its first transition. |
| Three real Linux boots per scenario | The guest experiences a systemd reboot and a power cut. Only the two verified conversations reopen. A pending interaction needs review. Owner stops and deletion stay effective. A single native user task survives both recoveries. |

In the older Codex viewer, a new thread can be visible before the observer can subscribe. The installed build and an earlier candidate both stalled on this path. In four of five instrumented trials the first observer join returned `-32601` with `list_turns is not supported yet`. A retry joined the same thread one second later. The fifth trial took the existing missing-rollout path. The fix permits at most three retries of this exact observer error on 0.151.0. It does not retry task submission or broaden support for automatic compaction.

The release transition uses private managed slots with synthetic build stamps. The guest runs the actual Codex binary and a small Claude hook fixture. The real Claude CLI runs separately under the namespace harness. The tests cover a local Pilot context and a simulated lost reply. They do not certify hosted model access, macOS, signed artifacts or a production upgrade.

## Reproduce on a disposable Linux host

Use a private short scratch path. Run the shell excerpts from the repository root in Bash with `set -e`. The native tests require working user, network and PID namespaces, Bubblewrap, `ip`, `setpriv`, Python 3 and Git. Point `codex` and `claude` at native executables, not shell wrappers. The harness checks isolation and uses synthetic credentials.

```sh
set -e
umask 077
scratch=$(mktemp -d /tmp/sr.XXXXXX)
export TMPDIR="$scratch"
cargo fmt --all -- --check
cargo build --workspace --locked
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked --no-fail-fast -- --test-threads=4
cargo test --workspace --locked --no-fail-fast
candidate=$PWD/target/debug/swarm
v=$PWD/scripts/verification
codex=$(readlink -f "$(command -v codex)")
claude=$(readlink -f "$(command -v claude)")
python3 -B "$v/parity_runtime.py" --candidate "$candidate" --exit-receipt-fault
(cd "$v" && /usr/bin/python3 -B -c 'import parity_pilot as p, sys
from pathlib import Path
p.interrupted_requests(Path(sys.argv[1]))' "$candidate")
```

For Codex 0.179.0 run the following matrix. The separate `--history-check --resume-check` also exercises 0.151.0 when `--provider` points at that executable. The newer helper signatures do not widen Context Guard support.

```sh
codex_test=(python3 -B "$v/parity_codex.py" --candidate "$candidate" --provider "$codex" --native --loopback-model)
for scenario in control recap compact side new fork recap-new side-fork fork-select history late race; do
    "${codex_test[@]}" --recovery-case "$scenario"
done
"${codex_test[@]}" --history-check --resume-check
"${codex_test[@]}" --history-check --resume-check --alternate-check
"${codex_test[@]}" --reattach-check

# Point codex151 at a separate 0.151.0 executable for the compatibility checks.
legacy_codex_test=(python3 -B "$v/parity_codex.py" --candidate "$candidate" --provider "$codex151" --native --loopback-model)
"${legacy_codex_test[@]}" --history-check --resume-check
"${legacy_codex_test[@]}" --context-guard-check
```

Stage only test files and binaries. The native wrapper mounts the fixture read-only, brings up loopback and drops capabilities.

```sh
fixture=$scratch/fixture
mkdir "$fixture"
cp -R "$v"/*.py "$v/parity" "$fixture/"
cp "$candidate" "$fixture/swarm"
for mode in direct hooks subscription board worktree-board relocate external profile; do
    sh "$v/provider_native_linux.sh" "$fixture" "$claude" rust_claude_resume.py "$mode"
done
sh "$v/provider_native_linux.sh" "$fixture" "$codex" codex_relocation.py rust-subscription
```

For upgrade trials, set `legacy` to a copy of the 1.1.0 executable. Use the wrapper for both runs. The crash step may only run with private process and network namespaces. The version and source values below label disposable test slots.

```sh
for n in 1 2; do
    SWARM_BUILD_VERSION="1.1.$n" SWARM_BUILD_COMMIT="$(printf '%040d' "$n")" \
        cargo build --locked -p swarm
    if [ "$n" = 1 ]; then cp "$candidate" "$fixture/swarm"
    else cp "$candidate" "$fixture/swarm-next"
    fi
done
cargo build --workspace --locked
sh "$v/provider_native_linux.sh" "$fixture" "$claude" rust_upgrade_carry.py codex "$codex"
sh "$v/provider_native_linux.sh" "$fixture" "$claude" rust_upgrade_carry.py profile "$codex"
cp "$legacy" "$fixture/swarm"
sh "$v/provider_native_linux.sh" "$fixture" "$claude" rust_upgrade_carry.py legacy-codex "$codex"
```

The `profile` case uses a private loopback token. It starts without a native login, checks refusals for missing and changed credentials, restarts the owner, resumes the exact history, and verifies hands-off, supervised and repeatable launches. The named carry trial requires two builds with profile support. A replaced token must block the upgrade with all original viewers still running. After restoring the credential the saved Claude conversation must contain one copy of the original user turn, including after crash recovery.

## Reboot evidence

Run `rust_reboot.py` on the host. Only its disposable guest runs `reboot/guest.py`. The host builds a temporary ext4 disk and initramfs for QEMU TCG. It provides no network device or host filesystem mounts. The tested Ubuntu environment used distro Python 3.10, systemd, static BusyBox, `cpio`, `mkfs.ext4` and a readable 5.15.0-208-generic kernel with the matching uncompressed `virtio_blk.ko`. Set `kernel` and `block_module` to those local paths. A separately staged QEMU may need `--qemu`, `--bios` and `--rom-dir`.

```sh
boot=(/usr/bin/python3 -uB "$v/rust_reboot.py" --candidate "$candidate" --codex "$codex"
      --kernel "$kernel" --block-module "$block_module")
"${boot[@]}"
"${boot[@]}" --legacy "$legacy"
```

1. The first boot creates idle, interrupted, stopped and deleted sessions. Codex completes one turn and a recap. With 1.1.0 the recap produces a real conflict marker.
2. After systemd shuts down, the second boot previews before starting the daemon. The candidate uses `R`, `v` and `y` on a PTY. With legacy evidence, the batch opens nothing. Individual confirmations reopen the two conversations and keep the original marker.
3. The harness terminates only its own QEMU process after checking the two successors. The third boot verifies the persisted state, reopens the same histories, repeats the apply and checks that deleting the latest successor cannot revive its predecessor. Dismissing a review row retains its files.

The guest checks the actual native rollout and loopback request history in addition to the roster. A clean run ends with `Three distinct boots, graceful shutdown and sudden power loss passed.`

## Review and release boundary

The implementation incorporates the earlier local chooser work tracked in `swarm-8yyx`. Independent Claude Code Opus reviews examined native event identity, boot selection, launch receipts, stop and deletion precedence, interrupted carries and owner controls. Review prompted checks for owner stops during carry, deletion of failed attempts, stale boot indexes and partial batch results. The executable checks above provide the runtime evidence. Release qualification still requires the [signed build procedure](../operations/rust-preview-release.md) and native testing on each target platform. Use cold activation for the first transition away from the older carry worker.
