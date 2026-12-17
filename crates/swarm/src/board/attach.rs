use super::{
    term,
    touch::{LABEL, Touch},
};
use crate::ipc::{Client, field, wire};
use crate::supervisor::runtime::{MAX_PTY_DIMENSION, SCROLLBACK_ROWS};
use crate::terminal_mouse::utf8_continuations;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) const CAPABILITIES: &[&str] = &["attach", "agy-permission-v1"];
const LIVE_OUTPUT: u8 = 2;
const INPUT: u8 = 3;
const MAX_SNAPSHOT: u64 = 200 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(40);
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exit {
    Board,
    Next,
    Previous,
}

pub(super) fn run(
    path: &Path,
    id: &str,
    name: &str,
    touch_back: bool,
    output: &mut impl Write,
) -> io::Result<Exit> {
    run_client(
        Client::dial(path, CAPABILITIES)?,
        id,
        name,
        touch_back,
        true,
        output,
    )
}

pub(super) fn run_client(
    mut client: Client,
    id: &str,
    name: &str,
    touch_back: bool,
    cycle: bool,
    output: &mut impl Write,
) -> io::Result<Exit> {
    if !client.supports("attach") {
        return Err(io::Error::other("Terminal attach capability was refused"));
    }
    let agy_permission = client.supports("agy-permission-v1");
    let lease = client.request("attach", Some(id), "lease")?;
    if field(&lease, "endpoint_id") != client.endpoint() || field(&lease, "session_id") != id {
        return Err(io::Error::other(
            "attach lease does not match the selected session",
        ));
    }
    let generation = lease["generation"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| io::Error::other("attach lease has no valid generation"))?;
    let length = lease["snapshot_len"].as_u64().unwrap_or_default();
    if length > MAX_SNAPSHOT {
        return Err(io::Error::other("attach snapshot exceeds protocol limit"));
    }
    let snapshot = client.take_snapshot(length as usize)?;
    let (mut stream, endpoint) = client.into_attach_parts();
    let send_control =
        |op, dimensions: Option<(u16, u16)>, stream: &mut std::os::unix::net::UnixStream| {
            let mut message = json!({
                "op": op, "endpoint_id": endpoint, "session_id": id, "generation": generation,
            });
            if let Some((cols, rows)) = dimensions {
                message["cols"] = json!(cols);
                message["rows"] = json!(rows);
            }
            wire::write_frame(stream, wire::CONTROL, &serde_json::to_vec(&message)?)
        };
    let mut geometry = term::size();
    let mut paint = String::from(term::SYNC_BEGIN);
    paint.push_str(term::RESTORE);
    let mut footer = if touch_back {
        Touch::from_snapshot(&snapshot)
    } else {
        Touch::passive()
    };
    render_snapshot(
        &snapshot,
        geometry,
        name,
        cycle,
        Some(&mut footer),
        &mut paint,
    )?;
    paint.push_str(term::SYNC_END);
    output.write_all(paint.as_bytes())?;
    output.flush()?;
    send_control("resize", Some(worker_size(geometry)), &mut stream)?;

    let mut permission = None;
    let permission_control = |stream: &mut std::os::unix::net::UnixStream,
                              op: &str,
                              request: &str,
                              display: &str,
                              choice: Option<u64>| {
        runtime_control(
            stream,
            &json!({
                "op":op,"endpoint_id":endpoint,"session_id":id,"generation":generation,
                "request":request,"display":display,"choice":choice,
            }),
        )
    };
    let new_filter = || AttachKeys {
        no_cycle: !cycle,
        ..AttachKeys::default()
    };
    let mut filter = new_filter();
    let mut resized = false;
    let mut seen = Vec::new();
    let mut input = [0; 4096];
    let mut last_input = Instant::now();
    while !term::stopped() {
        let next = term::size();
        if next != geometry {
            geometry = next;
            send_control("resize", Some(worker_size(geometry)), &mut stream)?;
            footer.cancel_press();
            resized = true;
        }
        if footer.needs_paint(resized) {
            paint.clear();
            let region = resized.then(|| default_region(geometry));
            repaint(&mut paint, name, geometry, cycle, Some(&mut footer), region);
            output.write_all(paint.as_bytes())?;
            output.flush()?;
            resized = false;
        }
        let (input_ready, socket_ready) = term::ready(Some(stream.as_raw_fd()), POLL)?;
        if socket_ready {
            let (tag, payload) = match wire::read_frame(&mut stream) {
                Ok(frame) => frame,
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error),
            };
            match tag {
                LIVE_OUTPUT => {
                    seen.clear();
                    if let Err(error) = footer.observe(&payload, &mut seen) {
                        let _ = send_control("detach", None, &mut stream);
                        return Err(error);
                    }
                    output.write_all(&seen)?;
                    output.flush()?;
                }
                wire::CONTROL => {
                    let message: Value = serde_json::from_slice(&payload)?;
                    match field(&message, "op") {
                        "agy_permission" if agy_permission => {
                            if message["endpoint_id"] != endpoint
                                || message["session_id"] != id
                                || message["generation"] != generation
                            {
                                return Err(io::Error::other(
                                    "invalid Antigravity permission display scope",
                                ));
                            }
                            permission = None;
                            filter = new_filter();
                            if let Some(menu) = PermissionInput::offer(&message) {
                                output.flush()?;
                                if unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) } == 0
                                {
                                    permission_control(
                                        &mut stream,
                                        "agy_permission_displayed",
                                        &menu.request,
                                        &menu.display,
                                        None,
                                    )?;
                                    permission = Some(menu);
                                }
                            }
                            // The readiness bit may refer to input flushed above.
                            continue;
                        }
                        "detached" | "detach" | "lease_revoked" => break,
                        "error" => {
                            return Err(io::Error::other(field(&message, "error").to_owned()));
                        }
                        _ => {}
                    }
                }
                _ => return Err(io::Error::other("unexpected frame after attach snapshot")),
            }
        }
        if input_ready {
            let count = term::input(&mut input)?;
            if count == 0 {
                break;
            }
            last_input = Instant::now();
            let was_paste = filter.paste;
            let (bytes, command) =
                filter.feed_touch(&input[..count], touch_back.then_some(&mut footer));
            if let Some(menu) = &mut permission {
                if was_paste
                    || filter.paste
                    || bytes
                        .windows(PASTE_START.len())
                        .any(|bytes| bytes == PASTE_START)
                {
                    menu.digits.clear();
                    menu.invalid = false;
                } else if let Some(choice) = menu.input(&bytes, output)? {
                    permission_control(
                        &mut stream,
                        "agy_permission_reply",
                        &menu.request,
                        &menu.display,
                        Some(choice),
                    )?;
                    permission = None;
                }
            } else if !bytes.is_empty() {
                wire::write_frame(&mut stream, INPUT, &bytes)?;
            }
            if let Some(exit) = command {
                send_control("detach", None, &mut stream)?;
                return Ok(exit);
            }
        } else if !filter.paste
            && !filter.pending.is_empty()
            && last_input.elapsed() >= Duration::from_millis(50)
        {
            let mut pending = Vec::new();
            filter.flush_pending(&mut pending, touch_back.then_some(&mut footer));
            if let Some(menu) = &mut permission {
                if let Some(choice) = menu.input(&pending, output)? {
                    permission_control(
                        &mut stream,
                        "agy_permission_reply",
                        &menu.request,
                        &menu.display,
                        Some(choice),
                    )?;
                    permission = None;
                }
            } else if !pending.is_empty() {
                wire::write_frame(&mut stream, INPUT, &pending)?;
            }
        }
    }
    Ok(Exit::Board)
}

