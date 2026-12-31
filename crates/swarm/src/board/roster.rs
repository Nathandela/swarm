use super::{
    Board, Modal, field,
    launch::{ACCENT, DIM, PLAIN, TITLE, block_cursor},
    name,
    navigation::{GROUPS, ORDERS, Row, truncation},
    session_form::{CONFIRM_HINT, RENAME_HINT, TAG_HINT},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use unicode_width::UnicodeWidthStr;

pub(super) const BOLD: &str = "\x1b[0;1m";
const ERROR: &str = "\x1b[0;38;5;173m";
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

struct Columns {
    name: u16,
    cwd: u16,
    summary: u16,
}

fn columns(width: u16) -> Columns {
    let width = if width == 0 { 120 } else { width };
    let available = width.saturating_sub(36);
    let (mut name, mut cwd) = (20, 24);
    if available >= 84 {
        let extra = available - 84;
        let grow_name = ((u32::from(extra) * 55 + 50) / 100).min(34) as u16;
        let grow_cwd = (extra - grow_name).min(34);
        return Columns {
            name: name + grow_name,
            cwd: cwd + grow_cwd,
            summary: 40 + extra - grow_name - grow_cwd,
        };
    }
    if available >= 56 {
        return Columns {
            name,
            cwd,
            summary: available - 44,
        };
    }
    let mut deficit = 56 - available;
    while deficit > 0 && (name > 8 || cwd > 10) {
        if name > 8 {
            name -= 1;
            deficit -= 1;
        }
        if deficit > 0 && cwd > 10 {
            cwd -= 1;
            deficit -= 1;
        }
    }
    Columns {
        name,
        cwd,
        summary: 12_u16.saturating_sub(deficit),
    }
}

pub(super) fn compact(width: u16) -> bool {
    let c = columns(width);
    c.name < 16 || c.cwd < 12 || c.summary < 12
}

fn group_style(group: &str, bold: bool) -> &'static str {
    match (group, bold) {
        ("needs_input", false) => ACCENT,
        ("needs_input", true) => TITLE,
        ("working", false) => "\x1b[0;38;5;79m",
        ("working", true) => "\x1b[0;1;38;5;79m",
        ("ready_for_review", false) => "\x1b[0;38;5;114m",
        ("ready_for_review", true) => "\x1b[0;1;38;5;114m",
        (_, false) => DIM,
        (_, true) => "\x1b[0;1;38;5;60m",
    }
}

fn counts<'a>(rows: impl Iterator<Item = &'a Value>) -> (usize, usize) {
    rows.fold((0, 0), |(input, review), row| {
        let group = field(row, "group");
        (
            input + usize::from(group == "needs_input"),
            review + usize::from(group == "ready_for_review"),
        )
    })
}

pub(super) fn status(row: &Value, compact: bool) -> &str {
    match field(row, "group") {
        "needs_input" => match field(&row["status"], "Interaction") {
            "permission" => "approval",
            "prompt" => "question",
            "error" => "error",
            _ if compact => "input",
            _ => "needs input",
        },
        "working" => "working",
        "ready_for_review" if compact => "review",
        "ready_for_review" => "ready for review",
        _ if compact => "ended",
        _ => "completed",
    }
}

fn pad(text: &str, width: u16) -> String {
    format!(
        "{text}{}",
        " ".repeat(usize::from(width).saturating_sub(text.width()))
    )
}

fn elapsed(row: &Value) -> String {
    let parsed = ["group_entered_at", "last_activity"]
        .iter()
        .find_map(|key| field(row, key).parse::<jiff::Timestamp>().ok())
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let seconds =
        (jiff::Timestamp::now().as_nanosecond() - parsed.as_nanosecond()).max(0) / 1_000_000_000;
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h", seconds / 3600),
        _ => format!("{}d", (seconds / 86400).min(9999)),
    }
}

