//! Recovery proof belongs to one attempt, independently of a daemon or a terminal.
use super::super::{State, project_sessions};
use super::*;
use std::{collections::BTreeMap, sync::Arc};

type Sessions = BTreeMap<String, Arc<Session>>;
mod attempt;
mod boots;
pub(crate) mod carry;
pub(in crate::supervisor) use boots::Boots;

fn optional(path: &Path) -> io::Result<Value> {
    match runtime::read_json(path) {
        Ok(value) if value.is_object() => Ok(value),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        _ => Err(io::Error::other("unreadable recovery receipt")),
    }
}

pub(crate) const CAP: &str = "recovery-v1";

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct Row {
    pub id: String,
    pub name: String,
    pub agent: String,
    pub action: &'static str,
    pub reason: &'static str,
    pub next: String,
    pub revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice: Option<crate::ipc::resume::Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    #[serde(skip)]
    cwd: String,
}

impl Row {
    pub(crate) fn new(view: &Value) -> Self {
        Self {
            id: field(view, "id").into(),
            name: field(view, "name").into(),
            agent: field(view, "agent").into(),
            action: "review",
            reason: "unverified",
            next: String::new(),
            revision: String::new(),
            conversation: None,
            choice: None,
            operation_id: None,
            successor: None,
            cwd: field(view, "cwd").into(),
        }
    }

    fn decide(
        mut self,
        action: &'static str,
        reason: &'static str,
        next: impl Into<String>,
    ) -> Self {
        self.action = action;
        self.reason = reason;
        self.next = next.into();
        self
    }

    pub(crate) fn launch(&self) -> Value {
        json!({"agent":self.agent,"name":self.name,"cwd":self.cwd,
            "env":crate::environment::caller_launch_environment(&self.agent),"cols":100,"rows":30,
            "options":{"resume_from":self.id}})
    }

    pub(crate) fn existing(&mut self, prior: &crate::ipc::resume::Existing) {
        self.action = if prior.pending {
            "pending"
        } else {
            "successor"
        };
        self.reason = if prior.pending {
            "launch_unsettled"
        } else {
            "superseded"
        };
        self.operation_id = Some(prior.operation_id.clone());
        self.successor = Some(prior.successor.clone());
        self.next = prior.to_string();
    }

    pub(crate) fn actionable(&self) -> bool {
        matches!(self.action, "resume" | "review" | "choose")
    }
}

fn idle(agent: &str, observed: &Value) -> bool {
    let status = if agent == "codex"
        && !(observed["backend_available"] == true && observed["requests_available"] == true)
    {
        if observed["last_requests_verified"] != true {
            return false;
        }
        &observed["last_status"]
    } else {
        &observed["status"]
    };
    status["Process"] == "running"
        && status["Turn"] == "idle"
        && status["Interaction"] == "none"
        && ["Attention", "ObservationGap", "Failure"]
            .iter()
            .all(|key| status[*key].is_null() || status[*key] == false)
        && (agent != "codex"
            || observed["primary_changed"] != true && observed["side_chat"].is_null())
}

struct Inventory<'a> {
    sessions: &'a Sessions,
    boots: Boots,
    maintenance: Value,
    upgrade: bool,
}

impl<'a> Inventory<'a> {
    fn new(root: &'a Path, sessions: &'a Sessions) -> io::Result<Self> {
        Ok(Self {
            sessions,
            boots: Boots::read(root, sessions)?,
            maintenance: crate::refresh::records(
                root.parent()
                    .ok_or_else(|| io::Error::other("missing state root"))?,
            )?,
            upgrade: crate::upgrade::recovery_held()?,
        })
    }

    fn stopped_successors(&self, source: &str) -> io::Result<Vec<String>> {
        let mut stopped = Vec::new();
        for s in self
            .sessions
            .values()
            .filter(|s| s.ordinary_native && s.resumed_from.as_deref() == Some(source))
        {
            if s.owner_stopped()? {
                stopped.push(s.incarnation());
            }
        }
        Ok(stopped)
    }