fn runtime_control(stream: &mut std::os::unix::net::UnixStream, message: &Value) -> io::Result<()> {
    wire::write_frame(stream, wire::CONTROL, &serde_json::to_vec(message)?)
}

struct PermissionInput {
    request: String,
    display: String,
    choices: u64,
    digits: String,
    invalid: bool,
}

impl PermissionInput {
    fn offer(message: &Value) -> Option<Self> {
        let request = field(message, "request");
        let choices = message["choices"]
            .as_u64()
            .filter(|choices| (1..=12).contains(choices))?;
        let display = field(message, "display");
        (crate::supervisor::runtime::valid_id(request)
            && crate::supervisor::runtime::valid_id(display))
        .then_some(Self {
            request: request.into(),
            display: display.into(),
            choices,
            digits: String::new(),
            invalid: false,
        })
    }

    fn input(&mut self, bytes: &[u8], output: &mut impl Write) -> io::Result<Option<u64>> {
        for &byte in bytes {
            match byte {
                b'0'..=b'9' if !self.invalid && self.digits.len() < 2 => {
                    self.digits.push(char::from(byte));
                    output.write_all(&[byte])?;
                }
                8 | 127 if !self.invalid => {
                    if self.digits.pop().is_some() {
                        output.write_all(b"\x08 \x08")?;
                    }
                }
                b'\r' | b'\n' => {
                    let value = (!self.invalid)
                        .then(|| self.digits.parse::<u64>().ok())
                        .flatten()
                        .filter(|&choice| choice <= self.choices);
                    self.digits.clear();
                    self.invalid = false;
                    output.write_all(b"\r\n")?;
                    output.flush()?;
                    if value.is_some() {
                        return Ok(value);
                    }
                }
                _ => self.invalid = true,
            }
        }
        output.flush()?;
        Ok(None)
    }
}