pub(super) fn fixed_icon(row: &Value) -> Option<&'static str> {
    if field(row, "role") == "manager" {
        Some("◈")
    } else if super::scheduled_review(row) {
        Some("◆")
    } else {
        match field(row, "group") {
            "needs_input" => Some("●"),
            "working" => None,
            "ready_for_review" => Some("✓"),
            _ => Some("─"),
        }
    }
}

fn profile_badge(row: &Value, width: u16) -> String {
    let profile = field(row, "profile");
    if profile.is_empty() || profile == crate::launch_profiles::DEFAULT || width < 4 {
        return String::new();
    }
    format!(
        "[{}] ",
        truncation(profile, width.saturating_sub(3).min(16))
    )
}

fn session(
    board: &Board,
    parents: &Parents,
    row: &Value,
    selected: bool,
    cols: u16,
    y: u16,
) -> Vec<(&'static str, String)> {
    let group = field(row, "group");
    let style = group_style(group, false);
    let id = field(row, "id");
    let edit = match &board.modal {
        Some(Modal::Edit {
            id: target,
            tag,
            draft,
            ..
        }) if id == target => Some((*tag, draft)),
        _ => None,
    };
    let confirm = match &board.modal {
        Some(Modal::Confirm {
            id: target,
            running,
            ..
        }) if id == target => Some(*running),
        _ => None,
    };
    let prefix: (&str, String) = if let Some(running) = confirm {
        let prompt = if running { "kill? y/n" } else { "delete? y/n" };
        let minimum = if compact(cols) {
            prompt.width() + 12
        } else {
            prompt.width() + 1 + 2 + 9 + 17 + 6
        };
        (
            ERROR,
            if usize::from(cols) < minimum {
                "?".into()
            } else {
                prompt.into()
            },
        )
    } else if selected {
        (ACCENT, "▌".into())
    } else {
        (PLAIN, " ".into())
    };
    let prefix_width = prefix.1.width() as u16 + 1;
    let icon = fixed_icon(row).unwrap_or(SPINNER[board.spinner]);
    let mut label = name(row).to_owned();
    if compact(cols) && field(row, "role") == "manager" {
        label = format!("[manager] {label}");
    }
    let mut spans = vec![
        prefix,
        (PLAIN, " ".into()),
        (style, icon.into()),
        (PLAIN, " ".into()),
    ];
    if compact(cols) {
        let (state, name_width) = compact_layout(row, cols, prefix_width);
        let badge = profile_badge(row, name_width.saturating_sub(5));
        let profile_badge_width = badge.width() as u16;
        let original = badge + &truncation(&label, name_width.saturating_sub(profile_badge_width));
        let label = edit.map_or_else(
            || original.clone(),
            |(tag, draft)| editor_label(draft, tag, name_width),
        );
        let padding = usize::from(name_width).saturating_sub(label.width());
        let mut leading = 0;
        let trailing = if edit.is_some_and(|(tag, _)| tag) {
            // Erase the glyphs replaced by the shorter tag editor.
            leading = (original.width() + 1)
                .saturating_sub(label.width())
                .min(padding);
            0
        } else if edit.is_some() || confirm.is_some() {
            0
        } else {
            let end = usize::from(prefix_width + 2 + name_width);
            terminal_bold_padding(end - padding, end, y)
        };
        spans.extend([
            (BOLD, label + &" ".repeat(leading)),
            (PLAIN, " ".repeat(padding - leading - trailing)),
            (BOLD, " ".repeat(trailing)),
            (PLAIN, " ".into()),
            (style, state),
        ]);
    } else {
        let widths = columns(cols.saturating_sub(prefix_width.saturating_sub(2)));
        let cwd = field(row, "cwd");
        let shortened = std::env::var("HOME").ok().and_then(|home| {
            let suffix = cwd.strip_prefix(&home)?;
            (suffix.is_empty() || suffix.starts_with('/')).then(|| format!("~{suffix}"))
        });
        let cwd = shortened.as_deref().unwrap_or(cwd);
        let clipped = |text, width: u16| pad(&super::clip(text, width.saturating_sub(1)), width);
        let label = match edit {
            Some((_, draft)) => block_cursor(draft, widths.name.saturating_sub(1)),
            None => truncation(&label, widths.name.saturating_sub(1)),
        };
        let padding = " ".repeat(usize::from(widths.name).saturating_sub(label.width()));
        spans.extend([(BOLD, label), (PLAIN, padding)]);
        let summary = summary(parents, row, widths.summary);
        let badge = profile_badge(row, widths.cwd.saturating_sub(6));
        let cwd_width = widths.cwd.saturating_sub(badge.width() as u16);
        spans.push((DIM, clipped(field(row, "agent"), 9)));
        if !badge.is_empty() {
            spans.push((ACCENT, badge));
        }
        spans.extend([
            (DIM, clipped(cwd, cwd_width)),
            (style, pad(status(row, false), 17)),
            (DIM, pad(&elapsed(row), 6) + &summary.0),
        ]);
        if !summary.1.is_empty() {
            spans.push((ACCENT, summary.1));
        }
    }
    spans
}