    fn classify(
        &self,
        session: &Session,
        view: &Value,
        launch: &Value,
        explicit: bool,
    ) -> io::Result<Row> {
        let mut row = Row::new(view);
        let id = &session.id;
        let dir = &session.dir;
        let read = |name: &str| optional(&dir.join(name));
        let meta = read("session.json")?;
        let owner = read("owner.json")?;
        let observed = read("observation.json")?;
        let ready = read("ready.json")?;
        let authority_gap = read("claude-authority-unavailable.json")?;
        let exit = read("exit.json")?;
        let stop = read("stop-intent.json")?;
        let dismiss = read("recovery-dismissed.json")?;
        let maintenance = read("maintenance-stop.json")?;
        let claim = &self.maintenance["records"][id];
        let verified = self.boots.prior.get(id) == Some(&session.incarnation())
            && owner["boot_id"] == self.boots.prior_boot;
        let stop_pending = read("stop-pending.json")?;
        if meta["token"] != session.token
            || meta["id"] != *id
            || [
                &owner,
                &observed,
                &authority_gap,
                &ready,
                &exit,
                &stop,
                &stop_pending,
                &dismiss,
                &maintenance,
            ]
            .into_iter()
            .any(|value| !value.is_null() && value["token"] != session.token)
        {
            return Err(io::Error::other("inconsistent session identity"));
        }
        let stopped_successors = self.stopped_successors(&row.id)?;
        let evidence = json!([
            stopped_successors,
            meta,
            owner,
            observed,
            authority_gap,
            ready,
            exit,
            stop,
            stop_pending,
            dismiss,
            maintenance,
            claim,
            verified,
            view["id"],
            view["name"],
            view["tag"],
            view["superseded_by"],
            self.boots.boot_id,
            read("codex-thread-changed.json")?,
            read("claude-thread-changed.json")?,
            read("claude-authority.json")?,
            read("claude-native.json")?,
            read("codex-profile.json")?
        ]);
        row.revision = codex_receipt::hash(&evidence.to_string());
        // A shim can be starting before the roster has projected the successor.
        if let Some(prior) = self
            .sessions
            .values()
            .find_map(|s| s.previous_attempt(&row.id, None).filter(|p| p.pending))
        {
            row.existing(&prior);
            return Ok(row);
        }
        let winner = field(view, "superseded_by");
        if !winner.is_empty() {
            row.successor = Some(winner.into());
            return Ok(row.decide("successor", "superseded", "Use the latest session"));
        }
        if !ordinary_viewer(&meta)
            || !matches!(session.agent.as_str(), "codex" | "claude")
            || meta["provider"]["name"] != session.agent
            || view["roster_hidden"] == true
        {
            return Ok(row.decide(
                "managed",
                "provider_or_role",
                "Use the provider or the owning workflow",
            ));
        }
        if let Some(receipt) = session.attempt()? {
            if receipt["state"] == "failed" {
                return Ok(row.decide(
                    "skipped",
                    "launch_failed",
                    "Select the original retained session",
                ));
            }
            if receipt["state"] != "applied" {
                let operation = field(&receipt, "operation_id");
                row.operation_id = Some(operation.into());
                return Ok(row.decide(
                    "pending",
                    "launch_unsettled",
                    format!("Check swarm spawn --status {operation}"),
                ));
            }
        }
        if session.is_live() {
            if !authority_gap.is_null() {
                let help = if authority_gap["reason"] == "project_active_settings" {
                    "Claude is running with unverified project hooks or plugins. Review project settings before stopping."
                } else {
                    "Claude project settings could not be verified. Review the checkout before stopping."
                };
                return Ok(row.decide("held", "live_review", help));
            }
            if observed["primary_changed"] == true
                || !observed["side_chat"].is_null()
                || observed["backend_available"] == false
                || read("claude-thread-changed.json")?.is_object()
            {
                return Ok(row.decide(
                    "held",
                    "live_review",
                    "Inspect the live terminal and its current conversation",
                ));
            }
            return Ok(row.decide("running", "active", "Attach to the live session"));
        }
        let stopped = stop["reason"] == "owner" && !exit.is_null() && exit["shim_shutdown"] != true;
        if !explicit && (!dismiss.is_null() || stopped) {
            return Ok(row.decide(
                "skipped",
                if dismiss["reason"] == "successor_deleted" {
                    "successor_deleted"
                } else if !dismiss.is_null() {
                    "dismissed"
                } else {
                    "explicit_stop"
                },
                "Use r on the board for a deliberate reopen",
            ));
        }
        if self.upgrade
            || !maintenance.is_null()
            || matches!(
                field(claim, "state"),
                "claimed" | "waiting" | "blocked" | "pending"
            )
        {
            return Ok(row.decide(
                "held",
                "maintenance",
                "Finish the upgrade or native maintenance first",
            ));
        }
        if !exit.is_null() {
            session.exit()?;
            if exit["error"].is_string()
                || !explicit && exit["code"] == 0 && exit["shim_shutdown"] != true
            {
                return Ok(row.decide(
                    "skipped",
                    "ended",
                    "Use r on the board to reopen a completed session",
                ));
            }
        }
        if !writer_released(dir, &session.token).unwrap_or(false) {
            return Ok(row.decide(
                "held",
                "writer_unconfirmed",
                "Verify the old shim and provider have stopped",
            ));
        }
        if !session.effective.is_dir() {
            return Ok(row.decide(
                "repair",
                "checkout_missing",
                "Restore the checkout or relocate using r on the board",
            ));
        }
        let review = if !dismiss.is_null()
            || stopped
            || exit["code"] == 0 && exit["shim_shutdown"] != true
        {
            Some((
                "manual_reopen",
                "Previously stopped or dismissed. Confirm this conversation to reopen it.",
            ))
        } else if !stopped_successors.is_empty() {
            Some((
                "successor_stopped",
                "An owner stopped a later attempt. Confirm the original conversation before reopening.",
            ))
        } else if stop["reason"] == "upgrade" {
            Some(("upgrade_stop", "Inspect the upgrade carry before reopening"))
        } else if !stop.is_null() || !stop_pending.is_null() {
            Some((
                "uncertain_stop",
                "A stop was requested but its outcome is unclear",
            ))
        } else if !verified
            || !previous_boot(&owner)
            || owner["boot_id"] != meta["launch_boot"]
            || ready["schema"] != 1
            || ready["conversation"] != json!(session.reserved_conversation)
            || ready["boot_id"] != owner["boot_id"]
            || !ready["at"].is_string()
            || !exit.is_null() && exit["shim_shutdown"] != true
        {
            Some((
                "uncertain_stop",
                "Confirm this exact session before reopening",
            ))
        } else if !idle(&session.agent, &observed) {
            Some((
                "turn_or_approval",
                "Review the last turn and any unanswered request",
            ))
        } else if session.agent == "codex" && !observed["rollout"]["header"].is_string() {
            Some((
                "weak_history",
                "Review the history with no saved rollout anchor",
            ))
        } else {
            None
        };
        let checked = match session.agent.as_str() {
            "codex" => session.check_codex_resume(launch, &row.id, None, false),
            _ => session.check_claude_resume(launch, &row.id, false),
        };
        let checked = match checked {
            Ok(checked) => checked,
            Err(error) => {
                if let Some(choice) = error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<crate::ipc::resume::Choice>())
                {
                    row.revision = codex_receipt::hash(&json!([row.revision, choice]).to_string());
                    row.choice = Some(choice.clone());
                    let reason = match (choice.changed, choice.settings) {
                        (true, true) => "thread_and_settings",
                        (_, true) => "project_receipt_missing",
                        _ => "owner_choice",
                    };
                    let mut next = error.to_string();
                    if let Some((_, detail)) = review {
                        next.push_str(&format!(" {detail}"));
                    }
                    return Ok(row.decide("choose", reason, next));
                }
                if error.kind() == io::ErrorKind::ResourceBusy {
                    return Ok(row.decide("held", "another_writer", error.to_string()));
                }
                let detail = error.to_string();
                let reason = crate::ipc::resume::reason(&error);
                return Ok(row.decide("repair", reason, detail));
            }
        };
        let native = field(
            &checked.binding,
            if session.agent == "codex" {
                "thread"
            } else {
                "conversation_id"
            },
        );
        row.conversation = Some(native.into());
        let stamp = crate::ipc::resume::history_stamp(&checked.history.metadata()?);
        row.revision =
            codex_receipt::hash(&json!([row.revision, checked.binding, stamp]).to_string());
        if let Some(other) = self.sessions.values().find(|other| {
            other.id != *id
                && if session.agent == "codex" {
                    other.owns_codex_thread(native)
                } else {
                    other.owns_claude_conversation(native)
                }
        }) {
            let endpoint = field(view, "id").split_once('/').unwrap().0;
            row.successor = Some(format!("{endpoint}/{}", other.id));
            return Ok(row.decide(
                "held",
                "another_writer",
                "Inspect the other session before resuming",
            ));
        }
        if let Some((reason, next)) = review {
            return Ok(row.decide("review", reason, next));
        }
        Ok(row.decide(
            "resume",
            "verified",
            "Reopen the saved conversation without sending input",
        ))
    }
}