fn worker_size((cols, rows): (u16, u16)) -> (u16, u16) {
    (cols, if rows >= 3 { rows - 1 } else { rows })
}

fn default_region(geometry: (u16, u16)) -> (u16, u16) {
    (1, worker_size(geometry).1.min(MAX_PTY_DIMENSION))
}

fn repaint(
    output: &mut String,
    name: &str,
    (cols, rows): (u16, u16),
    cycle: bool,
    touch: Option<&mut Touch>,
    region: Option<(u16, u16)>,
) {
    use std::fmt::Write;
    let active = touch.is_some_and(|touch| touch.paint((cols, rows), output));
    if rows >= 3 {
        let nav = if cycle { "  ctrl+p/ctrl+n switch" } else { "" };
        let label = if active {
            format!("{LABEL}  {name}{nav}")
        } else {
            format!("{name}  ctrl+q returns to swarm{nav}")
        };
        let text = super::clip(&label, cols);
        output.push_str("\x1b7\x1b[?6l");
        if let Some((top, bottom)) = region {
            let _ = write!(output, "\x1b[{top};{bottom}r");
        }
        let _ = write!(output, "\x1b[{rows};1H\x1b[0;2m{text}\x1b[0m\x1b[K\x1b8");
    } else if region.is_some() {
        output.push_str("\x1b[r");
    }
}

fn render_snapshot(
    bytes: &[u8],
    geometry: (u16, u16),
    name: &str,
    cycle: bool,
    touch: Option<&mut Touch>,
    output: &mut String,
) -> io::Result<()> {
    let blank = json!({"version":1, "lines":[], "cursorVisible":true});
    let snap: Value = if bytes.is_empty() {
        blank.clone()
    } else {
        serde_json::from_slice(bytes)?
    };
    if snap["version"].as_u64() != Some(1) {
        return Err(io::Error::other("unsupported attach snapshot version"));
    }
    let region =
        |grid| Some(scroll_region(grid, geometry).unwrap_or_else(|| default_region(geometry)));
    if flag(&snap, "altScreen") {
        // An overlay can close without repainting. Older shims have no underlying grid.
        let primary = snap.get("primary").unwrap_or(&blank);
        render_grid(primary, geometry, name, output)?;
        repaint(output, name, geometry, cycle, None, region(primary));
    }
    render_grid(&snap, geometry, name, output)?;
    restore_input_modes(&snap, output);
    repaint(output, name, geometry, cycle, touch, region(&snap));
    Ok(())
}