fn compact_layout(row: &Value, cols: u16, prefix_width: u16) -> (String, u16) {
    let budget = cols.saturating_sub(prefix_width + 2);
    let mut state = status(row, true).to_owned();
    let mut diagnostics = Vec::new();
    if !field(row, "backend_plan_error").is_empty() {
        diagnostics.push("!backend");
    }
    if !field(row, "resume_error").is_empty() {
        diagnostics.push("!resume");
    }
    if row["supervision_pending"] == true {
        diagnostics.push("!supervision");
    }
    if !diagnostics.is_empty() {
        let width = cols
            .saturating_sub(prefix_width + 6 + state.width() as u16)
            .max(1);
        state.push(' ');
        state.push_str(&truncation(&diagnostics.join(" "), width));
    }
    state = truncation(&state, budget.saturating_sub(5));
    let width = budget.saturating_sub(state.width() as u16 + 1);
    (state, width)
}

#[derive(Default)]
struct Parent<'a> {
    name: Option<&'a str>,
    children: usize,
    running: bool,
}

type Parents<'a> = HashMap<(&'a str, &'a str), Parent<'a>>;

fn attempts(row: &Value) -> impl Iterator<Item = (&str, &str)> {
    let endpoint = field(row, "endpoint_id");
    std::iter::once(field(row, "id"))
        .chain(
            row["supersedes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
        .filter_map(|id| id.split_once('/'))
        .filter(move |&(owner, _)| owner == endpoint)
}

fn parents(rows: &[Value]) -> Parents<'_> {
    let mut parents = Parents::new();
    for row in rows {
        let parent = field(row, "spawned_from");
        if !parent.is_empty() {
            parents
                .entry((field(row, "endpoint_id"), parent))
                .or_default()
                .children += 1;
        }
    }
    if parents.is_empty() {
        return parents;
    }
    for row in rows {
        // Earlier attempts carry the label, but only a live exact ID can supervise.
        if let Some(id) = field(row, "id").split_once('/')
            && let Some(parent) = parents.get_mut(&id)
        {
            parent.running |= super::running(row);
        }
        let name = field(row, "name");
        if !name.is_empty() {
            for id in attempts(row) {
                if let Some(parent) = parents.get_mut(&id) {
                    parent.name.get_or_insert(name);
                }
            }
        }
    }
    parents
}

fn supervision_label(parent: Option<&Parent>) -> &'static str {
    if parent.is_some_and(|parent| parent.running) {
        "supervisor pending"
    } else {
        "supervisor gone"
    }
}

pub(super) fn supervision(board: &Board, row: &Value) -> &'static str {
    supervision_label(
        parents(&board.rows).get(&(field(row, "endpoint_id"), field(row, "spawned_from"))),
    )
}

