use super::launch::{ACCENT, Detected, ERROR, PLAIN, spans};
use super::navigation::truncation;
use super::{Action, Editor, Key, Mouse, MouseAction, form_header, line, terminal_char, usable};
use crate::schedule::catalog::{Change, ChangeResult, Manual, Read, Records, RunState, State};
use crate::schedule::{
    Calendar, Job, Occurrence, Spec, Template, automation_install_timer, automation_timer_status,
};
use std::{
    fmt::Write as _,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

mod draft;
mod templates;

use draft::{Draft, Field, Preview};

#[derive(Default)]
pub(super) struct TimerStatusProbe {
    generation: u64,
    pending: Option<StatusRead>,
}

struct StatusRead {
    generation: u64,
    result: mpsc::Receiver<String>,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for StatusRead {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl TimerStatusProbe {
    pub(super) fn refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        if self.pending.is_none() {
            self.start();
        }
        self.generation
    }

    fn start(&mut self) {
        let (send, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            let _ = send.send(automation_timer_status(&worker_cancel));
        });
        self.pending = Some(StatusRead {
            generation: self.generation,
            result,
            cancel,
            worker: Some(worker),
        });
    }

    pub(super) fn poll(&mut self) -> Option<(u64, String)> {
        let pending = self.pending.as_ref()?;
        let status = match pending.result.try_recv() {
            Ok(status) => status,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => "status unavailable".into(),
        };
        let generation = pending.generation;
        self.pending = None;
        if generation != self.generation {
            // Refreshes can supersede a slow manager read without starting more children.
            self.start();
            return None;
        }
        Some((generation, status))
    }
}

#[derive(Default)]
pub(super) struct Automation {
    records: Option<Records>,
    error: String,
    selected: usize,
    detail_top: usize,
    archived: bool,
    timer_request: Option<u64>,
    timer_status: String,
    timer_owner: Option<String>,
    timer_prompt: Option<TimerPrompt>,
    timer_installing: Option<(String, mpsc::Receiver<io::Result<()>>)>,
    job: String,
    catalog_owner: Option<String>,
    draft_owner: Option<String>,
    draft: Option<Draft>,
    detected: Option<Detected>,
    preview_worker: Option<(Spec, mpsc::Receiver<Preview>)>,
    templates: Option<templates::Picker>,
    archive: Option<ArchivePrompt>,
    enable_confirmation: Option<EnablePrompt>,
    enabling: Option<Activation>,
    run: Option<Occurrence>,
    manual: Option<RunState>,
    press: Option<(Mouse, (u16, u16), PointerTarget)>,
}

struct TimerPrompt {
    endpoint: String,
    status: String,
    painted: Option<(u16, u16)>,
}

struct ArchivePrompt {
    name: String,
    change: Change,
    painted: Option<(u16, u16)>,
}

struct Activation {
    change: Change,
    endpoint: String,
    receive: mpsc::Receiver<io::Result<(ChangeResult, crate::ipc::Client)>>,
}

struct EnablePrompt {
    change: Change,
    endpoint: String,
    approval: TimerApproval,
    selected: usize,
    painted: Option<((u16, u16), usize)>,
}

pub(super) struct TimerApproval {
    status: Option<String>,
    // Closure on owner exit is part of the authorization, even if its successor
    // inherits the persisted endpoint ID.
    client: crate::ipc::Client,
}

impl EnablePrompt {
    fn rows(&self, cols: u16, timer: &str) -> Vec<String> {
        let status = self.approval.status.as_deref().unwrap_or(timer);
        [
            format!("Timer · {status}"),
            "This installs or starts the automation timer for this user's catalog on this host."
                .into(),
            "Eligible saved automations use the timer. Saving does not run this job now.".into(),
        ]
        .into_iter()
        .flat_map(|text| super::menu::wrap(&text, cols.saturating_sub(2)))
        .collect()
    }

    fn top(&self, budget: usize) -> usize {
        self.selected.saturating_add(1).saturating_sub(budget)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PointerTarget {
    Button(char),
    Row(usize),
    DraftChoice(usize, Field, char),
    DraftActivate(usize, Field),
}

struct Button {
    text: String,
    key: char,
    x: u16,
    y: u16,
}

impl Automation {
    pub(super) fn in_directory(directory: &str) -> Self {
        let mut draft = Draft::new(None);
        draft.directory = Editor::new(directory);
        Self {
            draft: Some(draft),
            ..Self::default()
        }
    }

    pub(super) fn apply_detection(&mut self, detected: &Detected) {
        self.detected = Some(detected.clone());
    }

    pub(super) fn catalog_owner(&mut self, endpoint: &str) {
        self.catalog_owner = Some(endpoint.to_owned());
        if self.draft.is_some() && self.draft_owner.is_none() {
            self.draft_owner.clone_from(&self.catalog_owner);
        }
    }

    pub(super) fn accepts_change_owner(&self, endpoint: &str) -> bool {
        self.draft.is_none() || self.draft_owner.as_deref() == Some(endpoint)
    }

    pub(super) fn has_draft(&self) -> bool {
        self.draft.is_some()
    }

    fn open_draft(&mut self, draft: Draft) {
        self.draft_owner.clone_from(&self.catalog_owner);
        self.draft = Some(draft);
    }

    pub(super) fn poll_draft_preview(&mut self, geometry: (u16, u16)) -> bool {
        let budget = self.body_capacity(geometry);
        if let Some((spec, receiver)) = &self.preview_worker {
            match receiver.try_recv() {
                Ok(result) => {
                    if let Some(draft) = &mut self.draft
                        && draft.spec() == *spec
                    {
                        draft.apply_preview(
                            spec.clone(),
                            result,
                            geometry.0,
                            &self.timer_status,
                            self.detected.as_ref(),
                            budget,
                        );
                        self.preview_worker = None;
                        return true;
                    }
                    self.preview_worker = None;
                }
                Err(mpsc::TryRecvError::Empty) => return false,
                Err(mpsc::TryRecvError::Disconnected) => self.preview_worker = None,
            }
        }
        if let Some(draft) = &self.draft
            && draft.preview.is_none()
            && std::time::Instant::now() >= draft.preview_after
        {
            let spec = draft.spec();
            let work = spec.clone();
            let (send, receive) = mpsc::channel();
            self.preview_worker = Some((spec, receive));
            thread::spawn(move || {
                let _ = send.send(Preview::read(&work));
            });
        }
        false
    }

    pub(super) fn receive(&mut self, response: std::io::Result<Records>) {
        self.press = None;
        self.error.clear();
        match response {
            Ok(records) => {
                if let Records::Get(job) = &records {
                    self.job.clone_from(&job.id);
                }
                self.manual = None;
                self.records = Some(records);
                self.run = None;
                self.selected = 0;
                self.detail_top = 0;
            }
            Err(error) => {
                self.disconnect_timer_owner();
                self.error = error.to_string();
            }
        }
    }

    pub(super) fn expect_timer_status(&mut self, generation: u64, owner: Option<String>) {
        self.timer_request = Some(generation);
        self.timer_owner = owner;
    }

    pub(super) fn receive_timer_status(&mut self, generation: u64, status: String) -> bool {
        if self.timer_request != Some(generation)
            || !matches!(self.records, Some(Records::List(_) | Records::Get(_)))
        {
            return false;
        }
        self.timer_request = None;
        self.timer_status = status;
        true
    }

    fn can_offer_timer(&self) -> bool {
        self.timer_owner.is_some()
            && self.timer_request.is_none()
            && !self.timer_status.is_empty()
            && self.timer_status != "installed, active"
    }

    pub(super) fn disconnect_timer_owner(&mut self) {
        self.timer_owner = None;
        if self.enable_confirmation.take().is_some() {
            self.press = None;
        }
        if self.timer_prompt.take().is_some() {
            self.press = None;
            self.selected = 0;
        }
    }

    pub(super) fn install_timer(&mut self, path: &Path, endpoint: String, status: String) {
        let (send, receive) = mpsc::channel();
        self.timer_installing = Some((endpoint.clone(), receive));
        self.timer_owner = None;
        self.error.clear();
        let path = path.to_owned();
        thread::spawn(move || {
            let _ = send.send(automation_install_timer(&path, &endpoint, &status));
        });
    }

    pub(super) fn poll_install_timer(&mut self) -> Option<(String, io::Result<()>)> {
        let (_, receive) = self.timer_installing.as_ref()?;
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("timer status unconfirmed"))
            }
        };
        let (endpoint, _) = self.timer_installing.take()?;
        Some((endpoint, result))
    }

    pub(super) fn timer_install_error(&mut self, error: impl ToString) {
        self.error = error.to_string();
    }

    pub(super) fn changed(&mut self, response: std::io::Result<Records>) {
        self.press = None;
        self.error.clear();
        match response {
            Ok(records) => {
                self.draft = None;
                self.archive = None;
                self.enable_confirmation = None;
                self.receive(Ok(records));
            }
            Err(error) => self.error = error.to_string(),
        }
    }

    pub(super) fn enable(
        &mut self,
        path: &Path,
        endpoint: &str,
        change: Change,
        approval: Option<TimerApproval>,
    ) {
        let (send, receive) = mpsc::channel();
        self.enabling = Some(Activation {
            change: change.clone(),
            endpoint: endpoint.into(),
            receive,
        });
        self.error.clear();
        let path = path.to_owned();
        let endpoint = endpoint.to_owned();
        std::thread::spawn(move || {
            let dial = || {
                let client = crate::ipc::Client::dial(&path, &[crate::schedule::catalog::CONTROL])?;
                if client.endpoint() == endpoint {
                    Ok(client)
                } else {
                    Err(io::Error::other(
                        "automation owner changed before activation",
                    ))
                }
            };
            let result = (|| {
                let (mut client, install) = match approval {
                    Some(approval) => (approval.client, approval.status),
                    None => (dial()?, None),
                };
                if let Some(status) = install {
                    crate::schedule::automation_install_timer_checked(
                        &path,
                        &endpoint,
                        &status,
                        &mut || change.check_timer_install(&mut client, &status),
                    )?;
                    return (|| match change.remote(&mut client)? {
                        saved @ ChangeResult::Saved(_) => Ok((saved, client)),
                        ChangeResult::ConfirmTimer(_) => {
                            Err(io::Error::other("host timer is no longer active"))
                        }
                    })()
                    .map_err(|error| {
                        io::Error::other(format!("host timer enabled; job save failed: {error}"))
                    });
                }
                Ok((change.remote(&mut client)?, client))
            })();
            let _ = send.send(result);
        });
    }

    pub(super) fn poll_enable(&mut self, owner: Option<&str>) -> Option<io::Result<ChangeResult>> {
        let result = match self.enabling.as_ref()?.receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("automation activation status unconfirmed"))
            }
        };
        let activation = self.enabling.take().expect("completed activation");
        Some(result.and_then(|(result, client)| {
            if let ChangeResult::ConfirmTimer(status) = &result {
                if owner != Some(activation.endpoint.as_str()) {
                    return Err(io::Error::other(
                        "automation owner changed; reopen the draft",
                    ));
                }
                self.enable_confirmation = Some(EnablePrompt {
                    change: activation.change,
                    endpoint: activation.endpoint,
                    approval: TimerApproval {
                        status: status.clone(),
                        client,
                    },
                    selected: 0,
                    painted: None,
                });
                self.error.clear();
                self.press = None;
            }
            Ok(result)
        }))
    }

    pub(super) fn triggered(&mut self, response: std::io::Result<Option<RunState>>) {
        self.press = None;
        match response {
            Ok(run) => {
                self.error.clear();
                self.manual = run;
            }
            Err(error) => {
                self.manual = None;
                self.error = format!("Run status unconfirmed · {error}");
            }
        }
    }

    pub(super) fn confirmation_pending(&self) -> bool {
        self.archive.is_some()
            || self.timer_prompt.is_some()
            || self.enable_confirmation.is_some()
            || self.error.is_empty()
                && self
                    .templates
                    .as_ref()
                    .is_some_and(templates::Picker::deleting)
    }

    pub(super) fn note_confirmation_paint(&mut self, geometry: (u16, u16)) {
        let budget = self.body_capacity(geometry);
        if let Some(prompt) = &mut self.enable_confirmation {
            let seen = prompt
                .painted
                .filter(|(size, _)| *size == geometry)
                .map_or(0, |(_, rows)| rows);
            let start = prompt.top(budget);
            let total = prompt.rows(geometry.0, &self.timer_status).len();
            if geometry.0 >= 32 && geometry.1 >= 8 && start <= seen {
                prompt.painted = Some((geometry, seen.max((start + budget).min(total))));
            }
        }
        if let Some(archive) = &mut self.archive {
            archive.painted = Some(geometry);
        }
        if let Some(prompt) = &mut self.timer_prompt {
            prompt.painted = Some(geometry);
        }
        if self.error.is_empty()
            && let Some(picker) = &mut self.templates
        {
            picker.painted(geometry);
        }
    }

    pub(super) fn back(&mut self, online: bool) -> Option<Action> {
        self.press = None;
        if let Some(picker) = &mut self.templates {
            if picker.back() {
                self.templates = None;
            }
            self.error.clear();
            return Some(Action::None);
        }
        if self.enabling.is_some() || self.timer_installing.is_some() {
            return Some(Action::None);
        }
        if self.timer_prompt.take().is_some() {
            self.selected = 0;
            return Some(Action::None);
        }
        if self.enable_confirmation.take().is_some() {
            self.error.clear();
            if let Some(draft) = &mut self.draft {
                draft.reset_focus();
            }
            return Some(Action::None);
        }
        if let Some(draft) = &mut self.draft
            && draft.convert_zone
        {
            draft.convert_zone = false;
            self.error.clear();
            return Some(Action::None);
        }
        if self.draft.take().is_some() || self.archive.take().is_some() || self.run.take().is_some()
        {
            self.error.clear();
            return Some(Action::None);
        }
        if online && let Some(Records::Get(job)) = &self.records {
            return Some(self.list(job.state == "archived"));
        }
        None
    }

    fn list(&mut self, archived: bool) -> Action {
        self.archived = archived;
        self.selected = 0;
        Action::Catalog(Read::List)
    }

    fn visible_jobs(&self) -> impl Iterator<Item = &Job> {
        let jobs = match &self.records {
            Some(Records::List(jobs)) => jobs.as_slice(),
            _ => &[],
        };
        jobs.iter()
            .filter(|job| (job.state == "archived") == self.archived)
    }

    fn buttons(&self, (cols, rows): (u16, u16)) -> Vec<Button> {
        let list_controls = [
            ("New", 'n'),
            ("Enable timer", 'i'),
            (if self.archived { "Active" } else { "Archived" }, 'v'),
            ("Templates", 't'),
            ("Refresh", 'r'),
            ("Open", '⏎'),
            ("Back", '⎋'),
        ];
        let draft_controls;
        let controls: &[(&str, char)] = if self.enabling.is_some()
            || self.timer_installing.is_some()
        {
            &[]
        } else if self.timer_prompt.is_some() {
            &[("Enable timer", 'y'), ("Cancel", '⎋')]
        } else if let Some(picker) = &self.templates {
            picker.controls()
        } else if let Some(run) = &self.run {
            if run.live_session().is_some() {
                &[("Open worker", 'o'), ("History", '←'), ("Back", '⎋')]
            } else {
                &[("History", '←'), ("Back", '⎋')]
            }
        } else if self.enable_confirmation.is_some() {
            &[("Save and enable", 'y'), ("Back", '⎋')]
        } else if let Some(draft) = &self.draft {
            if draft.convert_zone {
                &[("Use host wall time", 'y'), ("Back", '⎋')]
            } else {
                let (enable, save) = draft.labels();
                draft_controls = [
                    (enable, '↟'),
                    (save, '↡'),
                    ("Use template", templates::USE),
                    ("Save template", templates::SAVE),
                    ("Previous choice", '←'),
                    ("Next choice", '→'),
                    ("Move fallback up", '-'),
                    ("Move fallback down", '+'),
                    ("Back", '⎋'),
                ];
                &draft_controls
            }
        } else if self.archive.is_some() {
            &[("Archive job", 'y'), ("Cancel", '⎋')]
        } else {
            match &self.records {
                Some(Records::List(_)) => &list_controls,
                Some(Records::Get(job)) if job.state == "archived" => {
                    &[("History", 'h'), ("Back", '⎋')]
                }
                Some(Records::Get(_)) if self.manual.as_ref().is_some_and(|run| !run.pending) => &[
                    ("New run", 'R'),
                    ("Receipt", 'r'),
                    ("Edit", 'e'),
                    ("Pause/enable", 'p'),
                    ("History", 'h'),
                    ("Archive", 'x'),
                    ("List", '←'),
                    ("Back", '⎋'),
                ],
                Some(Records::Get(_)) if self.manual.as_ref().is_some_and(|run| run.pending) => &[
                    ("Reconcile", 'r'),
                    ("Edit", 'e'),
                    ("Pause/enable", 'p'),
                    ("History", 'h'),
                    ("Archive", 'x'),
                    ("List", '←'),
                    ("Back", '⎋'),
                ],
                Some(Records::Get(job)) if job.state == "paused" => &[
                    ("Edit", 'e'),
                    ("Enable…", 'p'),
                    ("Run now", 'r'),
                    ("History", 'h'),
                    ("Archive", 'x'),
                    ("Back", '⎋'),
                ],
                Some(Records::Get(_)) => &[
                    ("Edit", 'e'),
                    ("Pause", 'p'),
                    ("Run now", 'r'),
                    ("History", 'h'),
                    ("Archive", 'x'),
                    ("Back", '⎋'),
                ],
                Some(Records::History(_)) => &[("Open", '⏎'), ("Detail", '←'), ("Back", '⎋')],
                None => &[("Refresh", 'u'), ("Back", '⎋')],
            }
        };
        let compact = cols < 42 || rows < 8;
        let priority = |(_, key): &&(&str, char)| compact && *key == '⎋';
        let controls = controls
            .iter()
            .filter(priority)
            .chain(controls.iter().filter(|entry| !priority(entry)))
            .filter(|(_, key)| *key != 'i' || self.can_offer_timer());
        let mut buttons = Vec::new();
        let (mut x, mut y) = (1_u16, 0);
        for &(name, key) in controls {
            let shortcut = match key {
                '⎋' => "esc".into(),
                '↟' => "ctrl+s".into(),
                '↡' => "ctrl+d".into(),
                templates::USE => "ctrl+t".into(),
                templates::SAVE => "ctrl+e".into(),
                _ => key.to_string(),
            };
            let text = if compact {
                format!("[{shortcut}]")
            } else {
                format!("[{name} ({shortcut})]")
            };
            let width = text.width() as u16;
            if x + width - 1 > cols {
                x = 1;
                y += 1;
            }
            if y >= rows.saturating_sub(3).clamp(1, 3) {
                break;
            }
            buttons.push(Button { text, key, x, y });
            x += width + 1;
        }
        let first = rows.saturating_sub(buttons.last().map_or(0, |button| button.y));
        for button in &mut buttons {
            button.y += first;
        }
        buttons
    }

    fn body_capacity(&self, geometry: (u16, u16)) -> usize {
        let footer = self
            .buttons(geometry)
            .first()
            .map_or(geometry.1, |button| button.y);
        usize::from(footer.saturating_sub(2).max(1))
    }

    fn footer(&self, output: &mut String, cols: u16, rows: u16) {
        let buttons = self.buttons((cols, rows));
        for row in buttons.first().map_or(rows, |button| button.y)..=rows {
            let text = buttons
                .iter()
                .filter(|button| button.y == row)
                .map(|button| button.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            line(output, row, cols, "", &text);
        }
    }

    fn rows_at(&self, geometry: (u16, u16)) -> (usize, usize, usize) {
        let budget = self.body_capacity(geometry);
        if self.enabling.is_some() || self.timer_installing.is_some() {
            return (0, 0, 0);
        }
        if let Some(prompt) = &self.enable_confirmation {
            return (
                prompt.top(budget),
                budget,
                prompt.rows(geometry.0, &self.timer_status).len(),
            );
        }
        if self.timer_prompt.is_some() {
            return (
                (self.selected + 1).saturating_sub(budget),
                budget,
                timer_prompt_rows(geometry.0).count(),
            );
        }
        if let Some(picker) = &self.templates {
            return picker.rows_at(budget);
        }
        if let Some(draft) = &self.draft {
            let count = draft
                .rows(geometry.0, &self.timer_status, self.detected.as_ref())
                .len();
            return (draft.start(count, budget), budget, count);
        }
        let count = match &self.records {
            Some(Records::List(_)) => self.visible_jobs().count(),
            Some(Records::History(items)) => items.len(),
            Some(Records::Get(job)) => {
                let count = self.detail_rows(job, geometry.0).len();
                return (self.detail_start(count, budget), budget, count);
            }
            _ => 0,
        };
        ((self.selected + 1).saturating_sub(budget), budget, count)
    }

    fn target(&self, event: Mouse, geometry: (u16, u16)) -> Option<PointerTarget> {
        if !usable(geometry)
            || event.x == 0
            || event.x > geometry.0
            || event.y < 2
            || event.y > geometry.1
        {
            return None;
        }
        if let Some(button) = self.buttons(geometry).into_iter().find(|button| {
            event.y == button.y
                && (button.x..button.x + button.text.width() as u16).contains(&event.x)
        }) {
            return Some(PointerTarget::Button(button.key));
        }
        if self.run.is_some()
            || self.archive.is_some()
            || event.y == 2 && !self.error.is_empty() && self.draft.is_none()
        {
            return None;
        }
        let (start, budget, count) = self.rows_at(geometry);
        let offset = usize::from(event.y - 2);
        let index = start + offset;
        if offset >= budget || index >= count {
            return None;
        }
        if self.templates.is_none()
            && self.enable_confirmation.is_none()
            && let Some(draft) = &self.draft
        {
            let items = draft.rows(geometry.0, &self.timer_status, self.detected.as_ref());
            if let Some(row) = items.get(index)
                && let Some(field) = row.field
            {
                match field {
                    Field::SaveEnable
                    | Field::SaveDraft
                    | Field::ConvertZone
                    | Field::Advanced
                    | Field::Fallback(_) => {
                        return Some(PointerTarget::DraftActivate(index, field));
                    }
                    Field::Cadence
                    | Field::Day
                    | Field::Primary
                    | Field::Authority
                    | Field::Workspace
                    | Field::Overlap
                    | Field::Missed => {
                        for arrow in ['‹', '›'] {
                            if let Some(caret) = row.text.find(arrow)
                                && usize::from(event.x) == 3 + row.text[..caret].width()
                            {
                                return Some(PointerTarget::DraftChoice(index, field, arrow));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(PointerTarget::Row(index))
    }

    pub(super) fn mouse(&mut self, event: Mouse, geometry: (u16, u16)) -> Option<Key> {
        let target = self.target(event, geometry);
        match event.action {
            MouseAction::Drag => self.press = None,
            MouseAction::WheelUp | MouseAction::WheelDown => {
                self.press = None;
                if event.x > 0 && event.x <= geometry.0 && event.y > 0 && event.y <= geometry.1 {
                    return Some(if event.action == MouseAction::WheelUp {
                        Key::Up
                    } else {
                        Key::Down
                    });
                }
            }
            MouseAction::Press => {
                self.press = None;
                if let Some(target) = target {
                    let budget = self.body_capacity(geometry);
                    let activate = match target {
                        PointerTarget::Button(_) => true,
                        PointerTarget::DraftChoice(index, _, _)
                        | PointerTarget::DraftActivate(index, _) => {
                            if let Some(draft) = &mut self.draft {
                                let rows = draft.rows(
                                    geometry.0,
                                    &self.timer_status,
                                    self.detected.as_ref(),
                                );
                                draft.select(index, rows.len(), budget);
                            }
                            true
                        }
                        PointerTarget::Row(index) => {
                            if let Some(picker) = &mut self.templates {
                                picker.select(index)
                            } else if let Some(prompt) = &mut self.enable_confirmation {
                                prompt.selected = index;
                                false
                            } else if let Some(draft) = &mut self.draft {
                                let rows = draft.rows(
                                    geometry.0,
                                    &self.timer_status,
                                    self.detected.as_ref(),
                                );
                                draft.select(index, rows.len(), budget);
                                false
                            } else {
                                let activate = self.selected == index
                                    && matches!(
                                        self.records,
                                        Some(Records::List(_) | Records::History(_))
                                    );
                                self.selected = index;
                                activate
                            }
                        }
                    };
                    if activate {
                        self.press = Some((event, geometry, target));
                    }
                }
            }
            MouseAction::Release => {
                if let Some((press, size, prior)) = self.press.take()
                    && size == geometry
                    && press.x == event.x
                    && press.y == event.y
                    && Some(prior) == target
                {
                    return Some(match prior {
                        PointerTarget::DraftChoice(_, _, '‹') => Key::Left,
                        PointerTarget::DraftChoice(_, _, _) => Key::Right,
                        PointerTarget::DraftActivate(_, _) => Key::Enter,
                        PointerTarget::Row(_) | PointerTarget::Button('⏎') => Key::Enter,
                        PointerTarget::Button('⎋') => Key::Escape,
                        PointerTarget::Button('←') => Key::Left,
                        PointerTarget::Button('→') => Key::Right,
                        PointerTarget::Button('↟') => Key::CtrlS,
                        PointerTarget::Button('↡') => Key::CtrlD,
                        PointerTarget::Button(templates::USE) => Key::CtrlT,
                        PointerTarget::Button(templates::SAVE) => Key::CtrlE,
                        PointerTarget::Button(key) => Key::Text(key),
                    });
                }
            }
        }
        None
    }

    pub(super) fn update(&mut self, key: Key, geometry: (u16, u16)) -> Action {
        self.press = None;
        if !usable(geometry) || self.enabling.is_some() || self.timer_installing.is_some() {
            return Action::None;
        }
        if self.templates.is_some() {
            return self.template_key(key, geometry);
        }
        if let Some(prompt) = &self.timer_prompt {
            if key == Key::Text('y')
                && prompt.painted == Some(geometry)
                && geometry.0 >= 32
                && geometry.1 >= 8
            {
                let prompt = self
                    .timer_prompt
                    .take()
                    .expect("painted timer confirmation");
                self.selected = 0;
                return Action::InstallAutomationTimer {
                    endpoint: prompt.endpoint,
                    status: prompt.status,
                };
            }
            let step = self.body_capacity(geometry);
            let last = timer_prompt_rows(geometry.0).count().saturating_sub(1);
            self.selected = match key {
                Key::Up | Key::Text('k') => self.selected.saturating_sub(1),
                Key::Down | Key::Tab | Key::Text('j') => self.selected + 1,
                Key::PageUp => self.selected.saturating_sub(step),
                Key::PageDown => self.selected + step,
                Key::Home => 0,
                Key::End => last,
                _ => self.selected,
            }
            .min(last);
            return Action::None;
        }
        if let Some(run) = &self.run {
            if key == Key::Left {
                self.run = None;
            } else if key == Key::Text('o')
                && let Some(id) = run.live_session()
            {
                return Action::Attach {
                    id: id.to_owned(),
                    name: "Automation run".into(),
                };
            }
            return Action::None;
        }
        let budget = self.body_capacity(geometry);
        if let Some(prompt) = &mut self.enable_confirmation {
            let count = prompt.rows(geometry.0, &self.timer_status).len();
            if key == Key::Text('y') {
                if prompt.painted != Some((geometry, count)) || geometry.0 < 32 || geometry.1 < 8 {
                    return Action::None;
                }
                let prompt = self
                    .enable_confirmation
                    .take()
                    .expect("painted activation approval");
                if let Some(draft) = &mut self.draft {
                    draft.reset_focus();
                }
                let mut change = prompt.change;
                if let Change::Enable { install_timer, .. } = &mut change {
                    *install_timer = true;
                }
                return Action::ActivateAutomationWithTimer {
                    endpoint: prompt.endpoint,
                    approval: Box::new(prompt.approval),
                    change,
                };
            }
            prompt.selected = match key {
                Key::Up | Key::BackTab | Key::Text('k') => prompt.selected.saturating_sub(1),
                Key::Down | Key::Tab | Key::Text('j') => prompt.selected + 1,
                Key::PageUp => prompt.selected.saturating_sub(budget),
                Key::PageDown => prompt.selected + budget,
                Key::Home => 0,
                Key::End => count.saturating_sub(1),
                _ => prompt.selected,
            }
            .min(count.saturating_sub(1));
            return Action::None;
        }
        if let Some(draft) = &mut self.draft
            && draft.convert_zone
        {
            if key == Key::Text('y') {
                draft.confirm_zone(geometry.0, &self.timer_status, self.detected.as_ref());
            } else {
                draft.update(
                    key,
                    geometry.0,
                    budget,
                    &self.timer_status,
                    self.detected.as_ref(),
                );
            }
            return Action::None;
        }
        if key == Key::CtrlT && self.draft.is_some() {
            return self.open_templates(true);
        }
        if key == Key::CtrlE && self.draft.is_some() {
            return self.save_draft_template();
        }
        if let Some(draft) = &mut self.draft {
            if key == Key::CtrlR {
                draft.preview = None;
                draft.preview_after = std::time::Instant::now();
                self.error.clear();
                return Action::None;
            }
            let field = draft
                .rows(geometry.0, &self.timer_status, self.detected.as_ref())
                .get(draft.focus)
                .and_then(|row| row.field);
            let invoke = matches!(key, Key::Enter | Key::Text(' '));
            let enable = key == Key::CtrlS || invoke && field == Some(Field::SaveEnable);
            let save = key == Key::CtrlD || invoke && field == Some(Field::SaveDraft);
            if enable || save {
                if geometry.0 < 32 || geometry.1 < 8 {
                    self.error = "Resize to 32×8 to save".into();
                } else {
                    match draft.change(enable.then_some(false)) {
                        Ok(change) => {
                            return Action::ChangeAutomation(change);
                        }
                        Err(error) => self.error = error,
                    }
                }
            } else {
                self.error.clear();
                draft.update(
                    key,
                    geometry.0,
                    budget,
                    &self.timer_status,
                    self.detected.as_ref(),
                );
            }
            return Action::None;
        }
        if let Some(archive) = self.archive.take() {
            if key == Key::Text('y')
                && archive.painted == Some(geometry)
                && geometry.0 >= 32
                && geometry.1 >= 8
            {
                return Action::ChangeAutomation(archive.change);
            }
            self.archive = Some(archive);
            return Action::None;
        }
        match (&self.records, key) {
            (Some(Records::List(_)), Key::Text('t')) => self.open_templates(false),
            (Some(Records::List(_)), Key::Text('i')) if self.can_offer_timer() => {
                self.timer_prompt = Some(TimerPrompt {
                    endpoint: self.timer_owner.clone().expect("qualified timer owner"),
                    status: self.timer_status.clone(),
                    painted: None,
                });
                self.selected = 0;
                self.error.clear();
                Action::None
            }
            (Some(Records::List(_)), Key::Text('n')) => {
                self.open_draft(Draft::new(None));
                Action::None
            }
            (Some(Records::Get(job)), Key::Text('e')) if job.state != "archived" => {
                self.open_draft(Draft::new(Some(job)));
                Action::None
            }
            (Some(Records::Get(job)), Key::Text('p')) if job.state == "paused" => {
                self.open_draft(Draft::new(Some(job)));
                Action::None
            }
            (Some(Records::Get(job)), key @ Key::Text('p' | 'x')) if job.state != "archived" => {
                let value = if key == Key::Text('x') {
                    State::Archived
                } else {
                    State::Paused
                };
                let change = Change::State {
                    id: job.id.clone(),
                    revision: job.revision_id.clone(),
                    expected: job.state.clone(),
                    generation: job.lifecycle_generation,
                    updated_at: job.updated_at,
                    value,
                };
                if key == Key::Text('x') {
                    self.archive = Some(ArchivePrompt {
                        name: job.name().to_owned(),
                        change,
                        painted: None,
                    });
                    Action::None
                } else if geometry.0 >= 32 && geometry.1 >= 8 {
                    Action::ChangeAutomation(change)
                } else {
                    self.error = "Resize to 32×8 to change automation state".into();
                    Action::None
                }
            }
            (Some(Records::Get(job)), key @ Key::Text('r' | 'R')) if job.state != "archived" => {
                if geometry.0 < 32 || geometry.1 < 8 {
                    self.error = "Resize to 32×8 to run an automation".into();
                    return Action::None;
                }
                let previous = if key == Key::Text('R') {
                    let Some(known) = self.manual.as_ref().filter(|run| !run.pending) else {
                        self.error = "Resolve the current run before starting another".into();
                        return Action::None;
                    };
                    Some(known.id.clone())
                } else {
                    None
                };
                Action::TriggerAutomation {
                    job: job.id.clone(),
                    intent: Manual::Run { previous },
                }
            }
            (Some(Records::List(_)), Key::Text('v')) => self.list(!self.archived),
            (Some(Records::List(_)), Key::Text('r')) => Action::Catalog(Read::List),
            (Some(Records::Get(job)), Key::Left | Key::Text('u')) => {
                self.list(job.state == "archived")
            }
            (_, Key::Text('u')) => Action::Catalog(Read::List),
            (Some(Records::List(_)), Key::Enter) => {
                let Some(id) = self
                    .visible_jobs()
                    .nth(self.selected)
                    .map(|job| job.id.clone())
                else {
                    return Action::None;
                };
                self.job.clone_from(&id);
                Action::Catalog(Read::Get { id })
            }
            (Some(Records::Get(job)), Key::Text('h')) => {
                Action::Catalog(Read::History { id: job.id.clone() })
            }
            (Some(Records::History(runs)), Key::Enter) if !runs.is_empty() => {
                self.run = runs.get(self.selected).cloned();
                Action::None
            }
            (Some(Records::History(_)), Key::Left) => Action::Catalog(Read::Get {
                id: self.job.clone(),
            }),
            (records, key) => {
                let count = match records {
                    Some(Records::List(_)) => self.visible_jobs().count(),
                    Some(Records::History(items)) => items.len(),
                    Some(Records::Get(job)) => self.detail_rows(job, geometry.0).len(),
                    _ => 0,
                };
                let step = self.body_capacity(geometry);
                self.selected = match key {
                    Key::Up | Key::BackTab | Key::Text('k') => self.selected.saturating_sub(1),
                    Key::Down | Key::Text('j') => self.selected.saturating_add(1),
                    Key::Tab => self.selected.saturating_add(1),
                    Key::PageUp => self.selected.saturating_sub(step),
                    Key::PageDown => self.selected.saturating_add(step),
                    Key::Home => 0,
                    Key::End => count.saturating_sub(1),
                    _ => self.selected,
                }
                .min(count.saturating_sub(1));
                if matches!(records, Some(Records::Get(_))) {
                    self.detail_top = self.detail_start(count, step);
                }
                Action::None
            }
        }
    }

    fn list_title(&self, cols: u16) -> String {
        let title = if !self.archived {
            "Automations"
        } else if cols < 32 {
            "Archived"
        } else {
            "Automations / Archived"
        };
        if self.timer_status.is_empty() {
            title.into()
        } else if cols < 42 {
            let state = self
                .timer_status
                .split_once(", ")
                .map_or("unknown", |(_, state)| state);
            format!("{title} · {state}")
        } else {
            format!("{title} · Timer {}", self.timer_status)
        }
    }

    fn detail_rows(&self, job: &Job, cols: u16) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.timer_status.is_empty() {
            lines.push(format!("Timer · {}", self.timer_status));
        }
        lines.extend([
            job.state.clone(),
            list_cadence(&job.spec.calendar),
            format!("Directory · {}", job.directory()),
            format!("Workspace · {}", job.spec.workspace),
            format!("Authority · {}", job.spec.authority),
            format!("Agent order · {}", job.agents().join(" → ")),
            String::new(),
        ]);
        lines.push(job.spec.prompt.clone());
        let width = usize::from(cols.saturating_sub(2).max(1));
        let mut rows = Vec::new();
        for line in lines.iter().flat_map(|text| text.split('\n')) {
            let mut cells = 0;
            let mut row = String::new();
            for cluster in line.graphemes(true) {
                if cluster == "\r" {
                    continue;
                }
                // The Go view expands tabs after measuring the logical row.
                let tab = cluster == "\t";
                let size = if tab { 0 } else { cluster.width() };
                if cells + size.max(usize::from(tab)) > width {
                    rows.push(std::mem::take(&mut row));
                    cells = 0;
                }
                if tab {
                    row.push_str("    ");
                } else {
                    row.extend(cluster.chars().map(terminal_char));
                }
                cells += size;
            }
            rows.push(row);
        }
        rows
    }

    fn detail_start(&self, count: usize, budget: usize) -> usize {
        let selected = self.selected.min(count.saturating_sub(1));
        self.detail_top
            .min(count.saturating_sub(budget))
            .min(selected)
            .max((selected + 1).saturating_sub(budget))
    }

    pub(super) fn view(&self, output: &mut String, cols: u16, rows: u16) {
        if let Some(picker) = &self.templates {
            if self.error.is_empty() {
                line(output, 1, cols, ACCENT, &truncation(&picker.title(), cols));
            } else {
                line(output, 1, cols, "\x1b[33m", &truncation(&self.error, cols));
            }
            picker.paint(output, cols, self.body_capacity((cols, rows)));
            self.footer(output, cols, rows);
            return;
        }
        if self.timer_prompt.is_some() || self.timer_installing.is_some() {
            let title = if self.timer_installing.is_some() {
                "Enable automation timer? · Loading"
            } else {
                "Enable automation timer?"
            };
            line(output, 1, cols, ACCENT, &truncation(title, cols));
            let budget = self.body_capacity((cols, rows));
            let start = (self.selected + 1).saturating_sub(budget);
            for (index, text) in timer_prompt_rows(cols).enumerate().skip(start).take(budget) {
                write_list_row(
                    output,
                    (index - start) as u16 + 2,
                    cols,
                    text,
                    self.selected == index,
                );
            }
            self.footer(output, cols, rows);
            return;
        }
        if let Some(run) = &self.run {
            form_header(output, cols, "Automation run");
            for (index, text) in [
                format!("Run · {}", run.id),
                format!("Status · {}", run.state),
                format!("Due · {}", run.due_at),
                run.detail.clone(),
            ]
            .into_iter()
            .take(self.body_capacity((cols, rows)))
            .enumerate()
            {
                line(output, index as u16 + 2, cols, "", &text);
            }
            self.footer(output, cols, rows);
            return;
        }
        if self.enabling.is_some() {
            form_header(output, cols, "Checking automation activation…");
            return;
        }
        if let Some(prompt) = &self.enable_confirmation {
            line(
                output,
                1,
                cols,
                ACCENT,
                &list_label("Save and enable automation?", cols.into()),
            );
            let budget = self.body_capacity((cols, rows));
            let top = prompt.top(budget);
            for (offset, text) in prompt
                .rows(cols, &self.timer_status)
                .iter()
                .skip(top)
                .take(budget)
                .enumerate()
            {
                write_list_row(
                    output,
                    offset as u16 + 2,
                    cols,
                    text,
                    top + offset == prompt.selected,
                );
            }
            self.footer(output, cols, rows);
            return;
        }
        if let Some(draft) = &self.draft {
            let budget = self.body_capacity((cols, rows));
            let items = draft.rows(cols, &self.timer_status, self.detected.as_ref());
            let (title, style) = if self.error.is_empty() {
                (draft.title(), ACCENT)
            } else {
                (self.error.as_str(), ERROR)
            };
            line(output, 1, cols, style, &list_label(title, cols.into()));
            let start = draft.start(items.len(), budget);
            for (offset, item) in items.iter().skip(start).take(budget).enumerate() {
                write_list_row(
                    output,
                    offset as u16 + 2,
                    cols,
                    &item.text,
                    start + offset == draft.focus,
                );
            }
            self.footer(output, cols, rows);
            return;
        }
        if let Some(archive) = &self.archive {
            let name = archive.name.replace('\n', " ");
            let title = truncation(&format!("Archive {name}?"), cols);
            line(output, 1, cols, ACCENT, &title);
            let explanation = truncation(
                "Future triggers stop. Run history stays available in Archived.",
                cols.saturating_sub(2),
            );
            spans(
                output,
                2,
                cols,
                &[(ACCENT, "▌".into()), (PLAIN, format!(" {explanation}"))],
            );
            self.footer(output, cols, rows);
            return;
        }
        match &self.records {
            Some(Records::List(_)) => {
                let title = self.list_title(cols);
                line(output, 1, cols, ACCENT, &truncation(&title, cols));
            }
            Some(Records::Get(job)) => {
                let title = list_label(&format!("Automations / {}", job.name()), cols.into());
                let _ = write!(output, "\x1b[1;1H{ACCENT}{title}{PLAIN}\x1b[K");
            }
            _ => form_header(output, cols, "Automations"),
        }
        let items = match &self.records {
            Some(Records::List(_)) => {
                let mut items: Vec<_> = self
                    .visible_jobs()
                    .map(|job| {
                        format!(
                            "{} · {} · {}",
                            job.state,
                            job.name(),
                            list_cadence(&job.spec.calendar)
                        )
                    })
                    .collect();
                if items.is_empty() {
                    items.push("No jobs in this view.".into());
                }
                items
            }
            Some(Records::Get(job)) => self.detail_rows(job, cols),
            Some(Records::History(runs)) if runs.is_empty() => {
                vec!["No runs for this automation".into()]
            }
            Some(Records::History(runs)) => runs
                .iter()
                .map(|run| format!("{} · {} · {}", run.due_at, run.state, run.detail))
                .collect(),
            None if self.error.is_empty() => vec!["Reading the automation catalog".into()],
            None => Vec::new(),
        };
        let capacity = self.body_capacity((cols, rows));
        let detail = matches!(&self.records, Some(Records::Get(_)));
        let list = matches!(&self.records, Some(Records::List(_)));
        let start = if detail {
            self.detail_start(items.len(), capacity)
        } else {
            (self.selected + 1).saturating_sub(capacity)
        };
        for (index, text) in items.iter().enumerate().skip(start).take(capacity) {
            let selected = index == self.selected.min(items.len().saturating_sub(1));
            let row = (index - start) as u16 + 2;
            if list && index > start {
                // Go advances from the terminal's actual wrapped row in the job list.
                output.push_str("\r\n");
                write_list_label(output, cols, text, selected);
            } else if detail || list {
                write_list_row(output, row, cols, text, selected);
            } else {
                let marker = if selected { "▌" } else { " " };
                line(output, row, cols, "", &format!("{marker} {text}"));
            }
        }
        if !self.error.is_empty() {
            line(output, 2, cols, "\x1b[33m", &self.error);
        }
        if let Some(run) = &self.manual
            && rows > 3
        {
            let label = if run.pending {
                "Run pending"
            } else {
                "Run recorded"
            };
            line(
                output,
                capacity as u16 + 1,
                cols,
                "\x1b[2m",
                &format!("{label} · {} · {}", run.id, run.state),
            );
        }
        self.footer(output, cols, rows);
    }
}

fn timer_prompt_rows(cols: u16) -> impl Iterator<Item = &'static str> {
    [
        "Install a per-user timer on this host.",
        "It checks for due jobs and launches eligible runs.",
    ]
    .into_iter()
    .flat_map(move |text| {
        text.as_bytes()
            .chunks(usize::from(cols.saturating_sub(2).max(1)))
    })
    .map(|row| std::str::from_utf8(row).expect("ASCII timer prompt"))
}

fn write_list_row(output: &mut String, row: u16, cols: u16, text: &str, selected: bool) {
    let _ = write!(output, "\x1b[{row};1H");
    write_list_label(output, cols, text, selected);
}

fn write_list_label(output: &mut String, cols: u16, text: &str, selected: bool) {
    let (style, marker) = if selected {
        (ACCENT, "▌")
    } else {
        (PLAIN, " ")
    };
    let label = list_label(text, usize::from(cols.saturating_sub(2)));
    // The bounded label goes straight to the terminal to preserve whole graphemes.
    let _ = write!(output, "{style}{marker}{PLAIN} {label}");
}

fn list_label(text: &str, columns: usize) -> String {
    if columns == 0 {
        return String::new();
    }
    let mut text: String = text.chars().map(terminal_char).collect();
    let mut width = 0;
    let mut ellipsis_at = 0;
    for (start, cluster) in text.grapheme_indices(true) {
        width += cluster.width();
        if width > columns {
            text.truncate(ellipsis_at);
            text.push('…');
            break;
        }
        if width < columns {
            ellipsis_at = start + cluster.len();
        }
    }
    text
}

fn list_cadence(calendar: &Calendar) -> String {
    let cadence = match calendar.kind.as_str() {
        "cron" => calendar.cron.clone(),
        "once" => format!("{} {}", calendar.date, calendar.time),
        "weekly" => format!("{} {}", calendar.weekday, calendar.time),
        kind => {
            let label = match kind {
                "daily" => "Daily",
                "weekdays" => "Weekdays",
                "" => "Choose",
                _ => kind,
            };
            format!("{label} {}", calendar.time)
        }
    };
    if calendar.time_zone == "host" {
        format!("{cadence} · Host wall time")
    } else {
        format!("{cadence} · {} (fixed)", calendar.time_zone)
    }
}

#[cfg(test)]
mod pointer_tests {
    use super::*;

    #[test]
    fn timer_install_requires_a_painted_confirmation_for_the_current_view() {
        let mut view = Automation {
            records: Some(Records::List(vec![])),
            timer_owner: Some("owner".into()),
            timer_status: "not installed, inactive".into(),
            ..Automation::default()
        };
        let wide = (80, 24);
        let compact = (40, 8);
        let tiny = (24, 4);
        assert!(view.buttons(wide).iter().any(|button| button.key == 'i'));
        assert!(matches!(view.update(Key::Text('i'), wide), Action::None));
        assert!(matches!(view.update(Key::Text('y'), wide), Action::None));
        view.note_confirmation_paint(wide);
        assert!(matches!(view.update(Key::Text('y'), compact), Action::None));
        view.note_confirmation_paint(tiny);
        assert!(matches!(view.update(Key::Text('y'), tiny), Action::None));

        view.disconnect_timer_owner();
        assert!(!view.confirmation_pending());
        assert!(!view.buttons(wide).iter().any(|button| button.key == 'i'));
        assert!(matches!(view.update(Key::Text('y'), compact), Action::None));

        view.expect_timer_status(1, Some("owner".into()));
        assert!(view.receive_timer_status(1, "not installed, inactive".into()));
        view.update(Key::Text('i'), compact);
        view.note_confirmation_paint(compact);
        let Action::InstallAutomationTimer { endpoint, status } =
            view.update(Key::Text('y'), compact)
        else {
            panic!("expected the painted timer confirmation to take effect");
        };
        assert_eq!(endpoint, "owner");
        assert_eq!(status, "not installed, inactive");
        assert!(matches!(view.update(Key::Text('y'), compact), Action::None));
        view.expect_timer_status(2, Some("owner".into()));
        assert!(view.receive_timer_status(2, "installed, active".into()));
        assert!(!view.buttons(compact).iter().any(|button| button.key == 'i'));
    }

    #[test]
    fn detail_keeps_prompt_paragraphs_and_reveals_the_selected_line() {
        let job: Job = serde_json::from_value(serde_json::json!({
            "id":"job","revision_id":"revision","state":"paused",
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
            "spec":{"name":"Fixture","directory":"/fixture","workspace":"directory",
                "authority":"agent-default","agents":["claude","codex"],
                "calendar":{"kind":"daily","time_zone":"UTC","time":"09:00"},
                "prompt":"A continuation that needs two labels.\r\n\nEnd\tmarker."}
        }))
        .unwrap();
        let mut view = Automation::default();
        view.expect_timer_status(1, Some("owner".into()));
        view.receive(Ok(Records::Get(Box::new(job.clone()))));
        assert!(view.receive_timer_status(1, "not installed, inactive".into()));
        assert!(
            !view
                .buttons((80, 24))
                .iter()
                .any(|button| button.key == 'i')
        );
        let expected = view.detail_rows(&job, 24);
        assert_eq!(
            expected[..3],
            ["Timer · not installed,", " inactive", "paused"]
        );
        assert_eq!(expected[expected.len() - 2..], ["", "End    marker."]);
        let geometry = (24, 8);
        let capacity = view.body_capacity(geometry);
        view.update(Key::End, geometry);
        let (top, _, _) = view.rows_at(geometry);
        assert_eq!(top, expected.len() - capacity);
        view.update(Key::BackTab, geometry);
        assert_eq!(view.selected, expected.len() - 2);
        assert_eq!(view.rows_at(geometry).0, top);
        view.update(Key::Home, geometry);
        assert_eq!(view.rows_at(geometry).0, 0);
    }

    #[test]
    fn timer_status_is_bound_to_the_latest_list_refresh() {
        let mut view = Automation {
            records: Some(Records::List(vec![])),
            ..Automation::default()
        };
        assert!(matches!(
            view.update(Key::Text('r'), (80, 24)),
            Action::Catalog(Read::List)
        ));
        view.expect_timer_status(1, None);
        view.expect_timer_status(2, None);
        assert!(!view.receive_timer_status(1, "not installed, inactive".into()));
        assert_eq!(view.list_title(80), "Automations");
        assert!(view.receive_timer_status(2, "installed, active".into()));
        assert_eq!(view.list_title(80), "Automations · Timer installed, active");
        assert_eq!(view.list_title(40), "Automations · active");
        view.archived = true;
        view.expect_timer_status(3, None);
        assert!(view.receive_timer_status(3, "status unavailable".into()));
        assert_eq!(
            view.list_title(80),
            "Automations / Archived · Timer status unavailable"
        );
        assert_eq!(view.list_title(40), "Automations / Archived · unknown");
        assert_eq!(view.list_title(30), "Archived · unknown");
    }

    #[test]
    fn list_paint_keeps_graphemes_whole_at_the_visible_boundary() {
        for (text, expected) in [
            ("👩‍💻👩‍💻x", "👩‍💻…"),
            ("🇺🇳🇺🇳x", "🇺🇳…"),
            ("e\u{301}e\u{301}xy", "e\u{301}e\u{301}…"),
            ("👩‍💻x", "👩‍💻x"),
            ("a\u{1b}\u{2067}", "a  "),
        ] {
            let mut output = String::new();
            write_list_row(&mut output, 2, 5, text, true);
            assert_eq!(output, format!("\x1b[2;1H{ACCENT}▌{PLAIN} {expected}"));
        }
    }

    #[test]
    fn list_continues_after_the_terminals_wrapped_row() {
        let first: Job = serde_json::from_value(serde_json::json!({
            "id":"amber","revision_id":"revision","state":"active",
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
            "spec":{"name":format!("Amber sequence {}", "👩‍💻".repeat(10))}
        }))
        .unwrap();
        let mut second = first.clone();
        second.id = "cedar".into();
        second.spec.name = "Cedar flag".into();
        let mut view = Automation::default();
        view.receive(Ok(Records::List(vec![first, second])));
        let mut terminal = String::new();
        view.view(&mut terminal, 40, 8);
        assert!(terminal.contains("👩‍💻…\r\n"));
        assert!(terminal.contains(&format!("\r\n{PLAIN} {PLAIN} active · Cedar flag")));
    }

    #[test]
    fn footer_activation_requires_the_same_position_and_viewport() {
        let mut view = Automation {
            records: Some(Records::List(vec![])),
            ..Automation::default()
        };
        let mouse = |action| Mouse {
            x: 2,
            y: 24,
            action,
        };
        assert_eq!(view.mouse(mouse(MouseAction::Press), (80, 24)), None);
        assert_eq!(view.mouse(mouse(MouseAction::Drag), (80, 24)), None);
        assert_eq!(view.mouse(mouse(MouseAction::Release), (80, 24)), None);
        assert_eq!(view.mouse(mouse(MouseAction::Press), (80, 24)), None);
        assert_eq!(view.mouse(mouse(MouseAction::Release), (70, 24)), None);
        assert_eq!(view.mouse(mouse(MouseAction::Press), (80, 24)), None);
        let key = view.mouse(mouse(MouseAction::Release), (80, 24)).unwrap();
        assert_eq!(key, Key::Text('n'));
        view.update(key, (80, 24));
        assert!(view.draft.is_some());
    }

    #[test]
    fn wheel_moves_focused_draft_field() {
        let mut view = Automation::in_directory("/tmp");
        let wheel = Mouse {
            x: 4,
            y: 2,
            action: MouseAction::WheelDown,
        };
        let key = view.mouse(wheel, (40, 8)).unwrap();
        view.update(key, (40, 8));
        assert_eq!(view.draft.unwrap().focus, 1);
    }

    #[test]
    fn a_draft_keeps_the_catalog_owner_until_reopened() {
        let mut view = Automation {
            records: Some(Records::List(vec![])),
            ..Automation::default()
        };
        view.catalog_owner("original");
        view.update(Key::Text('n'), (80, 24));
        assert!(view.accepts_change_owner("original"));
        view.catalog_owner("replacement");
        assert!(!view.accepts_change_owner("replacement"));
        view.back(true);
        view.update(Key::Text('n'), (80, 24));
        assert!(view.accepts_change_owner("replacement"));
    }

    #[test]
    fn automation_edit_preserves_the_go_discord_destination() {
        let job: Job = serde_json::from_value(serde_json::json!({
            "id":"fixture","revision_id":"revision","state":"active",
            "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z",
            "spec":{"name":"Nightly fixture","directory":"/fixture","prompt":"Inspect the fixture",
                "discord_installation":"nightly-bot","discord_channel":"18446744073709551615"}
        }))
        .unwrap();
        let mut draft = Draft::new(Some(&job));
        draft.name.text.push_str(" revised");
        for enable in [None, Some(false)] {
            let updated = match draft.change(enable).unwrap() {
                Change::SaveDraft { spec, .. } | Change::SaveActive { spec, .. } => spec,
                _ => panic!("expected to save the existing job"),
            };
            assert_eq!(updated.name, "Nightly fixture revised");
            assert_eq!(updated.discord_installation, job.spec.discord_installation);
            assert_eq!(updated.discord_channel, job.spec.discord_channel);
        }
    }

    #[test]
    fn an_inline_timer_save_requires_the_painted_confirmation_at_current_geometry() {
        let directory = crate::test_temp::root().join(format!(
            "ac-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&directory).unwrap();
        let path = directory.join("s");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let owner = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            crate::ipc::wire::read_frame(&mut stream).unwrap();
            let hello =
                serde_json::json!({"op":"hello","protocol_version":1,"endpoint_id":"original"});
            crate::ipc::wire::write_frame(
                &mut stream,
                crate::ipc::wire::CONTROL,
                &serde_json::to_vec(&hello).unwrap(),
            )
            .unwrap();
        });
        let client = crate::ipc::Client::dial(&path, &[]).unwrap();
        owner.join().unwrap();
        let mut view = Automation::in_directory("/work");
        let change = Change::CreateEnabled {
            operation: "01JQXV79V2GH2FQPRJKA8FDAC7".into(),
            spec: Box::new(view.draft.as_ref().unwrap().spec()),
        };
        view.enable_confirmation = Some(EnablePrompt {
            change,
            endpoint: "original".into(),
            approval: TimerApproval {
                status: Some("not installed, inactive".into()),
                client,
            },
            selected: 0,
            painted: None,
        });
        let compact = (40, 8);
        let tiny = (24, 4);
        assert!(matches!(view.update(Key::Text('y'), compact), Action::None));
        view.note_confirmation_paint(compact);
        assert!(matches!(view.update(Key::Text('y'), tiny), Action::None));
        let Action::ActivateAutomationWithTimer {
            endpoint,
            approval,
            change,
        } = view.update(Key::Text('y'), compact)
        else {
            panic!("painted confirmation should authorize only its captured save");
        };
        assert_eq!(endpoint, "original");
        assert_eq!(approval.status.as_deref(), Some("not installed, inactive"));
        assert_eq!(approval.client.endpoint(), "original");
        assert!(
            matches!(change, Change::CreateEnabled { operation, .. } if operation == "01JQXV79V2GH2FQPRJKA8FDAC7")
        );
        assert!(matches!(view.update(Key::Text('y'), compact), Action::None));
        std::fs::remove_dir_all(directory).unwrap();
    }
}
