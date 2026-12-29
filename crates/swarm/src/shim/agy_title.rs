//! Only the owning interactive shim can run agy's local /rename command.
//! The supervisor's saved provider sample must still match the live hook.
//! Never edit agy's private stores or send a title through the agent API.
use super::{State, field, pty, runtime, worker_live};
use serde_json::Value;
use std::{
    io, thread,
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

fn composer(screen: &vt100::Screen, text: &str) -> bool {
    let cols = screen.size().1.get();
    let (row, col) = screen.cursor_position();
    if row == 0
        || screen.alternate_screen()
        || screen.hide_cursor()
        || !screen.bracketed_paste()
        || usize::from(col) != 2 + text.width()
    {
        return false;
    }
    let mut lines = screen.rows(0, cols).skip(usize::from(row - 1));
    let bar =
        |line: String| line.chars().count() == usize::from(cols) && line.chars().all(|c| c == '─');
    lines.next().is_some_and(bar)
        && lines.next().is_some_and(|line| {
            if text.is_empty() {
                line.trim_end() == ">"
            } else {
                line.trim_end().strip_prefix("> ") == Some(text)
            }
        })
        && lines.next().is_some_and(bar)
        // With the default status line, the left shortcut hint disappears
        // while typing. A menu or a second status row is ambiguous.
        && lines.next().is_none_or(|line| {
            line.trim().is_empty() || if text.is_empty() {
                line.starts_with("? for shortcuts")
            } else {
                line.starts_with("  ") && line.contains(" · ")
            }
        })
        && lines.all(|line| line.trim().is_empty())
}

fn ready(state: &State, meta: &Value, text: &str) -> bool {
    let observed = state.observations.lock().unwrap();
    let Some(title) = &observed.agy_title else {
        return false;
    };
    let screen = state.screen.lock().unwrap();
    observed.agy_rename_ready
        // A second command would replace the pending acknowledgement and
        // let the first echo look like a new, independent native rename.
        && observed.agy_rename_sent.is_none()
        && observed.agy_thread_confirmed
        && observed
            .agy_hook_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
        && observed
            .agy_hook_status
            .as_ref()
            .is_some_and(|s| s["Turn"] == "idle" && s["Interaction"] == "none")
        && title["name"] == meta["agy_title"]["name"]
        && title["observed_ns"] == meta["agy_title"]["observed_ns"]
        && screen.subscriber.is_none()
        && composer(screen.parser.screen(), text)
        && (!text.is_empty()
            || super::agy::terminal_status(screen.parser.screen())
                .is_some_and(|status| status["Turn"] == "idle"))
}

#[derive(Default)]
pub(super) struct Rename {
    attempted: Option<String>,
}

impl Rename {
    pub(super) fn check(&mut self, state: &State) -> io::Result<()> {
        let path = state.dir.join("session.json");
        let meta = runtime::read_json(&path)?;
        let name = field(&meta, "name");
        let stamp = field(&meta, "name_set_at");
        if meta["token"] != state.token {
            return Ok(());
        }
        if name == meta["agy_title"]["name"] {
            self.attempted = None;
            return Ok(());
        }
        if stamp.is_empty()
            || self.attempted.as_deref() == Some(stamp)
            || name.trim().is_empty()
            || name.trim() != name
            || name.chars().any(char::is_control)
            || name.chars().count() > 64
        {
            return Ok(());
        }
        let Ok(owner) = state.control.try_lock() else {
            return Ok(());
        };
        let command = format!("/rename {name}");
        if *owner != 0
            || !ready(state, &meta, "")
            || command.width() + 3
                >= usize::from(state.screen.lock().unwrap().parser.screen().size().1.get())
        {
            return Ok(());
        }
        worker_live(state)?;
        // Hold the input lease through the echo. Once bytes may have left,
        // never replay them for this edit, even if the screen becomes ambiguous.
        self.attempted = Some(stamp.to_owned());
        pty::input(&state.master, command.as_bytes())?;
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
            if ready(state, &meta, &command) {
                let current = runtime::read_json(&path)?;
                if current["token"] == state.token
                    && current["name_set_at"] == stamp
                    && current["name"] == name
                    && current["agy_title"] == meta["agy_title"]
                    && ready(state, &meta, &command)
                {
                    worker_live(state)?;
                    state.observations.lock().unwrap().agy_rename_sent = Some(name.into());
                    pty::input(&state.master, b"\r")?;
                }
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(draft: &str, footer: &str) -> vt100::Parser {
        let mut parser = vt100::Parser::new(10.try_into().unwrap(), 80.try_into().unwrap(), 0);
        let bar = "─".repeat(80);
        parser.process(
            format!("\x1b[?2004h{bar}\x1b[3;1H{bar}\x1b[4;1H{footer}\x1b[2;1H> {draft}").as_bytes(),
        );
        parser
    }

    #[test]
    fn require_empty_prompt_then_exact_single_line_echo() {
        let cmd = "/rename 🟠 Orchid next generation";
        for footer in ["", "? for shortcuts                  Gemini · high"] {
            let mut p = screen("", footer);
            assert!(composer(p.screen(), ""));
            assert!(!composer(p.screen(), cmd));
            p.process(b"\x1b[?25l");
            assert!(!composer(p.screen(), ""));
        }
        let echo = screen(cmd, "                                Gemini · high");
        assert!(composer(echo.screen(), cmd));
        assert!(!composer(echo.screen(), ""));
        assert!(!composer(screen("my draft", "").screen(), ""));
        assert!(!composer(screen("", "select permission").screen(), ""));
        assert!(!composer(
            screen("", "? for shortcuts\r\nmenu").screen(),
            ""
        ));
        assert!(!composer(screen("/rename old", "").screen(), cmd));
    }
}
