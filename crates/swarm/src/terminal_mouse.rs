//! Tracks worker terminal controls and keeps live scrolling inside the attached PTY.
use serde_json::{Value, json};
use std::io;

pub(crate) const TRACKING: [u16; 5] = [9, 1000, 1001, 1002, 1003];
pub(crate) const ENCODING: [u16; 4] = [1005, 1006, 1015, 1016];

#[derive(Default)]
pub(crate) struct Modes {
    pub(crate) known: bool,
    pub(crate) tracking: u16,
    pub(crate) encoding: u16,
    observed_encoding: u16,
    focus: Option<bool>,
    alt_scroll: Option<bool>,
}

#[derive(Default)]
enum Output {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    String {
        osc: bool,
        escaped: bool,
        utf8: u8,
    },
    Utf8(u8),
}

#[derive(Default)]
pub(crate) struct Change {
    pub(crate) modes: bool,
    pub(crate) encoding: bool,
    pub(crate) damage: bool,
    pub(crate) query: bool,
    pub(crate) report: Option<(u16, u8)>,
}

#[derive(Default)]
pub(crate) struct Tracker {
    pub(crate) modes: Modes,
    pub(crate) viewport: Option<(u16, u16)>,
    state: Output,
    pending: Vec<u8>,
    control_start: usize,
    cursor_saved: bool,
    synchronized: bool,
    columns_left: u16,
    may_wrap: bool,
}

impl Tracker {
    pub(crate) fn new(modes: Modes) -> Self {
        Self {
            modes,
            ..Self::default()
        }
    }

    pub(crate) fn snapshot(&self) -> Value {
        json!({"known": self.modes.known && self.ground(),
               "tracking": self.modes.tracking, "encoding": self.modes.encoding})
    }

    fn ground(&self) -> bool {
        matches!(self.state, Output::Ground)
    }

    pub(crate) fn can_paint(&self) -> bool {
        // A footer uses DECSC/DECRC, which replaces a saved cursor and cancels delayed wrap.
        self.ground() && !self.cursor_saved && !self.synchronized && !self.may_wrap
    }

    pub(crate) fn extend_input_modes(&self, input_modes: &mut Value) {
        if matches!(self.state, Output::Ground | Output::Utf8(_)) {
            for (key, value) in [
                ("focus", self.modes.focus),
                ("altScroll", self.modes.alt_scroll),
            ] {
                if let Some(value) = value {
                    input_modes[key] = json!(value);
                }
            }
        }
    }

    pub(crate) fn feed(
        &mut self,
        bytes: &[u8],
        mut out: Option<&mut Vec<u8>>,
        mut on_control: impl FnMut(&Modes, Change, Option<&mut Vec<u8>>) -> io::Result<()>,
    ) -> io::Result<()> {
        for &b in bytes {
            if self.ground() {
                match b {
                    b'\r' => {
                        self.columns_left = self.viewport.map_or(0, |(cols, _)| cols);
                        self.may_wrap = false;
                    }
                    b'\n' => self.may_wrap = false,
                    0x20..=0x7e => {
                        self.columns_left = self.columns_left.saturating_sub(1);
                        self.may_wrap = self.columns_left == 0;
                    }
                    b'\t' | 0xa0.. => {
                        self.columns_left = 0;
                        self.may_wrap = true;
                    }
                    _ => {}
                }
                if !matches!(b, 0x1b | 0x80..=0x9f | 0xc2..=0xf4) {
                    if let Some(out) = &mut out {
                        out.push(b);
                    }
                    continue;
                }
            }
            if matches!(b, 0x1b | 0x9b)
                && !matches!(self.state, Output::String { .. })
                && !(b == 0x9b && matches!(self.state, Output::Utf8(_)))
            {
                self.control_start = self.pending.len();
            }
            self.pending.push(b);
            if let Output::String { escaped, utf8, .. } = self.state
                && (escaped && b != b'\\' || utf8 > 0 && b == 0x9c)
            {
                self.modes.forget_input_modes();
                on_control(
                    &self.modes,
                    Change {
                        modes: true,
                        ..Change::default()
                    },
                    out.as_deref_mut(),
                )?;
            }
            self.advance(b);
            if self.pending.len() > 64 * 1024 {
                self.modes.forget_input_modes();
                self.control_start = 0;
                on_control(
                    &self.modes,
                    Change {
                        modes: true,
                        ..Change::default()
                    },
                    out.as_deref_mut(),
                )?;
                if let Some(out) = &mut out {
                    out.append(&mut self.pending);
                } else {
                    self.pending.clear();
                }
            }
            if self.ground() {
                let change = self.observe_control();
                if change.modes || change.damage || change.query {
                    on_control(&self.modes, change, out.as_deref_mut())?;
                }
                if let Some(out) = &mut out {
                    out.append(&mut self.pending);
                } else {
                    self.pending.clear();
                }
                self.control_start = 0;
            }
        }
        Ok(())
    }