fn scroll_region(snap: &Value, geometry: (u16, u16)) -> Option<(u16, u16)> {
    let (cols, rows) = term::launch_size(worker_size(geometry));
    if snap["cols"] != cols || snap["rows"] != rows {
        return None; // The imminent PTY resize resets the margins.
    }
    let top = u16::try_from(snap["scrollRegion"][0].as_u64()?).ok()?;
    let bottom = u16::try_from(snap["scrollRegion"][1].as_u64()?).ok()?;
    (top > 0 && top < bottom && bottom <= rows).then_some((top, bottom))
}

fn render_grid(
    snap: &Value,
    geometry: (u16, u16),
    name: &str,
    output: &mut String,
) -> io::Result<()> {
    use std::fmt::Write;
    let (cols, rows) = term::launch_size(worker_size(geometry));
    let lines = snap["lines"]
        .as_array()
        .ok_or_else(|| io::Error::other("snapshot has no lines"))?;
    let cursor_y = snap["cursorY"]
        .as_u64()
        .unwrap_or_default()
        .min(lines.len().saturating_sub(1) as u64) as usize;
    let height = usize::from(rows);
    // Match vt100's pending resize: keep the cursor visible and reclaim history when taller.
    let push = (cursor_y + 1).saturating_sub(height);
    let pull = if flag(snap, "altScreen") {
        output.push_str("\x1b[?1049h\x1b[0m\x1b[2J\x1b[H");
        0
    } else {
        let history = match snap.get("scrollback") {
            None => &[][..],
            Some(Value::Array(rows)) => &rows[rows.len().saturating_sub(SCROLLBACK_ROWS)..],
            _ => return Err(io::Error::other("invalid attach scrollback")),
        };
        let pull = height.saturating_sub(lines.len()).min(history.len());
        // Scroll the existing page into history, then leave a blank viewport between sessions.
        let _ = write!(
            output,
            "\x1b[0m\x1b[?6l\x1b[r\x1b[?7h\x1b[{};1H",
            geometry.1
        );
        for _ in 0..=geometry.1 {
            output.push_str("\r\n");
        }
        let label = super::clip(&format!("── Swarm · {name} ──"), cols);
        let _ = write!(output, "\x1b[2m{label}\x1b[0m");
        for (index, line) in history.iter().enumerate() {
            let text = line
                .as_str()
                .ok_or_else(|| io::Error::other("invalid scrollback row"))?;
            let width = if index < history.len() - pull {
                MAX_PTY_DIMENSION
            } else {
                cols
            };
            output.push_str("\r\n");
            output.push_str(&super::clip(text, width));
        }
        for line in &lines[..push] {
            output.push_str("\r\n");
            render_line(line, MAX_PTY_DIMENSION, output);
        }
        output.push_str("\x1b[0m");
        for _ in pull..usize::from(geometry.1) {
            output.push_str("\r\n");
        }
        pull
    };
    for (row, line) in (pull..height).zip(&lines[push..]) {
        let _ = write!(output, "\x1b[{};1H", row + 1);
        render_line(line, cols, output);
    }
    let cursor_x = snap["cursorX"]
        .as_u64()
        .unwrap_or_default()
        .min(u64::from(cols - 1));
    let _ = write!(
        output,
        "\x1b[0m\x1b[{};{}H\x1b[?25{}",
        (cursor_y + 1 + pull - push).min(height),
        cursor_x + 1,
        if flag(snap, "cursorVisible") {
            'h'
        } else {
            'l'
        }
    );
    Ok(())
}

fn render_line(line: &Value, cols: u16, output: &mut String) {
    let mut remaining = cols;
    if let Some(runs) = line["runs"].as_array() {
        for run in runs {
            let width = run["width"].as_u64().unwrap_or_default();
            if remaining == 0 || width == 0 || width > 1000 {
                break;
            }
            style(run, output);
            let width = remaining.min(width as u16);
            output.push_str(&super::clip(field(run, "text"), width));
            remaining -= width;
        }
    }
}

