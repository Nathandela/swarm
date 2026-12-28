//! Read the last boot without blocking the roster. Every apply rechecks its receipt.
use super::{
    Action, Board, Client, FormViewport, Key, Modal, ROSTER_CAPS, Value, field, ipc,
    launch::{DIM, PLAIN, TITLE},
    line, resume,
};
use crate::supervisor::session::recovery::{self, Row};
use std::{io, path::Path, thread::JoinHandle};

pub(super) enum Result {
    Preview(io::Result<Vec<Row>>),
    Resume(Box<resume::Request>, io::Result<Value>),
    Batch(String),
}

#[derive(Default)]
pub(super) struct Work {
    preview: Option<JoinHandle<Result>>,
    open: bool,
    launch: Option<JoinHandle<Result>>,
    pub follow: bool,
}

impl Work {
    pub(super) fn scan(&mut self, client: &Client, open: bool) {
        self.open = open;
        if self.preview.is_some() || !client.supports(recovery::CAP) {
            return;
        }
        let endpoint = client.endpoint().to_owned();
        self.preview = Some(std::thread::spawn(move || {
            Result::Preview(ipc::state_path().and_then(|root| {
                if crate::supervisor::endpoint(&root.canonicalize()?) != endpoint {
                    return Err(io::Error::other("Recovery requires the local daemon"));
                }
                let mut rows = recovery::scan(&root, true, None)?;
                rows.retain(|r| {
                    !matches!(r.action, "skipped" | "running" | "managed" | "successor")
                });
                Ok(rows)
            }))
        }));
    }