fn load_sessions(
    root: &Path,
    mut load: impl FnMut(PathBuf) -> io::Result<Session>,
) -> io::Result<(Sessions, Vec<String>)> {
    let mut sessions = Sessions::new();
    let mut unreadable = Vec::new();
    // Registration and deletion can race a preview. Rebuild the whole set once
    // so a just-published successor can still prevent a second writer.
    for _ in 0..2 {
        sessions.clear();
        unreadable.clear();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let Some(id) = entry
                .file_name()
                .to_str()
                .filter(|id| runtime::valid_id(id))
                .map(str::to_owned)
            else {
                continue;
            };
            match load(entry.path()) {
                Ok(session) => {
                    session.reconcile();
                    sessions.insert(id, Arc::new(session));
                }
                Err(_) => unreadable.push(id),
            }
        }

        if unreadable.is_empty() {
            break;
        }
    }
    Ok((sessions, unreadable))
}

/// No daemon, provider probe, repair, receipt write or directory creation on preview.
pub(crate) fn scan(state_root: &Path, last_boot: bool, only: Option<&str>) -> io::Result<Vec<Row>> {
    let root = state_root.join("rust-v1");
    if !root.try_exists()? {
        return Ok(Vec::new());
    }
    runtime::check_private_dir(&root)?;
    let endpoint = super::super::endpoint(&state_root.canonicalize()?);
    let (mut sessions, mut unreadable) = load_sessions(&root, Session::load)?;
    super::roster::link_imports(&mut sessions);
    let inventory = Inventory::new(&root, &sessions)?;
    let ordered: Vec<_> = sessions.values().cloned().collect();
    let mut views: Vec<_> = ordered.iter().map(|s| s.view(&endpoint)).collect();
    project_sessions(&endpoint, &ordered, &mut views);
    let mut result = Vec::new();
    unreadable.retain(|id| !inventory.boots.unpublished(&root.join(id), id));
    for (session, view) in ordered.iter().zip(&views) {
        if only.is_some_and(|selected| selected != view["id"]) {
            continue;
        }
        if last_boot
            && !inventory.boots.prior.contains_key(&session.id)
            && !inventory.boots.legacy.contains_key(&session.id)
        {
            continue;
        }
        let row = Row::new(view);
        let mut decision = inventory
            .classify(session, view, &row.launch(), !last_boot && only.is_some())
            .unwrap_or_else(|_| {
                row.decide(
                    "repair",
                    "invalid_evidence",
                    "Inspect the session receipts before reopening",
                )
            });
        if !unreadable.is_empty() && decision.actionable() {
            decision = decision.decide(
                "held",
                "incomplete_inventory",
                "Resolve unreadable session records first",
            );
        }
        result.push(decision);
    }
    for id in unreadable {
        let view = json!({"id":format!("{endpoint}/{id}")});
        if only.is_none_or(|selected| selected == view["id"]) {
            result.push(Row::new(&view).decide(
                "repair",
                "invalid_metadata",
                "Inspect the session record",
            ));
        }
    }
    result.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
    Ok(result)
}