fn restore_input_modes(snap: &Value, output: &mut String) {
    use std::fmt::Write;
    let modes = &snap["inputModes"];
    let mouse = &snap["mouse"];
    const TRACKING: [u64; 5] = [9, 1000, 1001, 1002, 1003];
    const ENCODING: [u64; 4] = [1005, 1006, 1015, 1016];
    let mut enable = |mode| {
        let _ = write!(output, "\x1b[?{mode}h");
    };
    if flag(modes, "known") {
        for (key, valid) in [
            ("tracking", TRACKING.as_slice()),
            ("encoding", ENCODING.as_slice()),
        ] {
            if let Some(mode) = modes[key].as_u64().filter(|n| valid.contains(n)) {
                enable(mode);
            }
        }
        for (key, mode) in [
            ("cursorKeys", 1),
            ("focus", 1004),
            ("altScroll", 1007),
            ("paste", 2004),
        ] {
            if flag(modes, key) {
                enable(mode);
            }
        }
    } else if modes.is_null() && flag(mouse, "known") {
        for (key, mode_bits) in [
            ("tracking", TRACKING.as_slice()),
            ("encoding", ENCODING.as_slice()),
        ] {
            let mask = mouse[key].as_u64().unwrap_or_default();
            if mask.is_power_of_two()
                && let Some(mode) = mode_bits.get(mask.trailing_zeros() as usize)
            {
                enable(*mode);
            }
        }
    }
}

fn flag(row: &Value, field: &str) -> bool {
    row[field].as_bool().unwrap_or(false)
}

fn style(run: &Value, output: &mut String) {
    use std::fmt::Write;
    output.push_str("\x1b[0");
    for (key, code) in [
        ("bold", 1),
        ("faint", 2),
        ("italic", 3),
        ("underline", 4),
        ("reverse", 7),
    ] {
        if flag(run, key) {
            let _ = write!(output, ";{code}");
        }
    }
    for (key, code) in [("fg", 38), ("bg", 48)] {
        let color = field(run, key);
        if let Some(rgb) = color
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        {
            let _ = write!(
                output,
                ";{code};2;{};{};{}",
                rgb >> 16,
                (rgb >> 8) & 255,
                rgb & 255
            );
        }
    }
    output.push('m');
}

#[derive(Default)]
struct AttachKeys {
    no_cycle: bool,
    pending: Vec<u8>,
    paste: bool,
    string_payload: bool,
    escape: bool,
    utf8_left: u8,
}

impl AttachKeys {
    #[cfg(test)]
    fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, Option<Exit>) {
        self.feed_touch(bytes, None)
    }

    fn feed_touch(
        &mut self,
        bytes: &[u8],
        mut touch: Option<&mut Touch>,
    ) -> (Vec<u8>, Option<Exit>) {
        let mut out = Vec::with_capacity(bytes.len() + self.pending.len());
        for &byte in bytes {
            if self.paste {
                self.pending.push(byte);
                while !PASTE_END.starts_with(&self.pending) {
                    out.push(self.pending.remove(0));
                }
                if self.pending == PASTE_END {
                    out.append(&mut self.pending);
                    self.paste = false;
                }
                continue;
            }
            if self.string_payload {
                out.push(byte);
                if byte == 7 || (self.escape && byte == b'\\') {
                    self.string_payload = false;
                }
                self.escape = byte == 27;
                continue;
            }
            if self.utf8_left > 0 && (0x80..=0xbf).contains(&byte) {
                self.utf8_left -= 1;
                out.push(byte);
                continue;
            }
            self.utf8_left = utf8_continuations(byte);
            if self.pending == b"\x1b" && matches!(byte, b']' | b'P' | b'_' | b'^' | b'X') {
                self.string_payload = true;
                out.append(&mut self.pending);
                out.push(byte);
                continue;
            }
            if let Some(exit) = match byte {
                0x11 => Some(Exit::Board),
                0x0e if !self.no_cycle => Some(Exit::Next),
                0x10 if !self.no_cycle => Some(Exit::Previous),
                _ => None,
            } {
                self.flush_pending(&mut out, touch.as_deref_mut());
                return (out, Some(exit));
            }
            if byte == 27
                || (byte == 0x9b && touch.as_ref().is_some_and(|touch| touch.retain_input()))
            {
                self.flush_pending(&mut out, touch.as_deref_mut());
                self.pending.push(byte);
                continue;
            }
            if self.pending.is_empty() {
                if let Some(touch) = &mut touch {
                    touch.cancel_press();
                }
                out.push(byte);
                continue;
            }
            self.pending.push(byte);
            if self.pending == b"\x1b[" {
                continue;
            }
            if (self.pending.starts_with(b"\x1b[") || self.pending.starts_with(b"\x9b"))
                && !(0x40..=0x7e).contains(&byte)
                && self.pending.len() < 64
            {
                continue;
            }
            if let Some(touch) = &mut touch {
                if touch.retain_input() && mouse_prefix(&self.pending) {
                    let (consume, clicked) = touch.mouse(&self.pending);
                    if clicked {
                        self.pending.clear();
                        return (out, Some(Exit::Board));
                    }
                    if consume {
                        self.pending.clear();
                        continue;
                    }
                } else {
                    touch.cancel_press();
                }
            }
            if self.pending == PASTE_START {
                self.paste = true;
            } else if let Some(exit) = kitty_command(&self.pending)
                && (!self.no_cycle || exit == Exit::Board)
            {
                self.pending.clear();
                return (out, Some(exit));
            }
            out.append(&mut self.pending);
        }
        (out, None)
    }

    fn flush_pending(&mut self, output: &mut Vec<u8>, touch: Option<&mut Touch>) {
        let consumed = touch.is_some_and(|touch| {
            touch.retain_input() && mouse_prefix(&self.pending) && touch.mouse(&self.pending).0
        });
        if consumed {
            self.pending.clear();
        } else {
            output.append(&mut self.pending);
        }
    }
}