    pub(super) fn begin(&mut self, action: Action, path: &Path, client: &Client) -> String {
        if self.launch.is_some() {
            return "Recovery in progress · please wait".into();
        }
        self.open = false;
        match action {
            Action::Resume(request) => {
                self.follow = true;
                let path = path.to_owned();
                let endpoint = client.endpoint().to_owned();
                let reliable = client.supports("owner-launch");
                self.launch = Some(std::thread::spawn(move || {
                    let reply = Client::dial(&path, ROSTER_CAPS).and_then(|mut client| {
                        if client.endpoint() != endpoint {
                            return Err(io::Error::other("Resume owner changed"));
                        }
                        let message = request.message();
                        if reliable {
                            ipc::resume::launch(
                                &mut client,
                                &ipc::spawn::new_id()?,
                                &message["launch"],
                            )
                        } else {
                            client.request_body(message, "launch")
                        }
                    });
                    Result::Resume(request, reply)
                }));
                "Resuming… · navigate to stay on the board".into()
            }
            Action::Recover(mut rows, dismiss) => {
                self.follow = false;
                self.launch = Some(std::thread::spawn(move || {
                    let mut completed = 0;
                    for row in &mut rows {
                        if crate::recovery::recover(row, None, false, dismiss) {
                            completed += 1;
                        }
                    }
                    let notice = if let Some(row) = rows
                        .iter()
                        .find(|r| r.action == "pending" || r.action == "failed")
                    {
                        format!("{completed}/{} complete · {}", rows.len(), row.next)
                    } else if dismiss {
                        "Dismissed · history kept".into()
                    } else {
                        format!("Reopened {completed} verified sessions · R review")
                    };
                    Result::Batch(notice)
                }));
                "Updating recovery…".into()
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn can_quit(&self, notice: &mut String) -> bool {
        const WARNING: &str =
            "Recovery in progress · quit again to leave unfinished work for later";
        if self.launch.is_none() || notice == WARNING {
            return true;
        }
        *notice = WARNING.into();
        false
    }

    pub(super) fn poll(&mut self) -> Option<Result> {
        let handle = if self.launch.as_ref().is_some_and(JoinHandle::is_finished) {
            self.launch.take()
        } else if self.preview.as_ref().is_some_and(JoinHandle::is_finished) {
            self.preview.take()
        } else {
            None
        }?;
        Some(handle.join().unwrap_or_else(|_| {
            Result::Batch("Recovery interrupted · check the roster before retrying".into())
        }))
    }
}

impl Board {
    pub(super) fn finish_recovery(
        &mut self,
        result: Result,
        work: &Work,
    ) -> Option<(String, String)> {
        match result {
            Result::Preview(Ok(rows)) if work.open && self.modal.is_none() => {
                self.notice.clear();
                if rows.is_empty() {
                    self.notice = "No interrupted sessions to review".into();
                } else {
                    self.modal = Some(Modal::Recovery(Review::new(rows)));
                }
            }
            Result::Preview(Ok(rows))
                if !rows.is_empty() && self.notice.is_empty() && self.modal.is_none() =>
            {
                let verified = rows.iter().filter(|r| r.action == "resume").count();
                self.notice = format!(
                    "R recovery · {verified} verified · {} for review",
                    rows.len() - verified
                );
            }
            Result::Preview(Ok(_)) => (),
            Result::Preview(Err(e)) => self.notice = format!("Recovery unavailable · {e}"),
            Result::Batch(notice) => self.notice = notice,
            Result::Resume(request, Ok(reply)) => {
                let session = &reply["session"];
                let id = field(session, "id");
                let name = field(session, "name");
                if work.follow
                    && self.modal.is_none()
                    && !id.is_empty()
                    && (self.selected == request.source.id || self.selected == id)
                    && self.by_id(id).is_some_and(super::running)
                {
                    self.notice.clear();
                    self.set_focus(super::Focus::Session(id.into()));
                    return Some((id.into(), name.into()));
                }
                self.notice = format!("Resumed {name} · open from the roster");
            }
            Result::Resume(request, Err(error)) => {
                if ipc::resume::pending(&error) || ipc::resume::existing(&error).is_some() {
                    self.notice = error.to_string();
                } else if !work.follow || self.modal.is_some() {
                    self.notice = format!("Resume · {error}");
                } else if let Some(choice) = error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<ipc::resume::Choice>())
                {
                    self.modal = Some(Modal::ChooseResume(Box::new(resume::Selection::new(
                        request.source,
                        choice.clone(),
                    ))));
                    self.notice.clear();
                } else {
                    self.resume_failed(*request, &error.to_string());
                }
            }
        }
        None
    }
}

pub(super) struct Review {
    rows: Vec<Row>,
    selected: usize,
    confirm: Option<bool>,
    painted: Option<(u16, u16)>,
}

impl Review {
    fn new(rows: Vec<Row>) -> Self {
        Self {
            rows,
            selected: 0,
            confirm: None,
            painted: None,
        }
    }

    pub(super) fn current(&self) -> &Row {
        &self.rows[self.selected]
    }

    fn verified(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(|r| r.action == "resume")
    }

    fn readable(viewport: FormViewport<'_>) -> bool {
        viewport.geometry.0 >= 44 && viewport.body_rows() >= 7
    }

    pub(super) fn painted(&mut self, geometry: (u16, u16)) {
        self.painted = Some(geometry);
    }

    pub(super) fn update(&mut self, key: Key, viewport: FormViewport<'_>, online: bool) -> Action {
        if !online || !Self::readable(viewport) {
            return Action::None;
        }
        match key {
            Key::Up | Key::Text('k') => self.selected = self.selected.saturating_sub(1),
            Key::Down | Key::Text('j') => {
                self.selected = (self.selected + 1).min(self.rows.len() - 1)
            }
            Key::Text('v') if self.verified().next().is_some() => {
                self.confirm = Some(false);
                self.painted = None;
                return Action::None;
            }
            Key::Text('d')
                if !self.current().revision.is_empty()
                    && matches!(
                        self.current().action,
                        "resume" | "review" | "choose" | "repair"
                    ) =>
            {
                self.confirm = Some(true);
                self.painted = None;
                return Action::None;
            }
            Key::Text('y')
                if self.painted == Some(viewport.geometry)
                    && let Some(dismiss) = self.confirm =>
            {
                let rows = if dismiss {
                    vec![self.current().clone()]
                } else {
                    self.verified().cloned().collect()
                };
                return Action::Recover(rows, dismiss);
            }
            _ => (),
        }
        self.confirm = None;
        Action::None
    }

    pub(super) fn view(&self, out: &mut String, viewport: FormViewport<'_>) {
        let (cols, _) = viewport.geometry;
        if !Self::readable(viewport) {
            line(out, 1, cols, PLAIN, "Resize to review recovery");
            viewport.footer(out, "esc back");
            return;
        }
        let count = self.verified().count();
        let height = viewport.body_rows();
        let page = usize::from(height - 5);
        let top = (self.selected + 1).saturating_sub(page);
        super::form_header(
            out,
            cols,
            &format!(
                "After reboot · {count} verified · {} for review",
                self.rows.len() - count
            ),
        );
        for (i, row) in self.rows.iter().enumerate().skip(top).take(page) {
            let (mark, style) = if i == self.selected {
                ("›", TITLE)
            } else {
                (" ", PLAIN)
            };
            line(
                out,
                (i - top) as u16 + 3,
                cols,
                style,
                &format!("{mark} {:<7} {:<6} {}", row.action, row.agent, row.name),
            );
        }
        let row = self.current();
        line(out, height - 2, cols, DIM, &row.id);
        for (n, part) in super::session_form::word_wrap(&row.next, cols.saturating_sub(2))
            .iter()
            .take(2)
            .enumerate()
        {
            line(out, height - 1 + n as u16, cols, PLAIN, part);
        }
        match self.confirm {
            Some(false) => viewport.footer(out, &format!("y reopen {count} verified · esc cancel")),
            Some(true) => viewport.footer(out, "y dismiss · history kept · esc cancel"),
            None => viewport.footer(
                out,
                "↑/↓ · v reopen verified · enter locate · d dismiss · esc back",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Focus;
    use super::*;
    use serde_json::json;

    fn row(action: &'static str) -> Row {
        let mut row = Row::new(&json!({"id":format!("e/{action}"),"name":action,"agent":"codex"}));
        row.action = action;
        row.revision = "saved".into();
        row
    }

    #[test]
    fn only_painted_confirmations_reopen_verified_rows() {
        let geometry = (86, 20);
        let mut board = Board {
            can_recover: true,
            ..Board::default()
        };
        assert!(matches!(
            board.update(Key::Text('R'), geometry, true),
            Action::Review
        ));
        board.modal = Some(Modal::Recovery(Review::new(vec![
            row("resume"),
            row("review"),
            row("pending"),
            row("choose"),
        ])));
        let press = |b: &mut Board, c| b.update(Key::Text(c), geometry, true);
        press(&mut board, 'v');
        assert!(matches!(press(&mut board, 'y'), Action::None));
        press(&mut board, 'v');
        assert!(board.view(geometry).contains("reopen 1 verified"));
        let Some(Modal::Recovery(view)) = &mut board.modal else {
            panic!()
        };
        view.painted(geometry);
        let Action::Recover(rows, false) = press(&mut board, 'y') else {
            panic!()
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, "resume");
        board.modal = Some(Modal::Recovery(Review::new(vec![
            row("pending"),
            row("review"),
        ])));
        press(&mut board, 'd');
        assert!(!board.view(geometry).contains("y dismiss"));
        press(&mut board, 'j');
        press(&mut board, 'd');
        let Some(Modal::Recovery(view)) = &mut board.modal else {
            panic!()
        };
        view.painted(geometry);
        let Action::Recover(rows, true) = press(&mut board, 'y') else {
            panic!()
        };
        assert_eq!(rows[0].id, "e/review");
    }

    #[test]
    fn quitting_with_an_unreported_launch_requires_confirmation() {
        let mut work = Work::default();
        let mut notice = String::new();
        assert!(work.can_quit(&mut notice));
        work.launch = Some(std::thread::spawn(|| Result::Batch(String::new())));
        assert!(!work.can_quit(&mut notice));
        assert!(notice.contains("quit again"));
        assert!(work.can_quit(&mut notice));
        work.launch.take().unwrap().join().unwrap();
    }

    #[test]
    fn late_resume_never_steals_focus_from_another_terminal() {
        let source = json!({"id":"e/a","agent":"codex","name":"src"});
        let reply = json!({"session":{"id":"e/b","name":"target","status":{"Process":"running"}}});
        let done = || {
            Result::Resume(
                Box::new(resume::Request::original(
                    resume::Source::from_row(&source),
                    (90, 20),
                )),
                Ok(reply.clone()),
            )
        };
        let mut board = Board {
            rows: vec![reply["session"].clone()],
            ..Board::default()
        };
        board.set_focus(Focus::Session("e/b".into()));
        let mut work = Work::default();
        assert!(board.finish_recovery(done(), &work).is_none());
        work.follow = true;
        assert!(board.finish_recovery(done(), &work).is_some());
        board.set_focus(Focus::Session("e/elsewhere".into()));
        assert!(board.finish_recovery(done(), &work).is_none());
        assert_eq!(board.selected, "e/elsewhere");
    }
}