fn summary(parents: &Parents, row: &Value, width: u16) -> (String, String) {
    let mut text = field(row, "summary").to_owned();
    let attempt = field(row, "spawned_from");
    let parent = parents.get(&(field(row, "endpoint_id"), attempt));
    if !attempt.is_empty() {
        let label = parent.and_then(|p| p.name).unwrap_or(attempt);
        text.push_str(&format!(" from {label}"));
    }
    let mut seen = HashSet::new();
    let children: usize = attempts(row)
        .filter_map(|id| parents.get(&id).map(|p| (id, p)))
        .filter(|(id, _)| seen.insert(*id))
        .map(|(_, p)| p.children)
        .sum();
    if children > 0 {
        text.push_str(&format!(" spawned {children}"));
    }
    let mut markers = Vec::new();
    if row["role"] == "manager" {
        markers.push("[manager]".to_owned());
    }
    if row["supervision_pending"] == true {
        markers.push(supervision_label(parent).to_owned());
    }
    if !field(row, "backend_plan_error").is_empty() {
        markers.push("no backend".to_owned());
    }
    if !field(row, "resume_error").is_empty() {
        markers.push(format!("resume: {}", field(row, "resume_error")));
    }
    let marker = if markers.is_empty() {
        String::new()
    } else {
        super::clip(&format!(" {}", markers.join(" ")), width)
    };
    (
        super::clip(&text, width.saturating_sub(marker.width() as u16)),
        marker,
    )
}

pub(super) fn attention_change(previous: &[Value], rows: &[Value]) -> Option<String> {
    if previous.is_empty() {
        return None;
    }
    let mut attention = rows
        .iter()
        .filter(|row| matches!(field(row, "group"), "needs_input" | "ready_for_review"))
        .peekable();
    attention.peek()?;
    let by_id: HashMap<_, _> = previous.iter().map(|old| (field(old, "id"), old)).collect();
    attention
        .filter(|row| {
            by_id.get(field(row, "id")).is_none_or(|old| {
                field(old, "group") != field(row, "group")
                    || status(old, false) != status(row, false)
            })
        })
        .max_by_key(|row| (field(row, "group_entered_at"), field(row, "id")))
        .map(|row| {
            let group = field(row, "group").replace('_', " ");
            let attention = status(row, false);
            if attention == group {
                format!("{} {group}", name(row))
            } else {
                format!("{} {group} ({attention})", name(row))
            }
        })
}

fn terminal_bold_padding(start: usize, end: usize, row: u16) -> usize {
    let spaces = end - start;
    // The reference uses ECH for long runs of blanks. xterm erases the
    // foreground attributes there. A short run, or a short overwrite after
    // advancing to a tab stop, still paints its styled space cells.
    let erase_cost = format!("\x1b[{spaces}X").len() + format!("\x1b[{end};{row}H").len();
    if spaces <= erase_cost {
        return spaces;
    }
    let tabs = end / 8 - start / 8;
    let tail = end % 8;
    let move_cost = format!("\x1b[{spaces}C")
        .len()
        .min(format!("\x1b[{end}G").len());
    if tabs > 0 && tabs + tail < move_cost {
        tail
    } else {
        0
    }
}

fn editor_label(draft: &super::Editor, tag: bool, width: u16) -> String {
    if tag {
        format!("[{}]", block_cursor(draft, width.saturating_sub(2).max(1)))
    } else {
        block_cursor(draft, width.max(1))
    }
}