    fn advance(&mut self, b: u8) {
        use Output::*;
        self.state = match self.state {
            Utf8(left) if (0x80..=0xbf).contains(&b) => {
                if left == 1 {
                    Ground
                } else {
                    Utf8(left - 1)
                }
            }
            Utf8(_) | Ground => match b {
                0x1b => Escape,
                0x9b => Csi,
                0x90 | 0x98 | 0x9d..=0x9f => String {
                    osc: b == 0x9d,
                    escaped: false,
                    utf8: 0,
                },
                0xc2..=0xdf => Utf8(1),
                0xe0..=0xef => Utf8(2),
                0xf0..=0xf4 => Utf8(3),
                _ => Ground,
            },
            _ if matches!(b, 0x18 | 0x1a) => Ground,
            String { osc, escaped, utf8 } => {
                if utf8 > 0 && (0x80..=0xbf).contains(&b) {
                    String {
                        osc,
                        escaped: false,
                        utf8: utf8 - 1,
                    }
                } else if b == 0x9c || osc && b == 7 || escaped && b == b'\\' {
                    Ground
                } else {
                    String {
                        osc,
                        escaped: b == 0x1b,
                        utf8: utf8_continuations(b),
                    }
                }
            }
            _ if b == 0x1b => Escape,
            _ if b == 0x9b => Csi,
            Escape => match b {
                b'[' => Csi,
                b']' | b'P' | b'X' | b'^' | b'_' => String {
                    osc: b == b']',
                    escaped: false,
                    utf8: 0,
                },
                0x20..=0x2f => EscapeIntermediate,
                _ => Ground,
            },
            EscapeIntermediate if b >= 0x30 => Ground,
            Csi if (0x40..=0x7e).contains(&b) => Ground,
            _ => std::mem::take(&mut self.state),
        };
    }

    fn observe_control(&mut self) -> Change {
        // Only count plain ASCII from a known left edge. A control can move the cursor.
        self.columns_left = 0;
        let mut change = Change::default();
        let mut new_screen = false;
        // An ESC cancelling an earlier partial CSI starts a fresh control.
        let bytes = &self.pending[self.control_start..];
        if matches!(bytes, b"\x1b7" | b"\x1b[s" | b"\x9bs") {
            self.cursor_saved = true;
        } else if matches!(bytes, b"\x1b8" | b"\x1b[u" | b"\x9bu") {
            self.cursor_saved = false;
            self.may_wrap = false;
        } else if bytes == b"\x1bc" {
            self.cursor_saved = false;
            self.synchronized = false;
            self.may_wrap = false;
            new_screen = true;
            self.modes = Modes {
                known: true,
                ..Modes::default()
            };
            change = Change {
                modes: true,
                encoding: true,
                damage: true,
                ..Change::default()
            };
        } else if let Some(csi) = bytes
            .strip_prefix(b"\x1b[")
            .or_else(|| bytes.strip_prefix(b"\x9b"))
        {
            let Some((&final_byte, body)) = csi.split_last() else {
                return change;
            };
            if final_byte == b'p' && body == b"!" {
                self.modes.known = false;
                change.modes = true;
                return change;
            }
            if matches!(final_byte, b'A'..=b'H' | b'd' | b'f' | b'r')
                && body.iter().all(|b| b.is_ascii_digit() || *b == b';')
            {
                self.may_wrap = false;
                // Bound DECSTBM before the very next byte can scroll into the footer.
                if final_byte == b'r'
                    && let Some((_, limit)) = self.viewport
                {
                    let mut params = body.split(|b| *b == b';');
                    let top = params.next().and_then(decimal).unwrap_or(1).max(1);
                    let bottom = params.next().and_then(decimal).unwrap_or(0);
                    if (bottom == 0 || bottom > limit) && params.next().is_none() {
                        self.pending.truncate(self.control_start);
                        self.pending
                            .extend_from_slice(format!("\x1b[{top};{limit}r").as_bytes());
                    }
                    return change;
                }
            }
            if final_byte == b'J' && matches!(body, b"" | b"0" | b"2") {
                change.damage = true;
            }
            if let Some(params) = body.strip_prefix(b"?") {
                if params
                    .split(|byte| *byte == b';')
                    .any(|p| matches!(p, b"47" | b"1047" | b"1049"))
                    && matches!(final_byte, b'h' | b'l')
                {
                    change.damage = true;
                    new_screen = final_byte == b'h';
                }
                let query = final_byte == b's' || (final_byte == b'p' && params.ends_with(b"$"));
                let mutates = matches!(final_byte, b'h' | b'l' | b'r');
                let params = if final_byte == b'p' {
                    params.strip_suffix(b"$").unwrap_or(params)
                } else {
                    params
                };
                if mutates
                    && (params.len() > 256
                        || params.split(|byte| *byte == b';').count() > 32
                        || params
                            .split(|byte| *byte == b';')
                            .any(|p| p.len() > 5 || !p.is_empty() && decimal(p).is_none())
                        || final_byte == b'r' && params.is_empty())
                {
                    self.modes.forget_input_modes();
                    change.modes = true;
                    return change;
                }
                let old_encoding = self.modes.encoding;
                if final_byte == b'p'
                    && query
                    && let Some(mode) = params.split(|byte| *byte == b';').next().and_then(decimal)
                {
                    change.report = self.modes.report(mode).map(|status| (mode, status));
                }
                let mut changed = false;
                for parameter in params.split(|byte| *byte == b';') {
                    let Some(mode) = decimal(parameter) else {
                        continue;
                    };
                    if mode == 2026 && matches!(final_byte, b'h' | b'l') {
                        self.synchronized = final_byte == b'h';
                    }
                    if let Some(flag) = match mode {
                        1004 => Some(&mut self.modes.focus),
                        1007 => Some(&mut self.modes.alt_scroll),
                        _ => None,
                    } {
                        match final_byte {
                            b'h' => *flag = Some(true),
                            b'l' => *flag = Some(false),
                            b'r' => *flag = None, // We do not track XTerm's saved mode slots.
                            _ => {}
                        }
                        continue;
                    }
                    let mask = mode_bit_from_number(mode, TRACKING);
                    let (bits, bit) = if mask > 0 {
                        (&mut self.modes.tracking, mask)
                    } else {
                        (
                            &mut self.modes.encoding,
                            mode_bit_from_number(mode, ENCODING),
                        )
                    };
                    if bit == 0 {
                        continue;
                    }
                    change.query |= query;
                    if mask == 0 && matches!(final_byte, b'h' | b'l') {
                        self.modes.observed_encoding |= bit;
                    }
                    match final_byte {
                        b'h' => *bits |= bit,
                        b'l' => *bits &= !bit,
                        b'r' => self.modes.known = false,
                        _ => continue,
                    }
                    changed = true;
                    self.modes.known &= !self.modes.ambiguous();
                }
                change.modes = changed;
                change.encoding = old_encoding != self.modes.encoding;
            }
        }
        if new_screen && let Some((_, limit)) = self.viewport {
            self.pending
                .extend_from_slice(format!("\x1b7\x1b[1;{limit}r\x1b8").as_bytes());
        }
        change
    }
}
impl Modes {
    fn forget_input_modes(&mut self) {
        self.known = false;
        self.focus = None;
        self.alt_scroll = None;
    }