impl Session {
    fn owner_stopped(&self) -> io::Result<bool> {
        let intent = optional(&self.dir.join("stop-intent.json"))?;
        let pending = optional(&self.dir.join("stop-pending.json"))?;
        if [&intent, &pending]
            .into_iter()
            .any(|r| !r.is_null() && r["token"] != self.token)
        {
            return Err(io::Error::other("invalid successor stop receipt"));
        }
        Ok(intent["reason"] == "owner" || !pending.is_null())
    }

    pub(in crate::supervisor) fn retire_predecessors(
        &self,
        endpoint: &str,
        sessions: &Sessions,
    ) -> io::Result<()> {
        // A failed launch did not replace the original. An explicit stop still wins.
        if !self.ordinary_native || self.launch_failed() && !self.owner_stopped()? {
            return Ok(());
        }
        for id in [
            self.resumed_from.as_deref(),
            self.lineage["also_resumed_from"].as_str(),
        ]
        .into_iter()
        .flatten()
        {
            let (ep, local) = id.split_once('/').unwrap_or((endpoint, id));
            if ep == endpoint
                && local != self.id
                && let Some(prior) = sessions.get(local)
                && prior.ordinary_native
                && prior.agent == self.agent
                && !prior.dir.join("recovery-dismissed.json").try_exists()?
            {
                prior.record_intent("recovery-dismissed.json", "successor_deleted", None)?;
            }
        }
        Ok(())
    }
}