pub(super) fn edit_label(row: &Value, draft: &super::Editor, tag: bool, cols: u16) -> String {
    if compact(cols) {
        let (_, width) = compact_layout(row, cols, 2);
        editor_label(draft, tag, width)
    } else {
        block_cursor(draft, columns(cols).name.saturating_sub(1))
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Line {
    content: String,
    full_width: bool,
}

#[derive(PartialEq, Eq)]
pub(super) struct Frame {
    geometry: (u16, u16),
    lines: Vec<Line>,
    cursor_edge: bool,
}

fn render_spans(cols: u16, pieces: &[(&str, String)]) -> Line {
    let mut content = String::new();
    let mut remaining = cols;
    for (style, text) in pieces {
        let visible = super::clip(text, remaining);
        content.push_str(style);
        content.push_str(&visible);
        let used = visible.width();
        if used < text.width() {
            remaining = remaining.saturating_sub(used as u16);
            break;
        }
        remaining = remaining.saturating_sub(used as u16);
        if remaining == 0 {
            break;
        }
    }
    content.push_str(PLAIN);
    Line {
        content,
        full_width: remaining == 0 && cols > 0,
    }
}

fn overlay_footer(cols: u16, hint: &str) -> (Line, bool) {
    let hint = super::clip(hint, cols.saturating_sub(2));
    let version = option_env!("SWARM_BUILD_VERSION").unwrap_or("dev");
    let width = hint.width().saturating_add(2);
    let edge_gap = usize::from(cols).saturating_sub(width + version.width());
    let available = cols.saturating_sub(2);
    let display_hint = if hint.width() > usize::from(available) && available > 0 {
        format!("{}…", super::clip(&hint, available - 1))
    } else {
        hint
    };
    let gap = usize::from(available).saturating_sub(display_hint.width() + version.width());
    let mut pieces = vec![(PLAIN, "  ".into()), (DIM, display_hint)];
    if gap >= 3 && !version.is_empty() {
        pieces.extend([(PLAIN, " ".repeat(gap)), (DIM, version.into())]);
    }
    let cursor_edge = width == usize::from(cols) || edge_gap >= 3 && !version.is_empty();
    (render_spans(cols, &pieces), cursor_edge)
}

impl Frame {
    pub(super) fn build(board: &Board, (cols, height): (u16, u16)) -> Self {
        let mut lines = vec![Line::default(); usize::from(height)];
        let set = |lines: &mut [Line], row: u16, line: Line| {
            if let Some(slot) = row
                .checked_sub(1)
                .and_then(|i| lines.get_mut(usize::from(i)))
            {
                *slot = line;
            }
        };

        let (input, review) = counts(board.rows.iter());
        let mut detail = format!("{input} input · {review} review");
        let title = if detail.width() + 8 <= usize::from(cols) {
            "swarm · "
        } else {
            ""
        };
        if cols >= 72 {
            detail += &format!(
                " · group: {} · order: {}",
                GROUPS[board.layout.group], ORDERS[board.layout.order]
            );
        }
        set(
            &mut lines,
            1,
            render_spans(cols, &[(TITLE, title.into()), (DIM, detail)]),
        );
        if board.upgrading {
            for (index, text) in board.upgrade_banner(height).into_iter().enumerate() {
                set(
                    &mut lines,
                    index as u16 + 2,
                    render_spans(cols, &[(PLAIN, "  ".into()), (TITLE, text)]),
                );
            }
        } else if let Some((message, _)) = &board.banner {
            let text = truncation(&format!("● {message}"), cols.saturating_sub(2));
            set(
                &mut lines,
                2,
                render_spans(cols, &[(PLAIN, "  ".into()), (TITLE, text)]),
            );
        }
        let parents = if compact(cols) {
            Parents::new()
        } else {
            parents(&board.rows)
        };
        let focus = board.current_focus();
        for (index, row) in board
            .display_rows()
            .iter()
            .skip(board.top)
            .take(board.body_capacity(height))
            .enumerate()
        {
            let selected = focus.is_some() && row.focus() == focus;
            let y = board.body_first(height) + index as u16;
            match row {
                Row::Session(row) => set(
                    &mut lines,
                    y,
                    render_spans(cols, &session(board, &parents, row, selected, cols, y)),
                ),
                Row::Section { id, count, folded } => {
                    let (input, review) = counts(
                        board
                            .sections
                            .iter()
                            .filter(|(section, _)| section == id)
                            .flat_map(|(_, indices)| indices.iter())
                            .map(|&index| &board.rows[index]),
                    );
                    let marker = if selected {
                        "▌"
                    } else if *folded {
                        "▸"
                    } else {
                        "▾"
                    };
                    let mut title = board.section_title(id).to_uppercase();
                    let mut totals = format!(" ({count} · {input} input · {review} review)");
                    if 2 + title.width() + totals.width() > usize::from(cols) {
                        totals = format!(" ({count}) {input}i {review}r");
                        title = truncation(&title, cols.saturating_sub(2 + totals.width() as u16));
                    }
                    let style = if board.layout.group == 0 && *id != super::discussions::SECTION {
                        group_style(id, true)
                    } else {
                        TITLE
                    };
                    set(
                        &mut lines,
                        y,
                        render_spans(cols, &[(style, format!("{marker} {title}{totals}"))]),
                    );
                }
                Row::Spacer => {}
            }
        }

        if let Some(notice) = board.version_notice(height) {
            set(
                &mut lines,
                height.saturating_sub(1),
                render_spans(cols, &[(PLAIN, truncation(notice, cols))]),
            );
        }

        let mut cursor_edge = false;
        if !board.notice.is_empty() {
            set(
                &mut lines,
                height,
                render_spans(cols, &[("\x1b[33m", board.notice.clone())]),
            );
        } else {
            let overlay_hint = match &board.modal {
                Some(Modal::Edit { tag: true, .. }) => Some(TAG_HINT),
                Some(Modal::Edit { .. }) => Some(RENAME_HINT),
                Some(Modal::Confirm { .. }) => Some(CONFIRM_HINT),
                _ => None,
            };
            if let Some(hint) = overlay_hint {
                let (footer, edge) = overlay_footer(cols, hint);
                set(&mut lines, height, footer);
                cursor_edge = edge;
            } else {
                let mut footer = board
                    .button_view(cols, height)
                    .into_iter()
                    .map(|(button, ..)| button)
                    .collect::<Vec<_>>()
                    .join(" ");
                let version = option_env!("SWARM_BUILD_VERSION").unwrap_or("dev");
                let gap = usize::from(cols).saturating_sub(footer.width() + version.width());
                if cols >= 72 && gap >= 3 && !version.is_empty() {
                    footer += &" ".repeat(gap);
                    footer += version;
                }
                cursor_edge = footer.width() == usize::from(cols);
                set(&mut lines, height, render_spans(cols, &[(PLAIN, footer)]));
            }
        }

        Self {
            geometry: (cols, height),
            lines,
            cursor_edge,
        }
    }

    pub(super) fn invalidate_row(&mut self, row: u16) {
        if let Some(slot) = row
            .checked_sub(1)
            .and_then(|index| self.lines.get_mut(usize::from(index)))
        {
            slot.content.clear();
            slot.full_width = true;
        }
    }

    pub(super) fn paint(&self, out: &mut String, previous: Option<&Self>) {
        let (cols, rows) = self.geometry;
        let previous = previous.filter(|prev| prev.geometry == self.geometry);
        let mut wrote = false;
        if previous.is_none() {
            out.push_str("\x1b[?25l\x1b[0m\x1b[H\x1b[2J");
            wrote = true;
        }
        for (index, line) in self.lines.iter().enumerate() {
            let row = index as u16 + 1;
            if let Some(prev) = previous {
                if prev.lines[index] == *line {
                    continue;
                }
                if !wrote {
                    out.push_str("\x1b[?25l");
                    wrote = true;
                }
                if line.content.is_empty() {
                    let _ = write!(out, "\x1b[{row};1H\x1b[0m\x1b[K");
                } else if line.full_width {
                    let _ = write!(out, "\x1b[{row};1H\x1b[0m{}", line.content);
                } else {
                    let _ = write!(out, "\x1b[{row};1H\x1b[0m{}\x1b[K", line.content);
                }
            } else if !line.content.is_empty() {
                let _ = write!(out, "\x1b[{row};1H{}", line.content);
            }
        }
        if wrote && self.cursor_edge {
            let _ = write!(out, "\x1b[{rows};{cols}H");
        }
    }
}

pub(super) fn view(board: &Board, screen: &mut String, cols: u16, height: u16) {
    let frame = Frame::build(board, (cols, height));
    for (index, line) in frame.lines.iter().enumerate() {
        if !line.content.is_empty() {
            let row = index as u16 + 1;
            let _ = write!(screen, "\x1b[{row};1H{}", line.content);
        }
    }
    if frame.cursor_edge {
        let _ = write!(screen, "\x1b[{height};{cols}H");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wide_lineage_matches_earlier_attempts_on_the_same_owner() {
        let parent = json!({"endpoint_id":"a","id":"a/new","name":"Dispatch","role":"manager",
                            "supersedes":["a/old"]});
        let child = json!({"endpoint_id":"a","id":"a/child","spawned_from":"old","supervision_pending":true});
        let board = Board {
            rows: vec![
                parent.clone(),
                child.clone(),
                json!({"endpoint_id":"b","id":"b/old","name":"Other owner","status":{"Process":"running"}}),
            ],
            ..Board::default()
        };
        assert_eq!(
            summary(&parents(&board.rows), &parent, 48),
            (" spawned 1".into(), " [manager]".into())
        );
        assert_eq!(
            summary(&parents(&board.rows), &child, 48),
            (" from Dispatch".into(), " supervisor gone".into())
        );
    }

    #[test]
    fn lineage_counts_each_child_once_and_requires_exact_live_supervision() {
        let rows = [
            json!({"endpoint_id":"a","id":"a/current","name":"P","supersedes":["a/current","a/old","a/old","b/other"],"status":{"Process":"running"}}),
            json!({"endpoint_id":"a","id":"a/one","spawned_from":"current","supervision_pending":true}),
            json!({"endpoint_id":"a","id":"a/two","spawned_from":"old","supervision_pending":true}),
            json!({"endpoint_id":"b","id":"b/three","spawned_from":"old"}),
        ];
        let parents = parents(&rows);
        assert_eq!(summary(&parents, &rows[0], 48).0, " spawned 2");
        assert_eq!(summary(&parents, &rows[1], 48).1, " supervisor pending");
        assert_eq!(summary(&parents, &rows[2], 48).1, " supervisor gone");
        assert_eq!(summary(&parents, &rows[3], 48).0, " from old");
    }

    #[test]
    fn attention_matches_reordered_rows_by_qualified_id() {
        let a = json!({"id":"a/one","name":"A","group":"needs_input","group_entered_at":"3"});
        let b = json!({"id":"b/one","name":"B","group":"ready_for_review","group_entered_at":"2"});
        let c = json!({"id":"c/one","name":"C","group":"needs_input","group_entered_at":"1"});
        assert_eq!(
            attention_change(
                &[a.clone(), json!({"id":"b/one","group":"working"})],
                &[c, b, a]
            )
            .as_deref(),
            Some("B ready for review")
        );
    }

    #[test]
    fn banner_is_announced_when_the_visible_attention_changes() {
        let old = json!({"id":"a/one","name":"Fixture","group":"needs_input","status":{"Interaction":"prompt"}});
        let next = json!({"id":"a/one","name":"Fixture","group":"needs_input","status":{"Interaction":"permission"}});
        assert_eq!(
            attention_change(&[old], std::slice::from_ref(&next)).as_deref(),
            Some("Fixture needs input (approval)")
        );
        assert_eq!(
            attention_change(std::slice::from_ref(&next), std::slice::from_ref(&next)),
            None
        );
    }

    #[test]
    fn named_profiles_fit_wide_and_compact_session_rows() {
        let board = Board::default();
        let row = json!({"agent":"claude","name":"Review","cwd":"/project","group":"working"});
        for cols in [40, 84, 120] {
            let render = |r: &Value| {
                session(&board, &Parents::new(), r, false, cols, 1)
                    .into_iter()
                    .map(|(_, text)| text)
                    .collect::<String>()
            };
            let plain = render(&row);
            let mut named = row.clone();
            named["profile"] = json!("default");
            assert_eq!(render(&named), plain);
            named["profile"] = json!("work");
            let line = render(&named);
            assert!(line.contains("[work] ") && line.contains("Review"));
            if !compact(cols) {
                assert!(line.contains("claude   [work] "));
            }
            named["profile"] = json!("a-very-long-custom-profile-name");
            let long = render(&named);
            assert!(long.contains("…] "));
            assert_eq!(long.width(), plain.width());
        }
    }

    #[test]
    fn incremental_paint_updates_only_changed_rows_without_clearing_screen() {
        let mut board = Board {
            columns: 80,
            rows: vec![
                json!({
                    "id":"a/work", "agent":"codex", "name":"Working",
                    "group":"working", "group_entered_at":"2026-01-01T00:00:00Z",
                    "status":{"Process":"running","Turn":"active","Interaction":"none"}
                }),
                json!({
                    "id":"a/idle", "agent":"agy", "name":"Idle",
                    "group":"ready_for_review", "group_entered_at":"2026-01-01T00:00:00Z",
                    "status":{"Process":"running","Turn":"idle","Interaction":"none"}
                }),
            ],
            ..Board::default()
        };
        board.rebuild_sections();
        let geometry = (80, 12);

        let first = Frame::build(&board, geometry);
        let mut initial = String::new();
        first.paint(&mut initial, None);
        assert!(initial.contains("\x1b[H\x1b[2J"));
        assert!(initial.contains("Working"));
        assert!(initial.contains("Idle"));

        let mut noop = String::new();
        first.paint(&mut noop, Some(&first));
        assert!(noop.is_empty());

        board.spinner = 1;
        let second = Frame::build(&board, geometry);
        let mut tick = String::new();
        second.paint(&mut tick, Some(&first));
        assert!(!tick.contains("\x1b[2J"));
        assert!(tick.contains("Working"));
        assert!(!tick.contains("Idle"));
        assert!(!tick.contains("swarm · "));
    }

    #[test]
    fn incremental_paint_erases_vacated_rows_and_preserves_full_width_edge() {
        let mut board = Board {
            columns: 80,
            rows: vec![
                json!({
                    "id":"a/one", "agent":"codex", "name":"Alpha",
                    "group":"ready_for_review", "group_entered_at":"2026-01-01T00:00:00Z",
                    "status":{"Process":"running","Turn":"idle","Interaction":"none"}
                }),
                json!({
                    "id":"a/two", "agent":"codex", "name":"Beta",
                    "group":"ready_for_review", "group_entered_at":"2026-01-01T00:00:00Z",
                    "status":{"Process":"running","Turn":"idle","Interaction":"none"}
                }),
            ],
            ..Board::default()
        };
        board.rebuild_sections();
        let geometry = (80, 10);
        let mut first = Frame::build(&board, geometry);

        board.rows.pop();
        board.rebuild_sections();
        let second = Frame::build(&board, geometry);
        let mut delta = String::new();
        second.paint(&mut delta, Some(&first));
        assert!(!delta.contains("\x1b[2J"));
        assert!(!delta.contains("Beta"));
        assert!(delta.contains("\x1b[0m\x1b[K"));

        // Invalidating a single row forces only that row to repaint on an otherwise identical frame.
        first.invalidate_row(1);
        let unchanged = Frame::build(&board, geometry);
        let mut repainted = String::new();
        unchanged.paint(&mut repainted, Some(&first));
        assert!(repainted.contains("\x1b[1;1H"));

        // Full-width rows must not emit EL (\x1b[K) after writing column cols.
        let prev = Frame {
            geometry: (5, 2),
            lines: vec![Line::default(), Line::default()],
            cursor_edge: false,
        };
        let full = Frame {
            geometry: (5, 2),
            lines: vec![
                render_spans(5, &[(PLAIN, "12345".into())]),
                render_spans(5, &[(PLAIN, "12".into())]),
            ],
            cursor_edge: false,
        };
        let mut out = String::new();
        full.paint(&mut out, Some(&prev));
        assert!(out.contains("\x1b[1;1H\x1b[0m\x1b[0m12345\x1b[0m\x1b[2;1H"));
        assert!(out.ends_with("\x1b[K"));
    }
}