    pub(crate) fn from_snapshot(value: &Value) -> Self {
        let mouse = &value["mouse"];
        let modes = &value["inputModes"];
        if !mouse.is_null() {
            Self {
                known: mouse["known"] == true,
                tracking: mask(&mouse["tracking"], TRACKING.len()),
                encoding: mask(&mouse["encoding"], ENCODING.len()),
                ..Self::default()
            }
        } else {
            Self {
                known: modes["known"] == true,
                tracking: mode_bit(&modes["tracking"], TRACKING),
                encoding: mode_bit(&modes["encoding"], ENCODING),
                ..Self::default()
            }
        }
    }

    fn report(&self, mode: u16) -> Option<u8> {
        let tracking = mode_bit_from_number(mode, TRACKING);
        let encoding = mode_bit_from_number(mode, ENCODING);
        if tracking > 0 {
            return Some(if self.tracking & tracking != 0 { 1 } else { 2 });
        }
        if encoding > 0 {
            return Some(if self.encoding & encoding != 0 {
                1
            } else if mode == 1006 || self.observed_encoding & encoding != 0 {
                2
            } else {
                0
            });
        }
        None
    }

    pub(crate) fn at_reset() -> Self {
        Self {
            known: true,
            ..Self::default()
        }
    }

    pub(crate) fn ambiguous(&self) -> bool {
        self.tracking.count_ones() > 1 || self.encoding.count_ones() > 1
    }

    pub(crate) fn supported(&self) -> Option<u16> {
        if !self.known {
            return None;
        }
        match (self.tracking, self.encoding) {
            (0, 0 | 2) => Some(0),
            (2, 2) => Some(1000),
            (8, 2) => Some(1002),
            (16, 2) => Some(1003),
            _ => None,
        }
    }
}

fn mask(value: &Value, width: usize) -> u16 {
    match value.as_u64() {
        Some(bits) if bits < 1 << width => bits as u16,
        _ => u16::MAX,
    }
}

