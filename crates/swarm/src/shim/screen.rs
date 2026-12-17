use serde_json::{Value, json};
use std::io;
use vt100::{Cell, Color, MouseProtocolEncoding, MouseProtocolMode, Screen};

pub(super) fn terminal(screen: &Screen) -> Value {
    let (rows, cols) = screen.size();
    let lines: Vec<_> = (0..rows.get())
        .map(|row| {
            let mut text = String::with_capacity(cols.get().into());
            for (_, cell) in cells(screen, row, cols.get()) {
                append_text(&mut text, cell);
            }
            Value::String(text)
        })
        .collect();
    let mut terminal = json!({"cols": cols.get(), "rows": rows.get()});
    terminal["lines"] = Value::Array(lines);
    terminal
}

pub(super) fn snapshot(
    screen: &Screen,
    mouse: &crate::terminal_mouse::Tracker,
) -> io::Result<Vec<u8>> {
    // Inspect history and the underlying primary grid without changing the live parser.
    let mut copy = vt100::Parser::default();
    *copy.screen_mut() = screen.clone();
    let mut snapshot = grid(&mut copy);
    if screen.alternate_screen() {
        copy.process(b"\x1b[?47l");
        snapshot["primary"] = grid(&mut copy);
    }
    let mut input_modes = input_modes(screen);
    mouse.extend_input_modes(&mut input_modes);
    snapshot["inputModes"] = input_modes;
    snapshot["mouse"] = mouse.snapshot();
    Ok(serde_json::to_vec(&snapshot)?)
}

fn grid(copy: &mut vt100::Parser) -> Value {
    let screen = copy.screen_mut();
    let (rows, cols) = screen.size();
    let (cursor_y, cursor_x) = screen.cursor_position();
    let lines: Vec<_> = (0..rows.get())
        .map(|row| {
            let mut runs = Vec::new();
            let mut text = String::new();
            let mut width = 0;
            let mut style = Style::default();
            for (col, cell) in cells(screen, row, cols.get()) {
                let next = Style::from(cell);
                if width != 0 && style != next {
                    runs.push(style.run(&text, width));
                    text.clear();
                    width = 0;
                }
                style = next;
                append_text(&mut text, cell);
                width += if cell.is_wide() && col + 1 < cols.get() {
                    2
                } else {
                    1
                };
            }
            if width != 0 {
                runs.push(style.run(&text, width));
            }
            let mut line = json!({});
            line["runs"] = Value::Array(runs);
            line
        })
        .collect();
    let mut snapshot = json!({
        "version": 1, "cols": cols.get(), "rows": rows.get(),
        "altScreen": screen.alternate_screen(), "cursorX": cursor_x,
        "cursorY": cursor_y, "cursorVisible": !screen.hide_cursor(), "lines": null,
    });
    snapshot["lines"] = Value::Array(lines);
    if !screen.alternate_screen() {
        let mut remaining = screen.scrollback_len();
        let mut history = Vec::with_capacity(remaining);
        while remaining > 0 {
            screen.set_scrollback(remaining);
            // A row saved before a resize can be wider than the current grid.
            for row in screen.rows(0, u16::MAX).take(remaining) {
                history.push(Value::String(row.chars().map(sanitize).collect()));
            }
            remaining = remaining.saturating_sub(usize::from(rows.get()));
        }
        snapshot["scrollback"] = Value::Array(history);
    }
    // vt100 has no margin getter. In origin mode, cursor movement clamps to the scroll region.
    copy.process(b"\x1b[?6h");
    let top = copy.screen().cursor_position().0 + 1;
    copy.process(b"\x1b[65535;1H");
    let bottom = copy.screen().cursor_position().0 + 1;
    if (top, bottom) != (1, rows.get()) {
        snapshot["scrollRegion"] = json!([top, bottom]);
    }
    snapshot
}

fn input_modes(screen: &Screen) -> Value {
    let tracking = match screen.mouse_protocol_mode() {
        MouseProtocolMode::None => 0,
        MouseProtocolMode::Press => 9,
        MouseProtocolMode::PressRelease => 1000,
        MouseProtocolMode::ButtonMotion => 1002,
        MouseProtocolMode::AnyMotion => 1003,
    };
    let encoding = match screen.mouse_protocol_encoding() {
        MouseProtocolEncoding::Default => 0,
        MouseProtocolEncoding::Utf8 => 1005,
        MouseProtocolEncoding::Sgr => 1006,
    };
    json!({"known":true, "tracking":tracking, "encoding":encoding,
           "paste":screen.bracketed_paste(), "cursorKeys":screen.application_cursor()})
}

fn cells(screen: &Screen, row: u16, cols: u16) -> impl Iterator<Item = (u16, &Cell)> {
    (0..cols).filter_map(move |col| {
        screen
            .cell(row, col)
            .filter(|cell| !cell.is_wide_continuation())
            .map(|cell| (col, cell))
    })
}

fn append_text(text: &mut String, cell: &Cell) {
    if cell.contents().is_empty() {
        text.push(' ');
    } else {
        text.extend(cell.contents().chars().map(sanitize));
    }
}

fn sanitize(ch: char) -> char {
    // Match the protected renderer's treatment of terminal control and bidi marks.
    if ch.is_control()
        || matches!(ch,
            '\u{00a0}' | '\u{00ad}' | '\u{061c}' | '\u{180e}' | '\u{2000}'..='\u{200f}'
            | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{206f}' | '\u{3000}' | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}' | '\u{e0001}'..='\u{e007f}')
    {
        ' '
    } else {
        ch
    }
}