impl State {
    pub(in crate::supervisor) fn prior_resume(
        &self,
        source: &str,
        hash: &str,
    ) -> Option<crate::ipc::resume::Existing> {
        let sessions = self.sessions.read().unwrap().clone();
        sessions
            .values()
            .find_map(|s| s.previous_attempt(source, Some(hash)))
    }

    /// The deletion gate is held. The launch gate still checks writer exclusion at reservation.
    pub(in crate::supervisor) fn check_preview(
        &self,
        source: &Session,
        launch: &Value,
        revision: &Value,
    ) -> io::Result<Row> {
        let gate = self.launch_gate.lock().unwrap();
        let sessions = self.sessions.read().unwrap().clone();
        let inventory = Inventory::new(&self.root, &sessions)?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .filter(|id| runtime::valid_id(id))
                && (!entry.file_type()?.is_dir()
                    || !sessions.contains_key(id)
                        && !inventory.boots.unpublished(&entry.path(), id))
            {
                return Err(io::Error::other(
                    "Incomplete session inventory. Inspect the session records.",
                ));
            }
        }
        drop(gate);
        let mut request = launch.clone();
        if let Some(options) = request["options"].as_object_mut() {
            options.shift_remove("resume_choice");
        }
        let id = format!("{}/{}", self.endpoint, source.id);
        let view = self
            .rows()
            .into_iter()
            .find(|view| view["id"] == id)
            .ok_or_else(|| io::Error::other("source no longer exists"))?;
        // Every apply refers to one exact source and its proof. Bulk previews omit
        // explicitly stopped sessions, so they never carry approval to reopen one.
        let row = inventory.classify(source, &view, &request, true)?;
        if row.revision.is_empty()
            || revision != &row.revision
            || launch["agent"] != source.agent
            || launch["options"]["resume_from"] != id
        {
            return Err(io::Error::other(
                "Recovery evidence changed. Refresh the preview.",
            ));
        }
        Ok(row)
    }

    pub(in crate::supervisor) fn dismiss(&self, request: &Value) -> io::Result<Value> {
        let _deletion = self.deletion_gate.lock().unwrap();
        let session = self.session(request)?;
        let row = self.check_preview(&session, &request["launch"], &request["revision"])?;
        if session.is_live() || !matches!(row.action, "review" | "repair" | "choose" | "resume") {
            return Err(io::Error::other(
                "only a retained stopped session can be dismissed",
            ));
        }
        session.record_intent("recovery-dismissed.json", "owner", None)?;
        Ok(json!({"op":"ok","session_id":row.id}))
    }
}

#[cfg(test)]
mod tests;