fn mode_bit<const N: usize>(value: &Value, modes: [u16; N]) -> u16 {
    match value.as_u64() {
        None if value.is_null() => 0,
        Some(0) => 0,
        Some(value) if value <= u16::MAX as u64 => {
            let bit = modes.iter().position(|mode| u64::from(*mode) == value);
            bit.map_or(u16::MAX, |i| 1 << i)
        }
        _ => u16::MAX,
    }
}

fn mode_bit_from_number<const N: usize>(value: u16, modes: [u16; N]) -> u16 {
    modes
        .iter()
        .position(|mode| *mode == value)
        .map_or(0, |i| 1 << i)
}

pub(crate) fn decimal(text: &[u8]) -> Option<u16> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

pub(crate) fn utf8_continuations(b: u8) -> u8 {
    match b {
        0xc2..=0xdf => 1,
        0xe0..=0xef => 2,
        0xf0..=0xf4 => 3,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_split_focus_and_alternate_scroll_controls() {
        let mut tracker = Tracker::new(Modes::at_reset());
        let original_mouse = tracker.snapshot();
        let snapshot = |tracker: &Tracker| {
            let mut input_modes = json!({"known":true,"paste":true,"cursorKeys":true});
            tracker.extend_input_modes(&mut input_modes);
            input_modes
        };

        tracker.feed(b"\x1b[?100", None, |_, _, _| Ok(())).unwrap();
        assert!(snapshot(&tracker)["focus"].is_null());
        tracker.feed(b"4;1007h", None, |_, _, _| Ok(())).unwrap();
        assert_eq!(
            snapshot(&tracker),
            json!({"known":true,"paste":true,"cursorKeys":true,"focus":true,"altScroll":true})
        );

        tracker
            .feed(b"\x1b[?1004;1007l", None, |_, _, _| Ok(()))
            .unwrap();
        assert_eq!(snapshot(&tracker)["focus"], false);
        assert_eq!(snapshot(&tracker)["altScroll"], false);
        tracker
            .feed(b"\x1b[?1004r", None, |_, _, _| Ok(()))
            .unwrap();
        assert!(snapshot(&tracker)["focus"].is_null());
        assert_eq!(snapshot(&tracker)["altScroll"], false);
        tracker.feed(b"\x1bc", None, |_, _, _| Ok(())).unwrap();
        assert!(snapshot(&tracker)["altScroll"].is_null());
        assert_eq!(tracker.snapshot(), original_mouse);
    }

    #[test]
    fn tracks_split_modes_without_treating_string_payloads_as_controls() {
        let mut tracker = Tracker::new(Modes {
            known: true,
            ..Modes::default()
        });
        for chunk in [
            b"plain\x1b[?100".as_slice(),
            b"0;1006h\x1b]2;utf\xe2\x98",
            b"\x83[?1016h\x07",
        ] {
            tracker.feed(chunk, None, |_, _, _| Ok(())).unwrap();
        }
        assert_eq!(tracker.modes.supported(), Some(1000));
        tracker
            .feed(b"\x1b[?1002h", None, |_, _, _| Ok(()))
            .unwrap();
        assert_eq!(tracker.modes.supported(), None);
        assert!(tracker.modes.ambiguous());
        tracker.feed(b"\x1b[?1016", None, |_, _, _| Ok(())).unwrap();
        assert_eq!(tracker.snapshot()["known"], false);
        tracker.feed(b"h", None, |_, _, _| Ok(())).unwrap();
        assert_eq!(tracker.snapshot()["encoding"], 10);
    }

    #[test]
    fn projects_pinned_mouse_mode_report_values_without_emitting_queries_itself() {
        let mut tracker = Tracker::new(Modes::at_reset());
        let mut reports = Vec::new();
        tracker
            .feed(
                b"\x1b[?1002$p\x1b[?1000h\x1b[?1000$p\x1b[?1016$p\x1b[?1016l\x1b[?1016$p",
                None,
                |_, change, _| {
                    if let Some(report) = change.report {
                        reports.push(report);
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(reports, [(1002, 2), (1000, 1), (1016, 0), (1016, 2)]);
    }

    #[test]
    fn rejected_mode_is_never_emitted_even_after_cancelling_partial_control() {
        let mut tracker = Tracker::new(Modes {
            known: true,
            ..Modes::default()
        });
        let mut out = Vec::new();
        tracker
            .feed(b"worker\x1b[12", Some(&mut out), |_, _, _| Ok(()))
            .unwrap();
        assert_eq!(out, b"worker");
        assert!(
            tracker
                .feed(b"\x1b[?10\x0816h", Some(&mut out), |modes, _, _| {
                    assert!(!modes.known);
                    Err(io::Error::other("conflicting encoding"))
                })
                .is_err()
        );
        assert_eq!(out, b"worker");
    }
}
