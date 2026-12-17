# Reading a long Codex reply after switching sessions

On Linux, Swarm 1.0.19 (`9339f575`) showed the previous session immediately above the first visible line of an inline Codex reply. The switch changed the terminal display. Both Codex conversations remained intact.

## Reproduction

1. Use two disposable Codex sessions with `fullscreen_transcript = false` under `[tui]`. Give each a distinct name and a 70-line numbered reply. Let Bravo print its answer while attached and Alpha finish while detached.
2. Press Ctrl+N to switch from Bravo to Alpha. Keep the window size unchanged. Scroll up across the first visible line. Repeat with Ctrl+P, then Ctrl+Q and Enter.
3. In Bravo, open the transcript with Ctrl+T, switch away and back, then press q. Check the restored prompt, reply and Swarm footer all belong to Bravo.

The desktop run used VS Code 1.151.0 on Xvfb, an isolated profile with 1,000 rows of scrollback, keyboard shortcuts routed to the shell and X11 wheel events. Codex 0.177.3 ran against the [local Responses fixture](../../scripts/verification/parity_codex.py) in a private network namespace. The replies were synthetic.

At 78 columns by 24 rows, the recorded switch sent only Alpha lines 58–70 in 1.0.19. The patched build (`3fc1d6cb`) sent all 70 lines in order. The same counts held in the reverse direction.

| VS Code desktop after Ctrl+N | Result |
|---|---|
| [Swarm 1.0.19, ten rows up](rust-migration/codex-vscode-before.png) | Bravo's prompt sits directly above Alpha 058. |
| [Patched, ten rows up](rust-migration/codex-vscode-after.png) | Alpha 048–070 are contiguous. |
| [Patched, further up](rust-migration/codex-vscode-start.png) | The heading and Alpha 001 are readable. |

At 48 columns by 35 rows the cutoff moved to Alpha 047. With the fix, the same wheel motion showed Alpha 025–059 in order. Closing the transcript also restored Bravo's reply and footer in both window sizes.

The comparison below replays the two captured 80×24 PTY streams in VS Code's bundled xterm.js. Each side is scrolled up ten rows. Look at the line above Alpha 058.

![Swarm 1.0.19 shows Bravo 057 above Alpha 058. The patch shows Alpha 057 above Alpha 058.](rust-migration/codex-scrollback.png)

## Why it happened

The [shim](../../crates/swarm/src/shim.rs) gave its terminal parser zero scrollback. The attach snapshot contained only the active page. On return from the board's alternate screen, the [client](../../crates/swarm/src/board/attach.rs) repainted that page in the terminal's shared normal buffer. The previous session's history was still immediately above it. A same-size attach gave inline Codex no reason to redraw the missing lines. A resize sometimes hid the bug by prompting a fresh redraw.

The [snapshot](../../crates/swarm/src/shim/screen.rs) now carries up to 512 prior primary-screen rows as sanitized plain text, the primary grid beneath a transcript overlay and the worker's scroll margins. The client restores those rows and the styled visible page before forwarding live output. A named divider and a blank screen separate earlier terminal output. The client leaves older shell history available subject to the terminal's own scrollback limit.

Existing shims cannot supply rows they already discarded. A patched client separates those sessions and clears the underlying page when an old overlay has no primary snapshot. Full restoration requires a patched client and a session launched or resumed with a patched shim. For older history use the native Codex transcript.

## Checks on `3fc1d6cb`

- The two regression tests selected by `cargo test --locked --workspace attach_scrollback` failed on the original code and passed with the fix. They check the switch boundary and the shim's retained rows. The workspace run passed 513 tests with 30 ignored. Formatting, build and Clippy with warnings denied passed.
- Replaying the inline PTY streams in xterm.js and tmux recovered all 70 numbered lines after switching in either direction and reattaching. A second live answer extended the sequence to 140 lines. The resize test used 24, 15 and 31 rows. The full-screen control kept native wheel scrolling.
- Two streaming fixtures switched 100 times each, one with a fixed prompt region and one resetting the region like Codex. All 200 restored sequences were contiguous with the correct prompt. The checks also covered an older shim with a new client and an older client with a new shim.
- The [board harness](../../scripts/verification/parity/test_board.py) passed cycling, touch and mouse input, board regressions, daemon restart, the tmux grid comparison and terminal restoration.