#[derive(Default, PartialEq, Eq)]
struct Style {
    fg: Color,
    bg: Color,
    bold: bool,
    faint: bool,
    italic: bool,
    underline: bool,
    reverse: bool,
}

impl From<&Cell> for Style {
    fn from(cell: &Cell) -> Self {
        Self {
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            faint: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            reverse: cell.inverse(),
        }
    }
}

impl Style {
    fn run(&self, text: &str, width: u16) -> Value {
        let mut run = json!({"text": text, "width": width});
        for (key, enabled) in [
            ("bold", self.bold),
            ("faint", self.faint),
            ("italic", self.italic),
            ("underline", self.underline),
            ("reverse", self.reverse),
        ] {
            if enabled {
                run[key] = json!(true);
            }
        }
        for (key, color) in [("fg", self.fg), ("bg", self.bg)] {
            if let Some((r, g, b)) = rgb(color) {
                run[key] = json!(format!("#{r:02x}{g:02x}{b:02x}"));
            }
        }
        run
    }
}

fn rgb(color: Color) -> Option<(u8, u8, u8)> {
    let palette = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    match color {
        Color::Default => None,
        Color::Rgb(r, g, b) => Some((r, g, b)),
        Color::Idx(index @ 0..=15) => Some(palette[index as usize]),
        Color::Idx(index @ 16..=231) => {
            let color = index - 16;
            let level = |val| if val == 0 { 0 } else { 55 + 40 * val };
            Some((level(color / 36), level(color / 6 % 6), level(color % 6)))
        }
        Color::Idx(index) => {
            let grey = 8 + 10 * (index - 232);
            Some((grey, grey, grey))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_scrollback_includes_top_region_scroll_without_moving_the_live_grid() {
        let mut parser = vt100::Parser::new(3.try_into().unwrap(), 12.try_into().unwrap(), 4);
        parser.process(b"\x1b[3;1Hprompt\x1b[1;2r\x1b[H");
        parser.process(
            "old\r\n年e\u{301}\r\n\x1b]52;c;c2VjcmV0\x07A\u{202e}B\r\n3\r\n4\r\n5\r\n6".as_bytes(),
        );
        let before = terminal(parser.screen());
        let read = |p: &vt100::Parser| -> Value {
            serde_json::from_slice(&snapshot(p.screen(), &Default::default()).unwrap()).unwrap()
        };
        assert_eq!(read(&parser)["scrollRegion"], json!([1, 2]));
        assert_eq!(
            read(&parser)["scrollback"],
            json!(["年e\u{301}", "A B", "3", "4"])
        );
        assert_eq!(parser.screen().scrollback(), 0);
        assert_eq!(terminal(parser.screen()), before);
        assert!(before["lines"][2].as_str().unwrap().starts_with("prompt"));
        parser.process(b"\x1b[?1049htranscript");
        let overlay = read(&parser);
        assert_eq!(overlay["altScreen"], true);
        assert!(overlay["scrollRegion"].is_null());
        assert_eq!(overlay["primary"]["scrollRegion"], json!([1, 2]));
        assert_eq!(overlay["primary"]["scrollback"][3], "4");
        assert_eq!(
            overlay["primary"]["lines"][0]["runs"][0]["text"],
            "5           "
        );
        assert!(parser.screen().alternate_screen());
        parser.process(b"\x1b[?1049l");
        parser.process(b"\x1b[3J\x1b[2;3r");
        let cleared = read(&parser);
        assert_eq!(cleared["scrollback"], json!([]));
        assert_eq!(cleared["scrollRegion"], json!([2, 3]));
    }

    #[test]
    fn styled_rows_preserve_plain_snapshot_text() {
        let mut parser = vt100::Parser::new(2.try_into().unwrap(), 6.try_into().unwrap(), 0);
        parser.process("A\x1b[1m年\x1b[0mB\r\ne\u{301}\u{202e}X".as_bytes());
        let screen = parser.screen();
        let snap: Value =
            serde_json::from_slice(&snapshot(screen, &Default::default()).unwrap()).unwrap();
        assert_eq!(
            snap["lines"][0]["runs"],
            json!([
                {"text":"A","width":1},
                {"text":"年","width":2,"bold":true},
                {"text":"B  ","width":3}
            ])
        );
        assert_eq!(
            snap["lines"][1]["runs"][0]["text"],
            terminal(screen)["lines"][1]
        );
        assert_eq!(snap["lines"][1]["runs"][0]["text"], "e\u{301} X    ");
    }

    #[test]
    fn split_input_and_sanitized_snapshot() {
        let mut parser = vt100::Parser::new(3.try_into().unwrap(), 8.try_into().unwrap(), 0);
        parser.process(b"\x1b[");
        parser.process("31m年X\u{202e}\x1b[0m".as_bytes());
        let screen = parser.screen();
        let modes = crate::terminal_mouse::Tracker::default();
        let snap: Value = serde_json::from_slice(&snapshot(screen, &modes).unwrap()).unwrap();
        assert_eq!(snap["lines"][0]["runs"][0]["width"], 3);
        assert_eq!(snap["lines"][0]["runs"][0]["fg"], "#800000");
        assert_eq!(snap["lines"][0]["runs"][0]["text"], "年X ");
        assert_eq!(
            "a\u{202e}b\x1b".chars().map(sanitize).collect::<String>(),
            "a b "
        );
        assert_eq!(
            terminal(screen)["lines"],
            json!(["年X      ", "        ", "        "])
        );
    }
}