fn mouse_prefix(frame: &[u8]) -> bool {
    frame.starts_with(b"\x1b[<") || frame.starts_with(b"\x9b<")
}

fn kitty_command(frame: &[u8]) -> Option<Exit> {
    let text = std::str::from_utf8(frame.strip_prefix(b"\x1b[")?.strip_suffix(b"u")?).ok()?;
    let mut fields = text.split(';');
    let key = fields.next()?.split(':').next()?;
    let mut modifiers = fields.next()?.split(':');
    let mask: u16 = modifiers.next()?.parse().ok()?;
    // Caps and Num Lock do not change the shortcut. Modified chords and releases belong to the PTY.
    if mask.checked_sub(1)? & !0xc0 != 4
        || !matches!(modifiers.next(), None | Some("1" | "2"))
        || modifiers.next().is_some()
    {
        return None;
    }
    match key {
        "113" => Some(Exit::Board),
        "110" => Some(Exit::Next),
        "112" => Some(Exit::Previous),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attach_grid(terminal: &mut vt100::Parser, bytes: &[u8]) {
        let (rows, cols) = terminal.screen().size();
        let size = (cols.get(), rows.get());
        let mut output = String::from(term::RESTORE);
        render_snapshot(bytes, size, "bravo", true, None, &mut output).unwrap();
        terminal.process(output.as_bytes());
    }

    #[test]
    fn attach_scrollback_belongs_to_the_selected_session() {
        let mut terminal = vt100::Parser::new(4.try_into().unwrap(), 32.try_into().unwrap(), 100);
        terminal.process(b"shell\r\nA1\r\nA2\r\nA3\r\nA4\r\nA5\r\nA6");
        let snapshot = json!({
            "version": 1, "cursorY": 2, "cursorX": 2, "cursorVisible": true,
            "scrollback": ["B1","B2","B3"],
            "lines": (["B4","B5","B6"].map(|text| json!({"runs":[{"width":2,"text":text}]}))),
        });
        attach_grid(&mut terminal, snapshot.to_string().as_bytes());
        let screen = terminal.screen_mut();
        assert_eq!(screen.cursor_position(), (2, 2));
        screen.set_scrollback(1);
        assert_eq!(screen.contents(), "B3\nB4\nB5\nB6");
        screen.set_scrollback(3);
        assert_eq!(screen.contents(), "B1\nB2\nB3\nB4");
        screen.set_scrollback(4);
        assert!(screen.contents().starts_with("── Swarm · bravo ──\nB1"));
        screen.set_scrollback(8);
        assert!(screen.contents().is_empty());
        screen.set_scrollback(12);
        assert_eq!(screen.contents(), "A3\nA4\nA5\nA6");
        screen.set_scrollback(usize::MAX);
        assert!(screen.contents().starts_with("shell"));
    }

    #[test]
    fn closing_a_reattached_overlay_cannot_reveal_another_worker() {
        let mut terminal = vt100::Parser::new(4.try_into().unwrap(), 32.try_into().unwrap(), 100);
        let mut overlay = json!({
            "version":1, "altScreen":true,
            "lines":[{"runs":[{"text":"transcript","width":10}]}],
            "primary":{"scrollback":["B1"], "lines":[{"runs":[{"text":"B2","width":2}]},{},{}]},
        });
        terminal.process(b"unrelated");
        attach_grid(&mut terminal, overlay.to_string().as_bytes());
        assert!(terminal.screen().contents().starts_with("transcript"));
        terminal.process(b"\x1b[?1049l");
        assert!(terminal.screen().contents().starts_with("B2"));
        terminal.screen_mut().set_scrollback(1);
        assert!(terminal.screen().contents().starts_with("B1\nB2"));
        terminal.screen_mut().set_scrollback(0);

        overlay.as_object_mut().unwrap().remove("primary");
        for bytes in [overlay.to_string().as_bytes(), b""] {
            terminal.process(b"\x1b[Hunrelated");
            attach_grid(&mut terminal, bytes);
            terminal.process(b"\x1b[?1049l");
            assert!(!terminal.screen().contents().contains("unrelated"));
            assert!(terminal.screen().contents().contains("bravo"));
        }
    }

    #[test]
    fn reattach_matches_the_worker_when_height_and_width_change_together() {
        let mut terminal = vt100::Parser::new(4.try_into().unwrap(), 5.try_into().unwrap(), 100);
        let mut snap = json!({
            "version":1, "scrollback":["1234567890"], "cursorY":1,
            "lines":[{"runs":[{"text":"one","width":3}]},{"runs":[{"text":"two","width":3}]}],
        });
        attach_grid(&mut terminal, snap.to_string().as_bytes());
        assert!(terminal.screen().contents().starts_with("12345\none\ntwo"));
        assert_eq!(terminal.screen().cursor_position(), (2, 0));
        snap["lines"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!({"runs":[{"text":"abcdefghij","width":10}]}));
        snap["lines"]
            .as_array_mut()
            .unwrap()
            .push(json!({"runs":[{"text":"three","width":5}]}));
        snap["cursorY"] = json!(3);
        attach_grid(&mut terminal, snap.to_string().as_bytes());
        assert!(terminal.screen().contents().starts_with("one\ntwo\nthree"));
        assert_eq!(terminal.screen().cursor_position(), (2, 0));
        terminal.screen_mut().set_scrollback(2);
        assert!(terminal.screen().contents().starts_with("abcdefghij\none"));
    }

    #[test]
    fn leaving_a_full_screen_worker_releases_the_shells_last_row() {
        let mut terminal = vt100::Parser::new(5.try_into().unwrap(), 48.try_into().unwrap(), 100);
        terminal.process(b"\x1b[3;7H");
        terminal.process(term::ENTER_BOARD.as_bytes());
        terminal.process(term::RESTORE.as_bytes());
        assert_eq!(terminal.screen().cursor_position(), (2, 6));
        let overlay = json!({
            "version":1, "altScreen":true, "lines":[{}],
            "primary":{"lines":[{}]},
        });
        attach_grid(&mut terminal, overlay.to_string().as_bytes());
        let mut board = Vec::new();
        term::return_to_board(&mut board, Some(5)).unwrap();
        terminal.process(&board);
        terminal.process(term::RESTORE.as_bytes());
        assert_eq!(terminal.screen().cursor_position(), (4, 0));
        assert!(!terminal.screen().contents().contains("ctrl+q"));
        terminal.process(b"\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6");
        assert_eq!(terminal.screen().contents(), "2\n3\n4\n5\n6");
    }

    #[test]
    fn live_output_respects_a_reattached_workers_prompt_region() {
        let mut terminal = vt100::Parser::new(4.try_into().unwrap(), 32.try_into().unwrap(), 100);
        let snap = json!({
            "version":1, "cols":32, "rows":3, "scrollRegion":[1,2], "cursorY":1,
            "lines": (["B1","B2","prompt"].map(|text| json!({"runs":[{"width":6,"text":text}]}))),
        });
        attach_grid(&mut terminal, snap.to_string().as_bytes());
        let mut footer = String::new();
        repaint(&mut footer, "bravo", (32, 4), true, None, None);
        terminal.process(footer.as_bytes());
        terminal.process(b"\r\nB3");
        assert!(terminal.screen().contents().starts_with("B2\nB3\nprompt"));
        terminal.screen_mut().set_scrollback(1);
        assert_eq!(terminal.screen().contents(), "B1\nB2\nB3\nprompt");
        assert_eq!(scroll_region(&snap, (32, 5)), None);
    }

    #[test]
    fn scrollback_is_text_even_when_supplied_by_a_linked_owner() {
        let snap = json!({"version":1, "lines":[], "scrollback":["\x1b]52;c;test\x07\u{202e}ok"]});
        let mut out = String::new();
        render_snapshot(
            snap.to_string().as_bytes(),
            (80, 24),
            "name\x1b[3J",
            true,
            None,
            &mut out,
        )
        .unwrap();
        assert!(!out.contains("\x1b]52;") && !out.contains('\u{202e}') && !out.contains("\x1b[3J"));
        assert!(out.contains("ok"));
    }

    #[test]
    fn expired_escape_cannot_hide_the_next_detach() {
        let mut keys = AttachKeys::default();
        assert_eq!(keys.feed(b"\x1b"), (vec![], None));
        let mut sent = Vec::new();
        keys.flush_pending(&mut sent, None);
        assert_eq!(sent, b"\x1b");
        assert_eq!(
            keys.feed(b"Prompt\x11"),
            (b"Prompt".to_vec(), Some(Exit::Board))
        );
    }

    #[test]
    fn linked_attach_forwards_cycle_keys_to_its_worker() {
        let mut keys = AttachKeys {
            no_cycle: true,
            ..AttachKeys::default()
        };
        for input in [b"\x0e".as_slice(), b"\x10", b"\x1b[110;5u", b"\x1b[112;5u"] {
            assert_eq!(keys.feed(input), (input.to_vec(), None));
        }
        assert_eq!(keys.feed(b"\x11"), (vec![], Some(Exit::Board)));
    }

    #[test]
    fn attachment_controls_survive_chunking_and_preserve_worker_input() {
        for (key, exit) in [
            (b'n', Exit::Next),
            (b'p', Exit::Previous),
            (b'q', Exit::Board),
        ] {
            let mut filter = AttachKeys::default();
            assert_eq!(filter.feed(b"before\x1b[20"), (b"before".to_vec(), None));
            let pasted = [b"0~".as_slice(), &[key & 31], b"\x1b[110;5u\x1b[20"].concat();
            let (out, command) = filter.feed(&pasted);
            assert_eq!(command, None);
            assert_eq!(out, [PASTE_START, &[key & 31], b"\x1b[110;5u"].concat());
            assert_eq!(filter.feed(b"1~"), (PASTE_END.to_vec(), None));
            for sequence in [
                b"\x1b[112;6u".as_slice(),
                b"\x1b[110;5:3u",
                b"\x1b]title\x0e\x1b[113;5u\x07",
                b"\x1bPdata\x10\x1b\\",
            ] {
                assert_eq!(filter.feed(sequence), (sequence.to_vec(), None));
            }
            for byte in format!("\x1b[{};5:1", key).bytes() {
                assert_eq!(filter.feed(&[byte]), (Vec::new(), None));
            }
            assert_eq!(filter.feed(b"uignored"), (Vec::new(), Some(exit)));
            assert_eq!(
                filter.feed(&[b'a', key & 31, b'b']),
                (vec![b'a'], Some(exit))
            );
        }
    }
}
