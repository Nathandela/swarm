//! One owner-personal discussion on the native supervisor's exact manager binding.
pub(crate) mod recovery;
use super::config::{Config, invalid};
use super::controls::slots;
use super::receipt::{
    Inbox, Observation, PublicationClaimError, UNVERIFIED_REPLY, hash, publication_args,
    publication_nonce, verify_publication,
};
use super::rest::{Discord, Post};
use super::{
    controls::registration,
    receipt::{manager_notice, presentation},
};
use super::{
    mail_wake,
    manager::{Manager, ManagerSession},
};
use crate::{
    ipc::field,
    socket::DeadlineReader,
    supervisor::{mail_files::Captured, mail_store, runtime},
};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

pub(super) trait Audience {
    fn post_quiet(&self, cfg: &Config, nonce: &str, body: &str, files: &[Captured]) -> Post {
        self.post(cfg, nonce, body, None, files)
    }
    fn post_view(&self, _cfg: &Config, _nonce: &str, _payload: &Value) -> Post {
        Post::Unconfirmed
    }
    fn late_read(
        &self,
        _cfg: &Config,
        _id: &str,
        _verify_dm: bool,
    ) -> std::sync::mpsc::Receiver<io::Result<Option<Value>>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        #[cfg(test)]
        let _ = tx.send(self.current(_cfg, _id));
        drop(tx);
        rx
    }
    fn proposal_post(
        &self,
        _cfg: &Config,
        _nonce: &str,
        _body: &str,
        _expires: u64,
    ) -> std::sync::mpsc::Receiver<Post> {
        std::sync::mpsc::sync_channel(1).1
    }
    fn current(&self, cfg: &Config, id: &str) -> io::Result<Option<Value>>;
    fn verify(&self, cfg: &Config) -> io::Result<()>;
    fn admit(&self, cfg: &Config, inbox: &mut Inbox, source: &Value) -> io::Result<Option<Value>> {
        let saved = inbox.message(field(source, "id"));
        if saved["reply_target"].is_object() {
            return Ok(inbox
                .current_personal(saved, source, |id| self.current(cfg, id))?
                .then(|| saved.clone()));
        }
        if source["type"] == 19 {
            return Ok(None);
        }
        inbox.admit_personal(source, |id| self.current(cfg, id))
    }
    fn post(
        &self,
        cfg: &Config,
        nonce: &str,
        body: &str,
        recipient: Option<&str>,
        files: &[Captured],
    ) -> Post;
}

impl Audience for Discord {
    fn post_quiet(&self, cfg: &Config, nonce: &str, body: &str, files: &[Captured]) -> Post {
        Discord::post_quiet(self, cfg, nonce, body, files)
    }
    fn post_view(&self, cfg: &Config, nonce: &str, payload: &Value) -> Post {
        Discord::post_view(self, cfg, nonce, payload)
    }
    fn late_read(
        &self,
        cfg: &Config,
        id: &str,
        verify_dm: bool,
    ) -> std::sync::mpsc::Receiver<io::Result<Option<Value>>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let (self_owned, cfg, id) = (self.clone(), cfg.clone(), id.to_owned());
        std::thread::spawn(move || {
            let _ = tx.send(if verify_dm {
                self_owned.owner_message(&cfg, &id)
            } else {
                self_owned.late_owner_message(&cfg, &id)
            });
        });
        rx
    }

    fn proposal_post(
        &self,
        cfg: &Config,
        nonce: &str,
        body: &str,
        expires: u64,
    ) -> std::sync::mpsc::Receiver<Post> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let (api, cfg, nonce, body) =
            (self.clone(), cfg.clone(), nonce.to_owned(), body.to_owned());
        std::thread::spawn(move || {
            if crate::ipc::spawn::now_ms() < expires {
                let _ = tx.send(api.post_publication(&cfg, &nonce, &body, &[]));
            }
        });
        rx
    }

    fn current(&self, cfg: &Config, id: &str) -> io::Result<Option<Value>> {
        self.owner_message(cfg, id)
    }

    fn verify(&self, cfg: &Config) -> io::Result<()> {
        self.verify_dm(cfg, None).map(|_| ())
    }

    fn post(
        &self,
        cfg: &Config,
        nonce: &str,
        body: &str,
        recipient: Option<&str>,
        files: &[Captured],
    ) -> Post {
        if recipient.is_some() {
            return Post::Unconfirmed;
        }
        self.post_publication(cfg, nonce, body, files)
    }
}

pub(super) fn enrolled_source(
    cfg: &Config,
    inbox: &mut Inbox,
    api: &impl Audience,
    input: &Value,
) -> io::Result<()> {
    let id = field(input, "source_id");
    let origin = &input["composer"]["origin"];
    let wake = &input["worker_wake"];
    let revision = if wake.is_null() {
        &origin["revision"]
    } else {
        &wake["owner_revision"]
    };
    if !super::config::snowflake(id) || origin["message_id"] != id || !revision.is_string() {
        return Err(invalid(
            "enrolled worker tools require a current Discord source card",
        ));
    }
    let fresh = api
        .current(cfg, id)?
        .ok_or_else(|| invalid("original enrolled worker source is no longer visible"))?;
    if fresh["id"] != id
        || fresh["author"]["id"] != origin["actor_id"]
        || fresh["channel_id"] != origin["channel_id"]
        || api.admit(cfg, inbox, &fresh)?.is_none_or(|receipt| {
            receipt["state"] != "accepted" || receipt["revision"] != *revision
        })
    {
        return Err(invalid("enrolled worker source or audience changed"));
    }
    Ok(())
}

pub(super) struct Dispatcher {
    pub(super) owner: Manager,
    slot_scope: Option<Value>,
    late: std::cell::RefCell<super::late_mail::Maintenance>,
    listener: UnixListener,
    /// The launch this place's configuration derives; only its provider may differ in custody.
    template: Value,
    launch: std::cell::RefCell<Value>,
    socket: PathBuf,
    socket_identity: (u64, u64),
    credential: String,
    mail_cursor: std::cell::Cell<u64>,
    send_cursor: std::cell::Cell<usize>,
    next_send: std::cell::Cell<Option<Instant>>,
    pub(super) send_issuer: std::cell::RefCell<Value>,
    #[cfg(test)]
    pub(super) lose_enrolled_ack: std::cell::Cell<bool>,
    #[cfg(test)]
    pub(super) reject_late_before_effect: std::cell::Cell<bool>,
    #[cfg(test)]
    pub(super) invalidate_late_before_effect: std::cell::Cell<bool>,
    idle_since: std::cell::Cell<Option<Instant>>,
    held_reason: std::cell::RefCell<String>,
    launch_hold: std::cell::Cell<Option<(&'static str, Option<u64>)>>,
    protocol_hold: std::cell::Cell<Option<&'static str>>,
    blocked_since: std::cell::Cell<Option<Instant>>,
    /// Refusals since a dispatcher last took an input.
    refusals: std::cell::Cell<u32>,
    claude_hold: std::cell::Cell<Option<(crate::providers::claude_input::ManagerHold, Instant)>>,
    parked: std::cell::Cell<bool>,
    native_verified_at: std::cell::Cell<Option<u64>>,
    /// The message waiting on a dispatcher or permission, and since when.
    stalled: std::cell::RefCell<Option<(String, Instant)>>,
    released_pins: std::cell::RefCell<std::collections::HashSet<String>>,
    next_quiet_probe: std::cell::Cell<Option<Instant>>,
    next_choice_probe: std::cell::Cell<Option<Instant>>,
    quiet_cursor: std::cell::Cell<Option<(u64, u64)>>,
    reply_notice_cursor: std::cell::Cell<Option<(u64, u128)>>,
}

impl Dispatcher {
    /// The dispatcher, or the logged reason it is disabled.
    pub(super) fn open(cfg: &Config, place: &Path) -> io::Result<Result<Self, String>> {
        let slot_scope = slots::open_scope(cfg, place)?;
        let owner = Manager::new(cfg)?;
        if let Err(error) = owner.verify_supervisor() {
            return Ok(Err(format!("native dispatcher disabled: {error}")));
        }
        let dir = fs::canonicalize(place)?.join("manager-v1");
        runtime::private_dir(&dir)?;
        let auth = dir.join("bridge.auth");
        let credential = auth_file(&auth)?;
        let socket = dir.join("bridge.sock");
        runtime::reclaim_socket(&socket)?;
        let listener = runtime::bind(&socket)?;
        let meta = fs::symlink_metadata(&socket)?;
        let agent = match super::launch_agent(place, cfg) {
            Ok((agent, Some(refusal))) => {
                eprintln!(
                    "discord: manager {} cannot launch ({refusal}); launching fallback {agent}",
                    cfg.text("manager_cli")
                );
                agent
            }
            _ => cfg.text("manager_cli"),
        };
        let template = owner.launch_request(&socket, &auth, agent);
        let this = Self {
            owner,
            slot_scope,
            late: Default::default(),
            listener,
            launch: std::cell::RefCell::new(template.clone()),
            template,
            socket,
            credential,
            mail_cursor: std::cell::Cell::new(0),
            send_cursor: std::cell::Cell::new(0),
            next_send: std::cell::Cell::new(None),
            send_issuer: Default::default(),
            #[cfg(test)]
            lose_enrolled_ack: std::cell::Cell::new(false),
            #[cfg(test)]
            reject_late_before_effect: std::cell::Cell::new(false),
            #[cfg(test)]
            invalidate_late_before_effect: std::cell::Cell::new(false),
            idle_since: std::cell::Cell::new(None),
            held_reason: Default::default(),
            launch_hold: Default::default(),
            protocol_hold: Default::default(),
            blocked_since: Default::default(),
            refusals: Default::default(),
            claude_hold: Default::default(),
            native_verified_at: Default::default(),
            parked: Default::default(),
            stalled: Default::default(),
            released_pins: Default::default(),
            next_quiet_probe: std::cell::Cell::new(None),
            next_choice_probe: Default::default(),
            quiet_cursor: Default::default(),
            reply_notice_cursor: Default::default(),
            socket_identity: (meta.dev(), meta.ino()),
        };
        this.listener.set_nonblocking(true)?;
        Ok(Ok(this))
    }

    pub(super) fn start_send_authority(
        &self,
        cfg: &Config,
    ) -> io::Result<super::enrolled_worker::authority::Service> {
        let service = super::enrolled_worker::authority::Service::discord(&self.scope(cfg), cfg)?;
        self.send_issuer.replace(service.issuer().clone());
        Ok(service)
    }

    pub(super) fn launch(&self) -> Value {
        self.launch.borrow().clone()
    }

    pub(super) fn parked(&self) -> bool {
        self.parked.get()
    }
    pub(super) fn verified_at(&self) -> Option<u64> {
        self.native_verified_at.get()
    }
    pub(super) fn claude_hold(&self) -> Option<&'static str> {
        let (why, since) = self.claude_hold.get()?;
        // A newly opened tool call is ordinary work, including during first registration.
        if matches!(
            why,
            crate::providers::claude_input::ManagerHold::ToolClosurePending
                | crate::providers::claude_input::ManagerHold::OutcomePending
        ) && since.elapsed() < Duration::from_secs(60)
        {
            return None;
        }
        Some(why.as_str())
    }
    pub(super) fn held(&self) -> bool {
        self.launch_hold().is_some()
            || self.claude_hold().is_some()
            || !self.held_reason.borrow().is_empty()
    }

    /// Only a primary or team dispatcher can adopt a different provider.
    pub(super) fn adopt(&self, persisted: &Value) -> bool {
        let adopted = match &self.slot_scope {
            Some(scope) => slots::pinned(scope, persisted),
            None => adoptable(&self.template, &persisted["launch"]),
        };
        if adopted {
            self.launch.replace(persisted["launch"].clone());
        }
        adopted
    }

    pub(super) fn scope(&self, cfg: &Config) -> Value {
        if let Some(scope) = &self.slot_scope {
            return scope.clone();
        }
        let launch = self.launch();
        let agent = field(&launch, "agent").to_owned();
        let mut scope = json!({"launch":launch,"installation_id":cfg.text("installation_id"),
            "application_id":cfg.text("application_id"),"owner_id":cfg.text("owner_id"),
            "channel_id":self.owner.channel(),"supervisor_socket":cfg.text("daemon_socket")});
        if super::late_mail::configured(cfg, &agent) {
            scope["late_mail"] = json!(crate::supervisor::late_mail_peer::CAP);
        }
        if !self.owner.guild().is_empty() {
            scope["guild_id"] = json!(self.owner.guild());
        }
        if cfg.0["projects"].is_object() {
            scope["projects"] = cfg.0["projects"].clone();
        }
        scope
    }

    #[cfg(test)]
    pub(super) fn tick(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
    ) -> io::Result<()> {
        self.tick_calls(cfg, inbox, api, None)
    }

    pub(super) fn blocked(&self) -> bool {
        self.held()
            || self
                .blocked_since
                .get()
                .is_some_and(|since| since.elapsed() >= Duration::from_secs(60))
    }

    pub(super) fn tick_calls(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        calls: Option<(&Path, &super::call_runtime::Driver)>,
    ) -> io::Result<()> {
        self.tick_readouts(
            cfg,
            inbox,
            api,
            calls.map(|(place, driver)| (place, driver.readout.as_ref())),
        )
    }

    pub(super) fn tick_readouts(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        calls: Option<(&Path, &super::call_runtime::Readouts)>,
    ) -> io::Result<()> {
        inbox.ensure_healthy()?;
        let mut permission = false;
        self.parked.set(false);
        let result = self.advance(cfg, inbox, api, calls, &mut permission);
        self.protocol_hold.set(match &result {
            Err(error) if error.to_string() == super::config::INBOX_UPGRADE => {
                Some("supervisor_update")
            }
            Err(error) if crate::ipc::refused_with(error, crate::discord::SHIM_UPGRADE) => {
                Some("session_update")
            }
            _ => None,
        });
        inbox.ensure_healthy()?;
        let permission = permission && result.is_ok();
        let held = result.is_err()
            || inbox.manager_exit_held()
            || self.held()
            || inbox.manager()["input"].is_null();
        let noticed = notice_stall(
            cfg,
            inbox,
            api,
            &mut self.stalled.borrow_mut(),
            held,
            permission,
            |inbox, id| {
                inbox.stage_manager_notice(
                    id,
                    if permission {
                        "permission"
                    } else {
                        "unavailable"
                    },
                )
            },
        );
        result.and(noticed)
    }

    fn advance(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        calls: Option<(&Path, &super::call_runtime::Readouts)>,
        permission: &mut bool,
    ) -> io::Result<()> {
        self.serve_tool(cfg, inbox, api)?;
        if inbox.has_decisions()
            && self
                .next_choice_probe
                .get()
                .is_none_or(|due| Instant::now() >= due)
        {
            self.next_choice_probe
                .set(Some(Instant::now() + Duration::from_secs(5)));
            inbox.maintain_choices(cfg, &self.owner.mailbox_root()?, millis()?)?;
        }
        inbox.ensure_healthy()?;
        if let Err(error) = self.late.borrow_mut().tick(cfg, inbox, api, self)
            && !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::NotFound
            )
        {
            return Err(error);
        }
        inbox.ensure_healthy()?;
        if cfg.text("project_access") == "enrolled"
            && self
                .next_quiet_probe
                .get()
                .is_none_or(|at| Instant::now() >= at)
        {
            let launch = self.launch();
            let conversation = field(&launch["manager"], "conversation_id");
            let now = millis()?;
            if inbox.quiet_reply_due(conversation, now)
                || inbox.pending_unverified_reply(now, &mut None).is_some()
            {
                self.next_quiet_probe
                    .set(Some(Instant::now() + Duration::from_secs(2)));
                let mut cursor = self.quiet_cursor.get();
                let result = inbox.advance_completed_reply(
                    conversation,
                    now,
                    &mut cursor,
                    |inbox, source, revision| {
                        api.verify(cfg)?;
                        Self::publication_text_source(cfg, inbox, api, source, revision)
                    },
                    |session, source, action| {
                        self.owner.enrolled_reply_evidence(session, source, action)
                    },
                    millis,
                );
                self.quiet_cursor.set(cursor);
                result?;
                self.deliver_unverified_reply(cfg, inbox, api, millis()?)?;
            }
        }
        let mut state = inbox.manager().clone();
        if state.is_null() {
            if cfg.text("mode") == "personal"
                && (inbox.has_worker_work() || inbox.next_prepared().is_some())
            {
                self.owner.verify_supervisor()?;
            }
            if self.slot_scope.is_some() || inbox.next_prepared().is_none() {
                return Ok(());
            }
            state = json!({"generation":1, "launch_operation":operation("launch")?,
                "launch":self.launch(), "manager_cli":cfg.text("manager_cli")});
            inbox.set_manager(state.clone())?;
        }
        if !self.adopt(&state) || !state["generation"].as_u64().is_some_and(|n| n > 0) {
            return Err(invalid(
                "persisted native manager launch differs from this place",
            ));
        }
        if !state["retirement"].is_null() {
            return self.resume_parked(cfg, inbox, state, calls.is_some(), None);
        }
        if state["session"].is_null() {
            if self.slot_scope.is_some() && !state["voice_launch"].is_null() {
                return slots::recover(self, cfg, inbox, state);
            }
            let mut op = field(&state, "launch_operation").to_owned();
            let resume = (state["launch"]["agent"] == "codex"
                && state["resume_request"].is_object())
            .then_some(&state["launch"]);
            let status = self.owner.launch_status_for(&op, resume)?;
            let session = match field(&status, "state") {
                "applied" => status["session_id"].clone(),
                "unknown_operation" => {
                    if !state["resume_recovery"].is_null()
                        && !self.recheck_recovery(cfg, inbox, api, &state["resume_recovery"])?
                    {
                        return Ok(());
                    }
                    if let Some(after) = state["launch_after"].as_u64() {
                        if millis()? < after {
                            self.report_hold(&format!(
                                "discord: dispatcher successor launch was refused; the next launch waits until {after}"
                            ));
                            return Ok(());
                        }
                        // The supervisor rejects an operation issued over an hour ago.
                        op = operation("launch")?;
                        state["launch_operation"] = json!(op);
                        if let Some(fields) = state.as_object_mut() {
                            fields.shift_remove("launch_after");
                        }
                        inbox.set_manager(state.clone())?;
                    }
                    match self
                        .owner
                        .launch(&op, &self.launch(), &state["resume_recovery"])
                    {
                        Ok(session) => session["id"].clone(),
                        Err(_) if !state["resume_recovery"].is_null() => {
                            return self.hold_launch("launch_unconfirmed", None);
                        }
                        // A full supervisor says nothing about the conversation. Keep it.
                        Err(err)
                            if crate::ipc::launch_refused(&err)
                                && err.to_string().contains(crate::supervisor::FULL) =>
                        {
                            state["launch_after"] =
                                json!(millis()?.saturating_add(CAPACITY_RETRY_MS));
                            inbox.set_manager(state)?;
                            self.report_hold(
                                "discord: dispatcher waits for a free session slot; stop an unused session to start it",
                            );
                            return Ok(());
                        }
                        Err(err)
                            if crate::ipc::launch_refused(&err)
                                && !state["resume_request"].is_null() =>
                        {
                            if state["launch"]["agent"] == "codex"
                                && crate::supervisor::manager::native_resume(&state).is_some()
                            {
                                return self.hold_launch("resume_unverified", None);
                            }
                            return self.refused_successor(cfg, inbox, state, err);
                        }
                        Err(err) => return Err(err),
                    }
                }
                "outcome_unknown" if resume.is_some() => {
                    return self.recover_resume(cfg, inbox, api, state, &status["manager_resume"]);
                }
                _ => return self.hold_launch("launch_unconfirmed", None),
            };
            if session.as_str().is_none_or(str::is_empty) {
                return Err(invalid("native manager launch lacks a scoped session"));
            }
            state["session"] = session;
            inbox.set_manager(state.clone())?;
            self.launch_hold.set(None);
        }
        let session = field(&state, "session").to_owned();
        let agent = field(&state["launch"], "agent");
        let row = match self.owner.session(&session, &state["binding"], agent) {
            Ok(ManagerSession::Running(row)) => {
                inbox.recheck_exited_manager_startup(None);
                row
            }
            Ok(ManagerSession::BoundExited | ManagerSession::StartupExited(_))
                if !state["resume_recovery"].is_null() =>
            {
                return self.hold_launch("recovery_exhausted", None);
            }
            Ok(ManagerSession::BoundExited) => return self.replace_exited(inbox, state),
            Ok(ManagerSession::StartupExited(instance)) => {
                let operation = field(&state, "launch_operation");
                let exact_pending = inbox.pending_startup_matches(&instance);
                let already_observed = inbox
                    .recheck_exited_manager_startup(exact_pending.then_some(instance.as_str()));
                if state["input"].is_null()
                    && exact_pending
                    && !already_observed
                    && self.owner.launch_status(operation).is_ok_and(|receipt| {
                        receipt["state"] == "applied" && receipt["session_id"] == session
                    })
                {
                    inbox.hold_exited_manager_startup(instance);
                    if mark_primary_failed(cfg, &mut state) {
                        inbox.set_manager(state)?;
                    }
                }
                return Ok(());
            }
            Err(err) if state["binding"].is_null() && err.kind() == io::ErrorKind::InvalidInput => {
                inbox.recheck_exited_manager_startup(None);
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let instance = field(&row["capabilities"], "session_instance").to_owned();
        if state["binding"].is_null() {
            if !inbox.pending_startup_matches(&instance) {
                return Err(invalid(
                    "pending dispatcher incarnation changed during startup",
                ));
            }
            if let Some(generation) = state["generation"].as_u64() {
                inbox.note_pending_roster(generation, &session, &instance);
            }
            if state["pending_manager_session"] != session
                || state["pending_manager_instance"] != instance
            {
                state["pending_manager_session"] = json!(session);
                state["pending_manager_instance"] = json!(instance);
                inbox.set_manager(state.clone())?;
            }
        }
        use crate::providers::claude_input::ManagerHold;
        let observation = self.owner.runtime(&session, &instance, &self.launch());
        let reason = if field(&state["launch"], "agent") == "claude" {
            match &observation {
                Ok(snapshot) if !snapshot["claude_hold"].is_null() => {
                    Some(ManagerHold::decode(snapshot))
                }
                Ok(_) => None,
                Err(err) => ManagerHold::from_error(err),
            }
        } else {
            None
        };
        if self.claude_hold.get().map(|(hold, _)| hold) != reason {
            self.claude_hold
                .set(reason.map(|hold| (hold, Instant::now())));
        }
        let status = match observation {
            Ok(status) => status,
            Err(error) if crate::ipc::refused_with(&error, crate::discord::SHIM_UPGRADE) => {
                return Err(error);
            }
            Err(error)
                if state["binding"].is_null()
                    && crate::ipc::refused_with(
                        &error,
                        crate::shim::manager_terminal::UNRESOLVED,
                    ) =>
            {
                return self
                    .activation_direct_input_hold(cfg, inbox, api, state, &session, &instance);
            }
            Err(error)
                if state["binding"].is_null()
                    || matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
            {
                if crate::ipc::refused_with(&error, crate::shim::manager_terminal::UNRESOLVED) {
                    self.report_hold(&format!(
                        "discord: dispatcher {session} holds Discord input behind unsent text typed into its terminal; open it in Swarm and press Enter (an empty Enter is enough)"
                    ));
                } else if !state["binding"].is_null() {
                    self.report_hold("discord: waiting for a current dispatcher snapshot");
                }
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        if !state["resume_recovery"].is_null()
            && !recovery::valid_successor(&state, &status["binding"])
        {
            return self.hold_launch("resume_unverified", None);
        }
        if state["binding"].is_null() {
            match activation_direct_input(&state, &status) {
                Some(true) => {
                    return self
                        .activation_direct_input_hold(cfg, inbox, api, state, &session, &instance);
                }
                None => return Ok(()),
                Some(false) => {}
            }
            state["binding"] = status["binding"].clone();
            if let Some(fields) = state.as_object_mut() {
                fields.shift_remove("pending_manager_session");
                fields.shift_remove("pending_manager_instance");
                fields.shift_remove("activation_hold");
            }
            inbox.set_manager(state.clone())?;
        }
        if state["binding"] != status["binding"] {
            return Err(invalid("native manager requires owner reconciliation"));
        }
        if !state["resume_recovery"].is_null()
            && (status["turn"]["externally_steered"] == true
                || status["provider_exhausted"] == true)
        {
            return self.hold_launch("recovery_exhausted", None);
        }
        if status["turn"]["externally_steered"] == true {
            return self.replace_steered(inbox, state, &status);
        }
        // The failure can be observed after its input retired, and only an answer disproves it.
        let refused = status["authentication_failed"] == true;
        if refused != (state["authentication_failed"] == true)
            && (refused || status["turn_succeeded"] == true)
        {
            state["authentication_failed"] = json!(refused);
            inbox.set_manager(state.clone())?;
        }
        self.native_verified_at
            .set(Some(crate::ipc::spawn::now_ms()));
        self.held_reason.borrow_mut().clear();
        let blocked = status["ready_for_input"] != true
            && matches!(field(&status["turn"], "state"), "idle" | "completed")
            && status["provider_exhausted"] != true;
        self.blocked_since
            .set(blocked.then(|| self.blocked_since.get().unwrap_or_else(Instant::now)));
        inbox.clear_exited_manager_hold();
        let late_wake = super::late_mail::late_note(&state["input"]["worker_wake"]);
        if late_wake
            && state["input"]["turn_id"].is_null()
            && self.reconcile_late(cfg, inbox, &mut state)?
        {
            return Ok(());
        }
        if status["provider_exhausted"] == true {
            return self.checkpoint_quota(inbox, state, &status);
        }
        self.advance_worker_send(cfg, inbox, api, &mut state)?;
        if !state["input"].is_null() {
            self.idle_since.set(None);
            let had_turn = !state["input"]["turn_id"].is_null();
            let input = &state["input"];
            let mut admission_refusal = None;
            if !late_wake
                && !had_turn
                && input["draft_retry"] != "prepared"
                && input["composer"]["manager_admission"]["binding"] == state["binding"]
                && let Ok(receipt) = self.owner.semantic_receipt(
                    field(input, "operation"),
                    field(&input["composer"], "session"),
                )
            {
                if inbox.consume_choice_refusal(&receipt)? {
                    return Ok(());
                }
                if exact_draft_refusal(input, &receipt) {
                    state["input"]["operation"] = json!(operation("semantic")?);
                    state["input"]["draft_retry"] = json!("prepared");
                    inbox.set_manager(state)?;
                    return Ok(());
                }
                if self.slot_scope.is_none() && never_submitted(input, &receipt) {
                    let issued = field(input, "operation").split(':').nth(1);
                    let issued = issued.and_then(|at| at.parse::<u64>().ok());
                    let refusals = self.refusals.get();
                    let wait = REFUSAL_RETRY_MS << refusals.min(6);
                    if millis()? < issued.unwrap_or_default().saturating_add(wait) {
                        return Ok(());
                    }
                    self.refusals.set(refusals.saturating_add(1));
                    return inbox.requeue_refused();
                }
                if self.slot_scope.is_some() || input["composer"]["origin"]["voice"].is_object() {
                    admission_refusal = Some(receipt);
                }
            }
            let observation = self.reconcile_input(inbox, &mut state)?;
            let phase = field(&observation, "state");
            let input = &state["input"];
            let retry_live_voice = if let Some(receipt) = admission_refusal {
                match consume_selected_refusal(
                    &self.scope(cfg),
                    inbox,
                    &state,
                    &receipt,
                    &observation,
                    calls,
                )? {
                    SelectedRefusal::Reconcile => false,
                    SelectedRefusal::Settled => return Ok(()),
                    SelectedRefusal::VerifyVoice => true,
                }
            } else {
                false
            };
            *permission = phase == "running"
                && row["status"]["Interaction"] == "permission"
                && input["worker_wake"].is_null()
                && input["composer"]["origin"]["voice"].is_null()
                && input["composer"]["origin"]["decision"].is_null()
                && input["final_nonce"].is_null();
            let observed_at = millis()?;
            if let Some((place, driver)) = calls
                && !had_turn
                && !state["input"]["turn_id"].is_null()
                && state["input"]["composer"]["origin"]["voice"].is_object()
                && super::call_runtime::verify_live(place, &state["input"]["composer"]["origin"])
                    .is_ok()
            {
                let origin = state["input"]["composer"]["origin"].clone();
                let _ = driver.try_send(super::call_runtime::Readout::Acknowledge(origin));
            }
            if !late_wake
                && phase == "unknown"
                && !state["input"]["worker_wake"].is_null()
                && state["input"]["draft_retry"] != "executing"
            {
                let input = &state["input"];
                let id = field(input, "source_id");
                let revision = &input["worker_wake"]["owner_revision"];
                let wake_key = field(&input["worker_wake"], "key").to_owned();
                let Some(current) = Self::mail_owner_current(cfg, inbox, api, id, revision)? else {
                    return Ok(());
                };
                let expired = input["draft_retry"].is_null()
                    && !crate::providers::codex_receipt::timely(field(input, "operation"));
                if !current || expired {
                    let _effect = match super::lock_manager_mail_effect(&self.scope(cfg)) {
                        Ok(lock) => lock,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                        Err(error) => return Err(error),
                    };
                    let observed = self.owner.input_status(&input["composer"])?;
                    if observed["state"] == "unknown"
                        && observed["external_input"]
                            == input["composer"]["manager_admission"]["expected_external_input"]
                        && field(&observed, "native_turn_id").is_empty()
                    {
                        if !current {
                            inbox.withdraw(id)?;
                        } else if let Some(wakes) = state["worker_wakes"].as_object_mut() {
                            wakes.shift_remove(&wake_key);
                        }
                        state["input"] = Value::Null;
                        inbox.set_manager(state)?;
                    }
                    return Ok(());
                }
                if status["ready_for_input"] == true && input["draft_retry"].is_null() {
                    // The shim serializes native preparation with cancellation.
                    let _ = self
                        .owner
                        .send(field(input, "operation"), &input["composer"]);
                }
            }
            if !late_wake
                && phase == "unknown"
                && status["ready_for_input"] == true
                && (retry_live_voice || state["input"]["draft_retry"] == "prepared")
                && (self.slot_scope.is_none() || observation["native_turn_id"] == "")
            {
                let input = &state["input"];
                let id = field(input, "source_id");
                let origin = &input["composer"]["origin"];
                let mut native = self.owner.dial()?;
                if input["worker_wake"].is_null() {
                    if origin["decision"].is_object() {
                        if let Err(err) = inbox
                            .choice_current(cfg, inbox.message(id), |key| api.current(cfg, key))
                        {
                            return if err.kind() == io::ErrorKind::InvalidInput {
                                inbox.withdraw_draft_retry(id)
                            } else {
                                Err(err)
                            };
                        }
                    } else if origin["voice"].is_object() {
                        let Some((place, _)) = calls else {
                            return Ok(());
                        };
                        if super::call_runtime::verify_live(place, origin).is_err()
                            || api.verify(cfg).is_err()
                        {
                            return Ok(());
                        }
                    } else {
                        match Self::owner_source_current(
                            cfg,
                            inbox,
                            api,
                            id,
                            &origin["revision"],
                            "sending",
                        )? {
                            Some(true) => {}
                            Some(false) => return inbox.withdraw_draft_retry(id),
                            None => return Ok(()),
                        }
                    }
                }
                if let Some(scope) = &self.slot_scope {
                    super::controls::verify_selected(scope, &state["input"])?;
                }
                state = if retry_live_voice {
                    // A voice retry must never outlive its call as a queued draft.
                    state["input"]["operation"] = json!(operation("semantic")?);
                    state["input"]["draft_retry"] = json!("executing");
                    inbox.set_manager(state.clone())?;
                    state
                } else if origin["decision"].is_object() {
                    let generation =
                        match inbox.check_choice_cutover(&self.owner, inbox.message(id)) {
                            Ok(generation) => generation,
                            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                                return inbox.withdraw_draft_retry(id);
                            }
                            Err(error) => return Err(error),
                        };
                    let _grant =
                        registration::lock_presentation(inbox.place_dir(), cfg, generation)?;
                    inbox.begin_draft_retry(&state)?
                } else {
                    inbox.begin_draft_retry(&state)?
                };
                let input = &state["input"];
                // The renewed operation crosses this boundary once. Only another exact
                // durable pre-effect refusal can authorize another renewal.
                let _ =
                    self.owner
                        .send_on(&mut native, field(input, "operation"), &input["composer"]);
            }
            let publications = self.deliver(cfg, inbox, api, &state, observed_at)?;
            if phase == "completed"
                && can_retire_turn(
                    &status,
                    &observation,
                    !publications.is_empty(),
                    self.slot_scope.is_some() && calls.is_some(),
                )
                && publications.iter().all(|nonce| {
                    matches!(
                        field(&inbox.publication(nonce), "state"),
                        "sent" | "withdrawn" | "aggregated"
                    )
                })
            {
                let readout = calls.and_then(|(place, driver)| {
                    let input = &state["input"];
                    let origin = publication_origin(input);
                    let nonce = input["final_nonce"].as_str()?;
                    if !origin["voice"].is_object()
                        || !inbox.accepted_voice(field(input, "source_id"), origin)
                    {
                        return None;
                    }
                    let entry = inbox.publication(nonce);
                    let sentence = spoken_final(&entry)?;
                    Some((
                        place,
                        driver,
                        nonce.to_owned(),
                        origin.clone(),
                        sentence.to_owned(),
                    ))
                });
                if status["authentication_failed"] == true && publications.is_empty() {
                    let source = field(&state["input"], "source_id").to_owned();
                    inbox.stage_manager_notice(&source, "authentication")?;
                }
                inbox.retire_completed_input(
                    state,
                    &observation,
                    observed_at,
                    &publications,
                    cfg.text("project_access") == "enrolled" && status["native_cli"] == false,
                )?;
                // A failed retirement cannot cause the same answer to be spoken on retry.
                if let Some((place, driver, nonce, origin, sentence)) = readout
                    && super::call_runtime::verify_live(place, &origin).is_ok()
                {
                    let _ = driver.try_send(super::call_runtime::Readout::Publication(
                        nonce, origin, sentence,
                    ));
                }
                self.released_pins.borrow_mut().clear();
                let mut manager = inbox.manager().clone();
                if field(&manager["launch"], "agent") == cfg.text("manager_cli")
                    && let Some(fields) = manager.as_object_mut()
                    && fields.shift_remove("primary_failed").is_some()
                {
                    inbox.set_manager(manager)?;
                }
            }
            return Ok(());
        }
        if !state["resume_recovery"].is_null() {
            if status["ready_for_input"] != true {
                return Ok(());
            }
            if !self.recheck_recovery(cfg, inbox, api, &state["resume_recovery"])? {
                return Ok(());
            }
            let id = field(&state["resume_recovery"]["source"], "id").to_owned();
            let current = inbox.message(&id).clone();
            self.launch_hold.set(None);
            return self.dispatch(cfg, inbox, state, &status, &id, &current);
        }
        if state["handoff"].is_object() {
            return self.replay(cfg, inbox, api, state, &status);
        }
        let Some(input) = inbox
            .next_prepared()
            .or_else(|| calls.and_then(|_| inbox.prepared_voice()))
        else {
            self.wake_from_mail(cfg, inbox, api, state, &status)?;
            if self.slot_scope.is_some() && calls.is_some() {
                self.idle_since.set(None);
            } else if inbox.manager()["input"].is_null() {
                self.park_if_idle(cfg, inbox, &status)?;
            }
            return Ok(());
        };
        if status["ready_for_input"] != true
            || !matches!(field(&status["turn"], "state"), "idle" | "completed")
        {
            return Ok(());
        }
        self.idle_since.set(None);
        let voice = input["voice_origin"].is_object();
        let (id, current) = if input["decision_origin"].is_object() {
            let id = field(&input, "operation_id").to_owned();
            if let Err(err) = inbox.choice_current(cfg, &input, |key| api.current(cfg, key)) {
                return if err.kind() == io::ErrorKind::InvalidInput {
                    inbox.withdraw(&id)
                } else {
                    Err(err)
                };
            }
            (id, input)
        } else if voice {
            let id = field(&input, "operation_id").to_owned();
            let Some((place, _)) = calls else {
                return Ok(());
            };
            if super::call_runtime::verify_live(place, &input["voice_origin"]).is_err() {
                return inbox.withdraw(&id);
            }
            api.verify(cfg)?;
            (id, input)
        } else {
            let id = field(&input["route"], "message_id").to_owned();
            let Some(source) = api.current(cfg, &id)?.filter(|source| source["id"] == id) else {
                return inbox.withdraw(&id);
            };
            let Some(current) = api.admit(cfg, inbox, &source)? else {
                return inbox.withdraw(&id);
            };
            (id, current)
        };
        self.dispatch(cfg, inbox, state, &status, &id, &current)
    }

    /// Replay the input an exhausted predecessor accepted, once, while its source is current.
    fn replay(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        mut state: Value,
        status: &Value,
    ) -> io::Result<()> {
        if status["ready_for_input"] != true
            || !matches!(field(&status["turn"], "state"), "idle" | "completed")
        {
            return Ok(());
        }
        let id = field(&state["handoff"], "source_id").to_owned();
        let current = inbox.message(&id).clone();
        match Self::owner_source_current(cfg, inbox, api, &id, &current["revision"], "accepted")? {
            None => Ok(()),
            Some(true) => {
                self.idle_since.set(None);
                self.dispatch(cfg, inbox, state, status, &id, &current)
            }
            Some(false) => {
                if let Some(fields) = state.as_object_mut() {
                    fields.shift_remove("handoff");
                }
                inbox.set_manager(state)
            }
        }
    }

    fn has_personal_controls(cfg: &Config, inbox: &Inbox) -> bool {
        cfg.text("mode") == "personal"
            && registration::presentation_generation(inbox.place_dir(), cfg)
                .is_ok_and(|grant| grant.is_some())
    }

    fn dispatch(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        mut state: Value,
        status: &Value,
        id: &str,
        current: &Value,
    ) -> io::Result<()> {
        let voice = current["voice_origin"].is_object();
        let replay = state["handoff"].is_object();
        // An exhausted input that no longer fits its successor is not replayed.
        let refuse = |inbox: &mut Inbox, mut state: Value, reason: &str| {
            if !replay {
                return inbox.reject_manager_input(id, &current["revision"], reason);
            }
            if let Some(fields) = state.as_object_mut() {
                fields.shift_remove("handoff");
            }
            inbox.set_manager(state)
        };
        // Pin the negotiated peer across the durable cutover, including replay and voice.
        let mut native = self.owner.dial()?;
        let starting_prompt = crate::manager_prompt::load(&self.owner.mailbox_root()?)?;
        let provider = field(&status["binding"], "provider");
        let rendering_version = crate::manager_prompt::rendering_version(&status["binding"]);
        let body = field(current, "text");
        let budget = crate::manager_prompt::input_budget_version(
            provider,
            &starting_prompt,
            cfg.text("project_access") == "vm",
            rendering_version,
        );
        if body.len() > budget {
            return refuse(inbox, state, "manager input exceeds native dispatch limit");
        }
        if provider == "claude"
            && [body, starting_prompt.as_str()].iter().any(|text| {
                text.contains(crate::providers::codex_proof::claude::PREFIX) || text.contains('\0')
            })
        {
            return refuse(
                inbox,
                state,
                "manager input contains a reserved Claude envelope delimiter",
            );
        }
        // A fresh cross-provider successor hears of its predecessor with the first input it fits.
        let note = field(&state, "successor_note").to_owned();
        let note = if body.len() + crate::manager_prompt::note_len(&note) <= budget {
            note
        } else {
            String::new()
        };
        if state["resume_recovery"]["attempt"] == 2 && note.is_empty() {
            return self.hold_launch("resume_unverified", None);
        }
        let rendering_version = if !voice
            && current["decision_origin"].is_null()
            && Self::has_personal_controls(cfg, inbox)
        {
            crate::manager_prompt::with_controls(
                rendering_version,
                budget - body.len() - crate::manager_prompt::note_len(&note),
            )
        } else {
            rendering_version
        };
        let composer = self.owner.composer_noted(
            current,
            status,
            &starting_prompt,
            &note,
            rendering_version,
        )?;
        let semantic = operation("semantic")?;
        state["input"] = json!({"operation":semantic,"composer":composer,"source_id":id,"starting_prompt":starting_prompt,"rendering_version":rendering_version});
        if !note.is_empty() {
            state["input"]["successor_note"] = json!(note);
            if let Some(fields) = state.as_object_mut() {
                fields.shift_remove("successor_note");
            }
        }
        if !voice && cfg.text("project_access") == "enrolled" && status["native_cli"] == false {
            state["input"]["reply_admitted_at"] = json!(millis()?);
            // This enrolled-only input starts with complete coverage of the scoped worker tool boundary.
            state["input"]["worker_actions"] = json!({});
        }
        if let Some(scope) = &self.slot_scope {
            super::controls::verify_selected(scope, &state["input"])?;
        }
        if current["decision_origin"].is_object() {
            let generation = match inbox.check_choice_cutover(&self.owner, current) {
                Ok(generation) => generation,
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    return inbox.withdraw(id);
                }
                Err(error) => return Err(error),
            };
            let _grant = registration::lock_presentation(inbox.place_dir(), cfg, generation)?;
            inbox.cutover(id, field(current, "revision"), state)?;
        } else if replay {
            if let Some(fields) = state.as_object_mut() {
                fields.shift_remove("handoff");
            }
            inbox.replay_cutover(id, field(current, "revision"), state)?;
        } else {
            inbox.cutover(id, field(current, "revision"), state)?;
        }
        // Ambiguous sends are never retried. Only the native pre-effect authority refusal is safe.
        match self.owner.send_on(&mut native, &semantic, &composer) {
            Err(err) if voice && crate::ipc::refused_with(&err, super::call_runtime::WITHDRAWN) => {
                inbox.abort_voice(id)
            }
            Err(_) if voice => {
                eprintln!(
                    "discord: voice admission is unconfirmed; reconciling its original native nonce"
                );
                Ok(())
            }
            result => result,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_idle_elapsed(&self) {
        self.idle_since
            .set(Some(Instant::now() - Duration::from_secs(121)));
    }

    #[cfg(test)]
    pub(super) fn fixture_stall_elapsed(&self) {
        if let Some((_, since)) = self.stalled.borrow_mut().as_mut() {
            *since -= STALL_NOTICE_AFTER;
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_reply_clock(&self, now: Option<u64>) {
        TEST_MILLIS.with(|clock| clock.set(now));
        self.next_quiet_probe.set(None);
    }

    fn activation_direct_input_hold(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        mut state: Value,
        session: &str,
        instance: &str,
    ) -> io::Result<()> {
        let effect_uncertain = state["input"].is_object()
            && (state["input"]["turn_id"].is_string()
                || state["input"]["draft_retry"] == "executing"
                || state["input"]["draft_retry"].is_null());
        let source_id = if effect_uncertain {
            field(&state["input"], "source_id").to_owned()
        } else {
            inbox
                .next_prepared()
                .map(|row| field(&row["route"], "message_id").to_owned())
                .unwrap_or_default()
        };
        state["pending_manager_session"] = json!(session);
        state["pending_manager_instance"] = json!(instance);
        state["activation_hold"] = json!({
            "cause":"direct_input",
            "activation":true,
            "effect_uncertain":effect_uncertain,
            "source_id":source_id,
        });
        let Some(nonce) = inbox.stage_activation_notice(state, &source_id, session, instance)?
        else {
            return Ok(());
        };
        let entry = inbox.publication(&nonce);
        if entry["state"] != "prepared"
            || entry["retry_at"]
                .as_u64()
                .is_some_and(|retry| retry > millis().unwrap_or_default())
        {
            return Ok(());
        }
        let manager = inbox.manager().clone();
        match inbox.claim_publication(&nonce, &manager, &entry, |inbox| {
            self.activation_notice_source(cfg, inbox, api, &nonce, &entry)
        }) {
            Ok(()) => Self::post_claimed(cfg, inbox, api, &nonce, field(&entry, "body"), None, &[]),
            Err(PublicationClaimError::BeforeWrite(_)) => Ok(()),
            Err(PublicationClaimError::Commit(error)) => Err(error),
        }
    }

    fn activation_notice_source(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        nonce: &str,
        entry: &Value,
    ) -> io::Result<()> {
        crate::discord::receipt::verify_publication(nonce, entry)?;
        let proof = &entry["proof"];
        if inbox.manager()["activation_hold"]["cause"] != "direct_input"
            || inbox.manager()["activation_hold"]["notice_nonce"] != nonce
            || inbox.manager()["pending_manager_session"] != proof["session"]
            || inbox.manager()["pending_manager_instance"] != proof["session_instance"]
            || inbox.manager()["launch_operation"] != proof["activation_id"]
            || inbox.manager()["generation"] != proof["generation"]
            || inbox.manager()["activation_hold"]["source_id"] != proof["source_id"]
        {
            return Err(invalid(
                "activation notice is no longer bound to the held source",
            ));
        }
        api.verify(cfg)?;
        let source_id = field(proof, "source_id");
        let source = api
            .current(cfg, source_id)?
            .filter(|source| source["id"] == source_id)
            .ok_or_else(|| invalid("activation notice source is no longer visible"))?;
        let current = api
            .admit(cfg, inbox, &source)?
            .ok_or_else(|| invalid("activation notice source is no longer admitted"))?;
        if current["revision"] != proof["revision"]
            || !matches!(
                current["state"].as_str(),
                Some("prepared" | "sending" | "accepted")
            )
        {
            return Err(invalid("activation notice source changed before delivery"));
        }
        let manager = inbox.manager();
        let live = self.owner.runtime(
            field(proof, "session"),
            field(proof, "session_instance"),
            &self.launch(),
        );
        match live {
            Err(error)
                if crate::ipc::refused_with(&error, crate::shim::manager_terminal::UNRESOLVED) => {}
            Ok(live) if activation_direct_input(manager, &live) == Some(true) => {}
            _ => return Err(invalid("activation child hold cannot be freshly verified")),
        }
        Ok(())
    }

    fn park_if_idle(&self, cfg: &Config, inbox: &mut Inbox, status: &Value) -> io::Result<()> {
        if cfg.0["calls"].is_object() && self.slot_scope.is_none()
            || inbox.keeps_manager_for_controls(millis()?)
            || status["ready_for_input"] != true
            || status["turn"]["state"] != "completed"
            || inbox.manager()["worker_actions"]
                .as_object()
                .is_some_and(|actions| {
                    actions.values().any(|action| {
                        action["kind"] == "send"
                            && matches!(field(action, "state"), "queued" | "executing")
                    })
                })
            || status["binding"]["provider"] == "claude" && status["retirement_ready"] != true
        {
            self.idle_since.set(None);
            return Ok(());
        }
        let Some(since) = self.idle_since.get() else {
            self.idle_since.set(Some(Instant::now()));
            return Ok(());
        };
        if since.elapsed() < Duration::from_secs(120)
            || cfg.text("project_access") == "enrolled" && inbox.keeps_manager_for_reply(millis()?)
            || !self.owner.can_retire()
        {
            return Ok(());
        }
        self.checkpoint_retirement(inbox, inbox.manager().clone(), status, None)
    }

    /// Owner terminal input fences the manager's ledger for good. Once its own turn and
    /// tools are quiet and no Discord effect is in flight, resume the same native thread
    /// under a successor instead of holding Discord forever.
    fn replace_steered(&self, inbox: &mut Inbox, state: Value, status: &Value) -> io::Result<()> {
        self.idle_since.set(None);
        if status["binding"]["provider"] == "codex"
            && steered_replacement_ready(&state, status, inbox.pending_publications().is_empty())
            && self
                .owner
                .can_replace(crate::supervisor::manager::STEERED_RETIRE_CAP)
        {
            eprintln!(
                "discord: dispatcher {} was typed into directly; resuming its conversation under a successor",
                field(&state, "session")
            );
            return self.checkpoint_retirement(
                inbox,
                state,
                status,
                Some(crate::supervisor::manager::STEERED_REPLACEMENT),
            );
        }
        self.report_hold(&format!(
            "discord: dispatcher {} was typed into directly; Discord input waits until its turn and tools are quiet",
            field(&state, "session")
        ));
        Ok(())
    }

    /// The healthy provider a successor switches to, logging why it stays otherwise.
    /// After a refused launch only a failed primary moves.
    fn failover<'a>(
        &self,
        cfg: &'a Config,
        state: &Value,
        refused: bool,
    ) -> io::Result<Option<&'a str>> {
        if self.slot_scope.is_some() {
            return Ok(None);
        }
        let root = self.owner.mailbox_root()?;
        let healthy = |agent: &str| {
            crate::providers::saved_manager_health(agent, &root).is_ok_and(|(_, login)| login)
        };
        Ok(if refused {
            refused_successor_agent(cfg, state, healthy)
        } else {
            successor_agent(cfg, state, healthy)
        }
        .unwrap_or_else(|reason| {
            eprintln!(
                "discord: dispatcher successor stays on {}; configured {} {reason}",
                field(&state["launch"], "agent"),
                cfg.text("manager_cli")
            );
            None
        }))
    }

    /// A successor whose launch the supervisor refused starts a fresh conversation once, as Go
    /// reconstructs a failed resume. A refused fresh launch marks the primary failed and moves
    /// to a usable fallback, or waits out the backoff.
    fn refused_successor(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        mut state: Value,
        err: io::Error,
    ) -> io::Result<()> {
        if crate::supervisor::manager::native_resume(&state).is_none() {
            mark_primary_failed(cfg, &mut state);
            if let Some(agent) = self.failover(cfg, &state, true)? {
                eprintln!(
                    "discord: dispatcher successor launch was refused ({err}); launching {agent}"
                );
                land_successor(&mut state, &self.template, agent, cfg.text("manager_cli"));
                quota_handoff(&mut state, inbox);
                state["launch_operation"] = json!(operation("launch")?);
                inbox.set_manager(state)?;
                self.adopt(inbox.manager());
                return Ok(());
            }
            state["launch_after"] = json!(millis()?.saturating_add(REPLACEMENT_BACKOFF_MS));
            inbox.set_manager(state)?;
            return Err(err);
        }
        eprintln!(
            "discord: dispatcher successor could not resume its predecessor ({err}); starting a fresh conversation"
        );
        if let Some(note) =
            predecessor_note(&state["resume_request"], field(&state["launch"], "agent"))
        {
            state["successor_note"] = json!(note);
        }
        state["reconstruct"] = json!(true);
        quota_handoff(&mut state, inbox);
        state["launch_operation"] = json!(operation("launch")?);
        inbox.set_manager(state)
    }

    /// A bound dispatcher that stopped or was deleted cannot take Discord input again. Once
    /// the supervisor verifies its exit, resume its conversation under a successor.
    fn replace_exited(&self, inbox: &mut Inbox, mut state: Value) -> io::Result<()> {
        self.idle_since.set(None);
        // Only a send that may have crossed the network needs readback.
        if inbox.turn_publications(&state)?.iter().any(|nonce| {
            matches!(
                field(&inbox.publication(nonce), "state"),
                "sending" | "uncertain"
            )
        }) {
            inbox.hold_exited_manager();
            self.report_hold("discord: dispatcher exit awaits a publication receipt");
            return Ok(());
        }
        // A dispatcher that keeps stopping right after its replacement waits, as in Go.
        let previous = state["history"]
            .as_array()
            .and_then(|history| history.last());
        if let Some(at) = previous
            .filter(|entry| entry["replacement"] == crate::supervisor::manager::EXITED_REPLACEMENT)
            .and_then(|entry| entry["replaced_at"].as_u64())
        {
            let next = at.saturating_add(REPLACEMENT_BACKOFF_MS);
            if millis()? < next {
                self.report_hold(&format!(
                    "discord: dispatcher {} stopped soon after it replaced another; the next replacement waits until {next}",
                    field(&state, "session")
                ));
                return Ok(());
            }
        }
        if !self
            .owner
            .can_replace(crate::supervisor::manager::EXITED_RETIRE_CAP)
        {
            inbox.hold_exited_manager();
            return Ok(());
        }
        eprintln!(
            "discord: dispatcher {} stopped; resuming its conversation under a successor",
            field(&state, "session")
        );
        let input = &state["input"];
        if self.slot_scope.is_none() && input.is_object() {
            match self
                .owner
                .semantic_receipt(field(input, "operation"), field(&state, "session"))
            {
                Ok(receipt) if never_submitted(input, &receipt) => {
                    inbox.requeue_refused()?;
                    state = inbox.manager().clone();
                }
                Ok(_) => {}
                // Only a deleted dispatcher has no answer to give. Ask any other again.
                Err(err) if deleted_session(&err, field(&state, "session")) => {}
                Err(err) => return Err(err),
            }
        }
        // Its DM may be half answered: tell the owner rather than replay it.
        let interrupted = field(&state["input"], "source_id").to_owned();
        self.checkpoint_retirement(
            inbox,
            state,
            &json!({"turn":{"state":"unknown"}}),
            Some(crate::supervisor::manager::EXITED_REPLACEMENT),
        )?;
        if interrupted.is_empty() || presentation::answer_id(&interrupted) {
            return Ok(());
        }
        inbox.stage_manager_notice(&interrupted, "interrupted")
    }

    fn report_hold(&self, reason: &str) {
        let mut held = self.held_reason.borrow_mut();
        if *held != reason {
            eprintln!("{reason}");
            *held = reason.to_owned();
        }
    }

    fn checkpoint_quota(
        &self,
        inbox: &mut Inbox,
        mut state: Value,
        status: &Value,
    ) -> io::Result<()> {
        if self.slot_scope.is_some() {
            self.report_hold("discord: the discussion's selected provider is exhausted");
            return Ok(());
        }
        let turn = &status["turn"];
        let input = &state["input"];
        if !quota_input_settled(&state, turn) || !inbox.pending_publications().is_empty() {
            return Err(invalid(
                "Codex quota exhausted with unresolved dispatcher effects",
            ));
        }
        if status["retirement_ready"] != true || !self.owner.can_recover_quota() {
            return Err(invalid(
                "Codex quota exhausted without quiescent native retirement proof",
            ));
        }
        for action in state["worker_actions"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, action)| action)
            .filter(|action| action["kind"].is_null())
        {
            if self
                .owner
                .enrolled_worker(field(&state, "session"), action, false)?["state"]
                != "created"
            {
                return Err(invalid(
                    "Codex quota exhausted with an unconfirmed worker launch",
                ));
            }
        }
        if input.is_object() && input["turn_id"].is_null() {
            // Mark the original source accepted from the same correlated runtime proof.
            let source = field(input, "source_id").to_owned();
            state["input"]["turn_id"] = turn["native_turn_id"].clone();
            if state["input"]["worker_wake"].is_null() {
                inbox.settled_input(&source, state.clone())?;
            } else {
                inbox.set_manager(state.clone())?;
            }
        }
        self.checkpoint_retirement(
            inbox,
            state,
            status,
            Some(crate::supervisor::manager::QUOTA_REPLACEMENT),
        )
    }

    fn checkpoint_retirement(
        &self,
        inbox: &mut Inbox,
        mut state: Value,
        status: &Value,
        replacement: Option<&str>,
    ) -> io::Result<()> {
        let checkpoint = hash(&json!([
            state["binding"],
            state["generation"],
            status["turn"],
            operation("retire")?
        ]))?;
        let mut request = json!({"binding":state["binding"],"generation":state["generation"],
            "checkpoint":checkpoint,"expected_turn":status["turn"]});
        if let Some(reason) = replacement {
            request["replacement"] = json!(reason);
        }
        let id = crate::supervisor::manager::retirement_id(&request)?;
        state["retirement"] = json!({"operation_id":id,"request":request});
        if replacement.is_some() {
            state["retirement"]["exhausted_input"] = state["input"].take();
        }
        inbox.set_manager(state)
    }

    pub(super) fn pending_work(
        &self,
        cfg: &Config,
        inbox: &Inbox,
        binding: &Value,
    ) -> io::Result<bool> {
        let root = self.owner.supervisor_root()?;
        Ok(inbox.next_prepared().is_some()
            || !mail_store::pending(&root, field(binding, "conversation_id"), 0, |note| {
                inbox.worker_mail_anchor(binding, note).is_some()
                    && mail_wake::key(note)
                        .is_ok_and(|key| inbox.manager()["worker_wakes"][key].is_null())
            })?
            .is_empty()
            || self
                .late
                .borrow()
                .pending(cfg, &self.scope(cfg), inbox, &root, binding)?
                .next()
                .is_some())
    }

    pub(super) fn resume_parked(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        mut state: Value,
        voice: bool,
        start: Option<&crate::ipc::guarded::Guard>,
    ) -> io::Result<()> {
        let checkpoint = &state["retirement"];
        let request = &checkpoint["request"];
        if !state["binding"].is_object()
            || request["binding"] != state["binding"]
            || request["generation"] != state["generation"]
            || request["binding"]["session"] != state["session"]
            || checkpoint["operation_id"] != crate::supervisor::manager::retirement_id(request)?
        {
            return Err(invalid(
                "retirement no longer matches the active dispatcher",
            ));
        }
        let phase = self.owner.retirement(checkpoint, true)?;
        let quota =
            checkpoint["request"]["replacement"] == crate::supervisor::manager::QUOTA_REPLACEMENT;
        // A replacement never yields to queued input: its predecessor cannot take it.
        let replacement = !checkpoint["request"]["replacement"].is_null();
        if replacement && phase != "retired" {
            self.owner.retirement(checkpoint, false)?;
            return Ok(());
        }
        if request["replacement"] == crate::supervisor::manager::EXITED_REPLACEMENT {
            // Persist withdrawal before unpinning. A retry still has the exact exhausted turn.
            let order = inbox.withdraw_retired_publications(&state)?;
            let settled: Vec<_> = order
                .iter()
                .map(|nonce| (nonce.as_str(), inbox.publication(nonce)))
                .collect();
            self.release_settled_pins(&settled)?;
            self.released_pins.borrow_mut().clear();
        }
        if matches!(phase.as_str(), "prepared" | "uncertain") {
            let _ = self.owner.retirement(checkpoint, false);
            return Ok(());
        }
        let queued = start.is_some()
            || self.slot_scope.is_none()
                && (replacement || voice && inbox.prepared_voice().is_some())
            || self.pending_work(cfg, inbox, &state["binding"])?;
        if phase == "unknown" {
            if queued {
                let _effect = match super::lock_manager_mail_effect(&self.scope(cfg)) {
                    Ok(lock) => lock,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(error) => return Err(error),
                };
                if self.owner.retirement(checkpoint, true)? == "unknown" {
                    state["retirement"] = Value::Null;
                    self.idle_since.set(None);
                    inbox.set_manager(state)?;
                }
            } else {
                let _ = self.owner.retirement(checkpoint, false);
            }
            return Ok(());
        }
        if !queued {
            if phase == "retired" {
                self.parked.set(true);
                self.claude_hold.set(None);
                self.blocked_since.set(None);
                self.held_reason.borrow_mut().clear();
                self.native_verified_at
                    .set(Some(crate::ipc::spawn::now_ms()));
            }
            return Ok(());
        }
        self.claude_hold.set(None);
        self.blocked_since.set(None);
        let generation = state["generation"]
            .as_u64()
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| invalid("manager generation exceeded"))?;
        let previous = checkpoint["request"].clone();
        let mut retained = previous.clone();
        if quota {
            retained["exhausted_input"] = checkpoint["exhausted_input"].clone();
        }
        if previous["replacement"] == crate::supervisor::manager::EXITED_REPLACEMENT {
            retained["replaced_at"] = json!(millis()?);
        }
        let history = &mut state["history"];
        if history.is_null() {
            *history = json!([]);
        }
        history
            .as_array_mut()
            .ok_or_else(|| invalid("manager retirement history changed"))?
            .push(retained);
        state["generation"] = json!(generation);
        state["resume_request"] = previous;
        state["session"] = Value::Null;
        state["binding"] = Value::Null;
        state["retirement"] = Value::Null;
        state["launch_operation"] = json!(operation("launch")?);
        if let Some(fields) = state.as_object_mut() {
            fields.shift_remove("voice_launch");
            fields.shift_remove("reconstruct");
            fields.shift_remove("launch_after");
        }
        if let Some(scope) = &self.slot_scope {
            state["control_generation"] = scope["control_generation"].clone();
            state["slot_authority"] = scope["slot_authority"].clone();
        }
        if let Some(guard) = start {
            state["voice_launch"] = json!(guard);
            state["launch_operation"] = json!(guard.operation);
        }
        let active = field(&state["launch"], "agent").to_owned();
        if let Some(agent) = self.failover(cfg, &state, false)? {
            eprintln!("discord: dispatcher successor switches from {active} to {agent}");
            if let Some(note) = predecessor_note(&state["resume_request"], &active) {
                state["successor_note"] = json!(note);
            }
            land_successor(&mut state, &self.template, agent, cfg.text("manager_cli"));
        }
        quota_handoff(&mut state, inbox);
        self.idle_since.set(None);
        inbox.set_manager(state)?;
        self.adopt(inbox.manager());
        Ok(())
    }

    /// None is uncertain transport or a response without exact message coordinates.
    fn mail_owner_current(
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        id: &str,
        revision: &Value,
    ) -> io::Result<Option<bool>> {
        if super::call_origin::key(id) {
            if !inbox.matches_owner_admission(id, revision, "accepted") {
                return Ok(Some(false));
            }
            return Ok(api.verify(cfg).ok().map(|_| true));
        }
        Self::owner_source_current(cfg, inbox, api, id, revision, "accepted")
    }

    fn owner_source_current(
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        id: &str,
        revision: &Value,
        state: &str,
    ) -> io::Result<Option<bool>> {
        if !inbox.matches_owner_admission(id, revision, state) {
            return Ok(Some(false));
        }
        let source = match api.current(cfg, id) {
            Ok(Some(source)) => source,
            Ok(None) => return Ok(Some(false)),
            Err(_) => return Ok(None),
        };
        if source["id"] != id
            || !source["author"]["id"].is_string()
            || !source["content"].is_string()
            || !source["attachments"].is_array()
            || !source["type"].is_u64()
            || !(source["edited_timestamp"].is_null() || source["edited_timestamp"].is_string())
        {
            return Ok(None);
        }
        match api.admit(cfg, inbox, &source) {
            Ok(receipt) => Ok(Some(receipt.is_some_and(|current| {
                current["state"] == state && current["revision"] == *revision
            }))),
            // Exact scoped GET succeeded, but the retained revision conflicts with it.
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(Some(false)),
            Err(error) => Err(error),
        }
    }

    fn wake_from_mail(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        mut state: Value,
        status: &Value,
    ) -> io::Result<()> {
        if status["ready_for_input"] != true
            || !matches!(field(&status["turn"], "state"), "idle" | "completed")
        {
            return Ok(());
        }
        let root = self.owner.supervisor_root()?;
        let binding = &state["binding"];
        let notes = crate::supervisor::mail_store::pending(
            &root,
            field(binding, "conversation_id"),
            self.mail_cursor.get(),
            |note| {
                mail_wake::key(note).is_ok_and(|key| state["worker_wakes"][key].is_null())
                    && inbox.worker_mail_anchor(binding, note).is_some()
            },
        )?;
        if notes.is_empty() {
            self.mail_cursor.set(0);
        }
        let late = self
            .late
            .borrow()
            .pending(cfg, &self.scope(cfg), inbox, &root, binding)?;
        for note in notes.into_iter().chain(late) {
            let late = mail_store::late::is_attempt(field(&note, "Attempt"));
            if !late {
                self.mail_cursor.set(
                    note["Sequence"]
                        .as_u64()
                        .ok_or_else(|| invalid("invalid worker wake order"))?,
                );
            }
            let (id, accepted) = inbox
                .worker_mail_anchor(binding, &note)
                .ok_or_else(|| invalid("worker wake has no current owner anchor"))?;
            if !late {
                match Self::mail_owner_current(cfg, inbox, api, &id, &accepted["revision"])? {
                    Some(true) => {}
                    Some(false) => {
                        inbox.withdraw(&id)?;
                        continue;
                    }
                    None => continue,
                }
            }
            let key = mail_wake::key(&note)?;
            let accepted_revision = accepted["revision"].clone();
            let voice = accepted["voice_origin"].clone();
            let mut wake_input = accepted;
            wake_input
                .as_object_mut()
                .unwrap()
                .shift_remove("voice_origin");
            wake_input["operation_id"] = json!(format!("mail_{key}"));
            wake_input["revision"] = json!(key);
            let starting_prompt = crate::manager_prompt::load(&root)?;
            let rendering_version = crate::manager_prompt::rendering_version(binding);
            let rendering_version =
                if !late && !voice.is_object() && Self::has_personal_controls(cfg, inbox) {
                    crate::manager_prompt::with_controls(rendering_version, usize::MAX)
                } else {
                    rendering_version
                };
            wake_input["text"] = json!(mail_wake::text(
                &note,
                crate::manager_prompt::input_budget_version(
                    field(binding, "provider"),
                    &starting_prompt,
                    cfg.text("project_access") == "vm",
                    rendering_version,
                )
            )?);
            let mut composer = self.owner.composer_noted(
                &wake_input,
                status,
                &starting_prompt,
                "",
                rendering_version,
            )?;
            let semantic = operation("semantic")?;
            let mut wake = json!({"key":key,"binding":mail_wake::identity(&note),"id":note["ID"],"owner_revision":accepted_revision,
                "note_digest":mail_wake::note_digest(&note)?});
            if voice.is_object() {
                composer["origin"]["worker_wake"] = json!({"source_id":id,"key":key});
                wake["voice_origin"] = voice;
            }
            state["input"] = json!({"operation":semantic,"composer":composer,"source_id":id,"worker_wake":wake,"starting_prompt":starting_prompt,"rendering_version":rendering_version});
            let mut native = self.owner.dial()?;
            if let Some(scope) = &self.slot_scope {
                super::controls::verify_selected(scope, &state["input"])?;
            }
            if late {
                let scope = self.scope(cfg);
                let _effect = match super::lock_manager_mail_effect(&scope) {
                    Ok(lock) => lock,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(error) => return Err(error),
                };
                let _writer = match inbox.late_writer() {
                    Ok(lock) => lock,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                    Err(error) => return Err(error),
                };
                if super::late_mail::exact_note(inbox.late_data(), &scope, &root, &note).is_err() {
                    return Ok(());
                }
                inbox.set_manager_locked(state)?;
            } else {
                state["worker_wakes"][&key] = json!(true);
                inbox.set_manager(state)?;
            }
            #[cfg(test)]
            if late && self.invalidate_late_before_effect.replace(false) {
                let grant = mail_store::late::grant(&root, field(&note, "Attempt"))?;
                let source = grant["anchor"]["approval"]["reply"].as_str().unwrap_or(&id);
                inbox.invalidate_late(source)?;
            }
            #[cfg(test)]
            let _writer_probe = if late && self.reject_late_before_effect.replace(false) {
                Some(inbox.late_writer()?)
            } else {
                None
            };
            if self
                .owner
                .send_on(&mut native, &semantic, &composer)
                .is_err()
            {
                eprintln!("discord: worker mailbox wake awaits native admission reconciliation");
            }
            return Ok(());
        }
        Ok(())
    }

    fn reconcile_input(&self, inbox: &mut Inbox, state: &mut Value) -> io::Result<Value> {
        let input = &state["input"];
        let observation = self.owner.input_status(&input["composer"])?;
        if observation["external_input"]
            != input["composer"]["manager_admission"]["expected_external_input"]
        {
            return Err(invalid("native manager received external input"));
        }
        let phase = field(&observation, "state");
        if matches!(phase, "running" | "completed") {
            let native_turn = field(&observation, "native_turn_id");
            if native_turn.is_empty()
                || input["turn_id"]
                    .as_str()
                    .is_some_and(|id| id != native_turn)
            {
                return Err(invalid(
                    "native input observation changed its turn identity",
                ));
            }
            if input["turn_id"].is_null() {
                let id = field(input, "source_id").to_owned();
                state["input"]["turn_id"] = json!(native_turn);
                self.refusals.set(0);
                if state["input"]["worker_wake"].is_null() {
                    inbox.settled_input(&id, state.clone())?;
                } else {
                    inbox.set_manager(state.clone())?;
                }
            }
        }
        Ok(observation)
    }

    fn publication_recipient(
        cfg: &Config,
        api: &impl Audience,
        input: &Value,
        proof: &Value,
    ) -> io::Result<()> {
        let args = &proof["arguments"];
        let Some(recipient) = args["recipient_id"].as_str() else {
            return Ok(());
        };
        let refuse = || invalid("use a verified participant and their message ID in this thread");
        let route = super::team_thread::Route::configured(cfg)?.ok_or_else(refuse)?;
        let source_id = field(input, "source_id");
        let origin = &input["composer"]["origin"];
        if route.identity() != proof["audience"] || !super::config::snowflake(source_id) {
            return Err(refuse());
        }
        let id = match args["recipient_message_id"].as_str() {
            Some(id) => id,
            None if origin["actor_id"] == recipient && origin["message_id"] == source_id => {
                source_id
            }
            None => return Err(refuse()),
        };
        let message = api.current(cfg, id)?.ok_or_else(refuse)?;
        if !route.matches(&message)
            || message["id"] != id
            || message["author"]["id"] != recipient
            || !(super::team_thread::human(cfg, &message, true)
                || super::team_thread::trusted_webhook(cfg, &message))
        {
            return Err(refuse());
        }
        Ok(())
    }

    fn publication_source(
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        input: &Value,
    ) -> io::Result<()> {
        api.verify(cfg)?;
        let source_id = field(input, "source_id");
        let origin = &input["composer"]["origin"];
        if presentation::answer_id(source_id) {
            let row = inbox.message(source_id);
            if row["state"] != "accepted" || row["decision_origin"] != origin["decision"] {
                return Err(invalid("unconfirmed decision admission"));
            }
            inbox.choice_current(cfg, row, |key| api.current(cfg, key))?;
        } else if super::call_origin::key(source_id) {
            if !inbox.accepted_voice(source_id, publication_origin(input)) {
                return Err(invalid(
                    "publication requires the original accepted voice admission",
                ));
            }
        } else {
            let expected_revision = if input["worker_wake"].is_null() {
                &origin["revision"]
            } else {
                &input["worker_wake"]["owner_revision"]
            };
            Self::publication_text_source(cfg, inbox, api, source_id, expected_revision)?;
        }
        Ok(())
    }

    fn publication_text_source(
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        source_id: &str,
        expected_revision: &Value,
    ) -> io::Result<()> {
        if !inbox.matches_owner_admission(source_id, expected_revision, "accepted") {
            return Err(invalid(
                "publication requires the original accepted source revision",
            ));
        }
        let source = api
            .current(cfg, source_id)?
            .filter(|source| source["id"] == source_id)
            .ok_or_else(|| invalid("publication requires the original visible Discord source"))?;
        let current = api
            .admit(cfg, inbox, &source)?
            .filter(|receipt| receipt["state"] == "accepted")
            .ok_or_else(|| invalid("publication source no longer proves native admission"))?;
        if current["revision"] != *expected_revision {
            return Err(invalid("publication source changed after native admission"));
        }
        Ok(())
    }

    fn release_settled_pins(&self, entries: &[(&str, Value)]) -> io::Result<()> {
        let mut released = self.released_pins.borrow_mut();
        let mut batch = Vec::new();
        for (nonce, entry) in entries {
            let file_source = &entry["proof"]["file_source"];
            if !file_source.is_null() && !released.contains(*nonce) {
                verify_publication(nonce, entry)?;
                batch.push((file_source, *nonce));
            }
        }
        if !batch.is_empty() {
            mail_store::release_publications(&self.owner.supervisor_root()?, &batch)?;
            released.extend(batch.into_iter().map(|(_, nonce)| nonce.to_owned()));
        }
        Ok(())
    }

    fn deliver_unverified_reply(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        now: u64,
    ) -> io::Result<()> {
        if !inbox.pending_publications().is_empty() {
            return Ok(());
        }
        let mut cursor = self.reply_notice_cursor.get();
        let notice = inbox.pending_unverified_reply(now, &mut cursor);
        self.reply_notice_cursor.set(cursor);
        let Some((nonce, entry)) = notice else {
            return Ok(());
        };
        let source = field(&entry["proof"], "source_id");
        let revision = &entry["proof"]["revision"];
        let manager = inbox.manager().clone();
        match inbox.claim_publication(&nonce, &manager, &entry, |inbox| {
            let (completion, action) = inbox.unverified_reply_authority(&entry)?;
            let latest = self.owner.enrolled_reply_evidence(
                field(&completion["binding"], "session"),
                source,
                action,
            )?;
            if latest != entry["proof"]["worker"] {
                return Err(invalid("enrolled worker changed before notice delivery"));
            }
            api.verify(cfg)?;
            Self::publication_text_source(cfg, inbox, api, source, revision)
        }) {
            Ok(()) => Self::post_claimed(cfg, inbox, api, &nonce, UNVERIFIED_REPLY, None, &[]),
            Err(PublicationClaimError::BeforeWrite(_)) => Ok(()),
            Err(PublicationClaimError::Commit(error)) => Err(error),
        }
    }

    fn post_claimed(
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        nonce: &str,
        body: &str,
        recipient: Option<&str>,
        files: &[Captured],
    ) -> io::Result<()> {
        let entry = inbox.publication(nonce);
        let proof = &entry["proof"];
        let outcome = if proof["control"].is_object() {
            api.post_view(cfg, nonce, &presentation::payload(&entry)?)
        } else if cfg.text("mode") == "personal"
            && recipient.is_none()
            && (proof["arguments"]["final"] == false
                || proof["kind"] == "manager_notice" && !manager_notice::about_turn(proof)
                || proof["kind"] == "manager_activation_hold"
                || proof["kind"] == "unverified_reply")
        {
            api.post_quiet(cfg, nonce, body, files)
        } else {
            api.post(cfg, nonce, body, recipient, files)
        };
        match outcome {
            Post::Acknowledged(receipt)
                if receipt["nonce"] == nonce && inbox.observe(&receipt, Observation::Rest)? =>
            {
                Ok(())
            }
            Post::RateLimited(after) => {
                inbox.publication_state(nonce, "prepared", Some(millis()?.saturating_add(after)))
            }
            _ => inbox.publication_state(nonce, "uncertain", None),
        }
    }

    fn publication_authority(&self, input: &Value) -> io::Result<()> {
        let evidence = self.owner.input_status(&input["composer"])?;
        if evidence["native_turn_id"] != input["turn_id"]
            || evidence["external_input"]
                != input["composer"]["manager_admission"]["expected_external_input"]
            || !matches!(field(&evidence, "state"), "running" | "completed")
        {
            return Err(invalid(
                "native publication authority changed immediately before delivery",
            ));
        }
        Ok(())
    }

    fn deliver(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        state: &Value,
        now: u64,
    ) -> io::Result<Vec<String>> {
        let order = inbox.turn_publications(state)?;
        if inbox
            .pending_publications()
            .iter()
            .any(|nonce| !order.contains(nonce))
        {
            return Err(invalid(
                "queued publication is out of the current native input scope",
            ));
        }
        let mut sent = Vec::new();
        for nonce in &order {
            let entry = inbox.publication(nonce);
            if matches!(field(&entry, "state"), "aggregated" | "withdrawn") {
                continue;
            }
            if entry["state"] == "sent" {
                if !entry["proof"]["file_source"].is_null() {
                    sent.push((nonce.as_str(), entry));
                }
                continue;
            }
            // Recover confirmed pins before claiming another output's file capacity.
            self.release_settled_pins(&sent)?;
            sent.clear();
            let publication = &entry["proof"];
            match field(&entry, "state") {
                "prepared" if entry["retry_at"].as_u64().is_none_or(|at| now >= at) => {}
                _ => break,
            }
            let input = &state["input"];
            Self::publication_source(cfg, inbox, api, input)?;
            self.publication_authority(input)?;
            let body = field(&entry, "body");
            let file_source = &publication["file_source"];
            let (files, new_pin) = if file_source.is_null() {
                (Vec::new(), false)
            } else {
                let selected = &input["selected_note"];
                if selected["id"] != file_source["id"]
                    || selected["binding"] != file_source["binding"]
                    || !file_source["files"].as_array().is_some_and(|files| {
                        files.iter().all(|file| {
                            selected["files"]
                                .as_array()
                                .is_some_and(|known| known.contains(file))
                        })
                    })
                {
                    return Err(invalid(
                        "queued publication no longer matches the selected worker note",
                    ));
                }
                mail_store::pin_publication(&self.owner.supervisor_root()?, file_source, nonce)?
            };
            // Recheck after the supervisor, the mailbox, and the receipt writer have all returned.
            let claim = if publication["control"].is_object()
                || input["composer"]["origin"]["decision"].is_object()
            {
                let generation = if publication["control"].is_object() {
                    field(&publication["control"], "generation").to_owned()
                } else {
                    let nonce = field(&input["composer"]["origin"]["decision"], "nonce");
                    field(&inbox.publication(nonce)["proof"]["control"], "generation").to_owned()
                };
                // Keep the short grant guard only across the final nonblocking ledger compare and write.
                let mut guard = None;
                inbox.claim_publication(nonce, state, &entry, |inbox| {
                    Self::publication_source(cfg, inbox, api, input)?;
                    self.publication_authority(input)?;
                    inbox.recheck_publication_worker(&self.owner, input, publication)?;
                    guard = Some(registration::lock_presentation(
                        inbox.place_dir(),
                        cfg,
                        &generation,
                    )?);
                    inbox.verify_control_claim(nonce, &entry, &generation)
                })
            } else {
                inbox.claim_publication(nonce, state, &entry, |inbox| {
                    Self::publication_recipient(cfg, api, input, publication)?;
                    Self::publication_source(cfg, inbox, api, input)
                })
            };
            match claim {
                Ok(()) => {}
                Err(PublicationClaimError::Commit(error)) => return Err(error),
                Err(PublicationClaimError::BeforeWrite(error)) => {
                    if new_pin {
                        mail_store::release_publications(
                            &self.owner.supervisor_root()?,
                            &[(file_source, nonce)],
                        )
                        .map_err(|cleanup| {
                            io::Error::other(format!(
                                "{error}. Could not release the new file pin: {cleanup}"
                            ))
                        })?;
                    }
                    return Err(error);
                }
            }
            let recipient = publication["arguments"]["recipient_id"].as_str();
            Self::post_claimed(cfg, inbox, api, nonce, body, recipient, &files)?;
            if inbox.publication(nonce)["state"] != "sent" {
                break;
            }
            self.release_settled_pins(&[(nonce, entry)])?;
        }
        self.release_settled_pins(&sent)?;
        Ok(order)
    }

    fn serve_tool(&self, cfg: &Config, inbox: &mut Inbox, api: &impl Audience) -> io::Result<()> {
        let (mut stream, _) = match self.listener.accept() {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut late = false;
        let instance = field(&inbox.manager()["binding"], "session_instance");
        let key = crate::manager_mcp::proposal_key(&self.credential, instance);
        let result =
            read_rpc(&stream, &self.credential, Some(&key)).and_then(|(proposal, bytes)| {
                let request: Value = serde_json::from_slice(&bytes)?;
                if proposal {
                    late = true;
                    return Ok(match self.mailbox_request(cfg,inbox,&request) {
                    Ok(receipt)=>receipt,
                    Err(err) if err.kind()==io::ErrorKind::InvalidInput=>json!({"operation":request["operation"],"state":"refused","reason":err.to_string()}),
                    Err(_)=>json!({"operation":request["operation"],"state":"unconfirmed","reason":"check status with the same operation ID"}),
                });
                }
                late = request["call"]["name"] == "swarm_mailbox"
                    || super::late_mail::late_note(&inbox.manager()["input"]["worker_wake"])
                        && matches!(
                            field(&request["call"], "name"),
                            "swarm_read_note" | "swarm_reply"
                        );
                self.tool(cfg, inbox, api, &request)
            });
        let mut reply = match result {
            Ok(data) => json!({"data":data}),
            Err(err)
                if late
                    && matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::NotFound
                            | io::ErrorKind::Other
                    ) =>
            {
                json!({"data":{"state":"retryable","reason":"mailbox request not confirmed"}})
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::InvalidInput
                        | io::ErrorKind::InvalidData
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                json!({"error":"unconfirmed"})
            }
            Err(err) => return Err(err),
        };
        let mut body = serde_json::to_vec(&reply)?;
        if inbox.manager()["input"]["turn_id"].is_string()
            && inbox.manager()["input"]["waiting_notice_issued"] != true
            && inbox.next_prepared().is_some()
            && let Some(data) = reply.get_mut("data").and_then(Value::as_object_mut)
        {
            data.insert(
                "dispatcher_notice".into(),
                json!("A new Discord message is waiting. Finish this turn at the next safe point so it can be delivered."),
            );
            let with_notice = serde_json::to_vec(&reply)?;
            // Keep the optional hint within the existing bridge limit, including the HTTP header.
            if with_notice.len() + 128 <= crate::manager_mcp::BRIDGE_RESPONSE_LIMIT {
                let mut manager = inbox.manager().clone();
                manager["input"]["waiting_notice_issued"] = json!(true);
                match inbox.set_manager(manager) {
                    Ok(()) => body = with_notice,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .is_err()
        {
            // A departed MCP caller cannot withdraw a persisted tool operation.
            return Ok(());
        }
        let _ = write!(
            stream,
            "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .and_then(|_| stream.write_all(&body));
        Ok(())
    }

    fn advance_worker_send(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        state: &mut Value,
    ) -> io::Result<()> {
        if self.next_send.get().is_some_and(|at| Instant::now() < at) {
            return Ok(());
        }
        let Some(actions) = state["worker_actions"].as_object() else {
            return Ok(());
        };
        let keys = actions
            .iter()
            .filter_map(|(key, action)| {
                (action["kind"] == "send"
                    && matches!(field(action, "state"), "queued" | "executing"))
                .then_some(key.clone())
            })
            .collect::<Vec<_>>();
        if keys.is_empty() {
            return Ok(());
        }
        self.next_send
            .set(Some(Instant::now() + Duration::from_millis(300)));
        let current = self.send_cursor.get() % keys.len();
        self.send_cursor.set(current + 1);
        let key = &keys[current];
        let mut action = actions[key].clone();
        let session = field(state, "session").to_owned();
        if !crate::providers::codex_receipt::timely(field(&action, "operation_id")) {
            action["state"] = json!(if action["state"] == "executing" {
                "outcome_unknown"
            } else {
                "rejected"
            });
        } else if action["state"] == "executing" {
            if let Ok(result) = self.owner.enrolled_send(
                &mut self.owner.enrolled_client()?,
                &session,
                &action,
                false,
            ) {
                settle_worker_send(&mut action, result);
            }
        } else if action["binding"] != state["binding"] {
            action["state"] = json!("rejected");
        } else {
            let launch = &actions[field(&action["target"], "job")];
            let source =
                enrolled_source(cfg, inbox, api, &action["source_anchor"]).and_then(|_| {
                    if action["source_anchor"]["composer"]["origin"]
                        != launch["source_anchor"]["composer"]["origin"]
                    {
                        enrolled_source(cfg, inbox, api, &launch["source_anchor"])
                    } else {
                        Ok(())
                    }
                });
            match source {
                Ok(()) if self.send_issuer.borrow().is_object() => {
                    let mut client = self.owner.enrolled_client()?;
                    action["state"] = json!("executing");
                    action["issuer"] = self.send_issuer.borrow().clone();
                    #[cfg(test)]
                    super::enrolled_worker::authority::replace_fixture_issuer(
                        &self.socket,
                        &mut action["issuer"],
                    )?;
                    state["worker_actions"][key] = action.clone();
                    inbox.set_manager(state.clone())?;
                    if let Ok(result) =
                        self.owner
                            .enrolled_send(&mut client, &session, &action, true)
                    {
                        #[cfg(test)]
                        if result["state"] == "native_accepted"
                            && self.lose_enrolled_ack.replace(false)
                        {
                            return Ok(());
                        }
                        settle_worker_send(&mut action, result);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::InvalidInput => {
                    action["state"] = json!("rejected");
                }
                _ => {}
            }
        }
        if action != state["worker_actions"][key] {
            state["worker_actions"][key] = action;
            inbox.set_manager(state.clone())?;
        }
        Ok(())
    }

    fn enrolled_worker_tool(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        mut state: Value,
        call: &Value,
    ) -> io::Result<Value> {
        if cfg.text("project_access") == "vm" {
            return Err(invalid(
                "VM managers use their separately enrolled ordinary CLI",
            ));
        }
        let tool = field(call, "name");
        let input = &state["input"];
        let mut args = call["arguments"].clone();
        args.sort_all_objects();
        let proof =
            self.owner
                .prove_publication(&input["composer"], tool, &hash(&args)?, &call["meta"])?;
        if proof["native_turn_id"] != input["turn_id"] {
            return Err(invalid(
                "worker action must belong to the current native manager turn",
            ));
        }
        enrolled_source(cfg, inbox, api, input)?;
        let session = field(&state, "session").to_owned();
        if tool == "swarm_list" {
            return self.owner.enrolled_roster(&state["worker_actions"], &args);
        }
        if tool == "swarm_status" {
            let key = field(&args, "action_id");
            let action = &state["worker_actions"][key];
            if args.as_object().is_none_or(|object| object.len() != 1)
                || key.is_empty()
                || action.is_null()
            {
                return Err(invalid("unknown enrolled worker action reference"));
            }
            return if action["kind"] == "send" {
                Ok(enrolled_send_status(action))
            } else {
                self.owner.enrolled_worker(&session, action, false)
            };
        }
        if tool == "swarm_read" {
            let mut result = self.owner.enrolled_read(&session, call)?;
            let anchor = result
                .as_object_mut()
                .and_then(|result| result.remove("source_anchor"))
                .ok_or_else(|| invalid("worker read lacks the original task source"))?;
            if let Some(sent) = result
                .as_object_mut()
                .and_then(|result| result.remove("send_source_anchor"))
                && sent.is_object()
                && sent["composer"]["origin"] != anchor["composer"]["origin"]
                && sent["composer"]["origin"] != input["composer"]["origin"]
            {
                enrolled_source(cfg, inbox, api, &sent)?;
            }
            enrolled_source(cfg, inbox, api, &anchor)?;
            if anchor["composer"]["origin"] != input["composer"]["origin"] {
                enrolled_source(cfg, inbox, api, input)?;
            }
            return Ok(result);
        }
        if tool == "swarm_create" && !input["worker_wake"].is_null() {
            return Err(invalid(
                "worker creation requires a current human Discord admission",
            ));
        }
        let key = super::enrolled_worker::key(input, &args)?;
        let prior = &state["worker_actions"][&key];
        if !prior.is_null() {
            if prior["arguments"] != args {
                return Err(invalid(
                    "enrolled worker action already belongs to different arguments",
                ));
            }
            return if prior["kind"] == "send" && tool == "swarm_send" {
                Ok(enrolled_send_status(prior))
            } else if prior["kind"].is_null() && tool == "swarm_create" {
                self.owner.enrolled_worker(&session, prior, false)
            } else {
                Err(invalid("worker action ID belongs to another tool"))
            };
        }
        if state["worker_actions"]
            .as_object()
            .is_some_and(|actions| actions.len() >= 64)
        {
            return Err(invalid("enrolled worker action quota is full"));
        }
        let mut native_call = call.clone();
        native_call["arguments"] = args.clone();
        if tool == "swarm_send" {
            super::enrolled_worker::validate_send(&args)?;
            let launch = self
                .owner
                .enrolled_send_target(&state["worker_actions"], &args)?;
            enrolled_source(cfg, inbox, api, &launch["source_anchor"])?;
            let action = json!({
                "key":key,"kind":"send","state":"queued",
                "operation_id":crate::providers::codex_receipt::operation()?,
                "arguments":args,"call":native_call,
                "source_anchor":{"source_id":input["source_id"],
                    "composer":{"origin":input["composer"]["origin"]},
                    "worker_wake":input["worker_wake"]},
                "binding":input["composer"]["manager_admission"]["binding"],
                "native_proof":proof,
                "target":{"job":launch["key"],"attempt":launch["operation_id"],
                    "project":launch["arguments"]["cwd"]}
            });
            state["worker_actions"][&key] = action.clone();
            state["input"]["worker_actions"][&key] = action.clone();
            inbox.set_manager(state)?;
            return Ok(enrolled_send_status(&action));
        }
        let action = json!({"key":key,"operation_id":operation("launch")?,"arguments":args,
            "call":native_call,"source_anchor":{"source_id":input["source_id"],
                "composer":{"origin":input["composer"]["origin"]}}});
        super::enrolled_worker::launch(&self.scope(cfg), input, &action)?;
        state["worker_actions"][&key] = action.clone();
        state["input"]["worker_actions"][&key] = action.clone();
        inbox.set_manager(state)?;
        self.owner.enrolled_worker(&session, &action, true)
    }

    fn tool(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        request: &Value,
    ) -> io::Result<Value> {
        let mut state = inbox.manager().clone();
        if request.as_object().is_none_or(|object| object.len() != 4)
            || request["call"]
                .as_object()
                .is_none_or(|call| call.len() != 3)
            || request["version"] != 1
            || request["conversation_id"] != state["binding"]["conversation_id"]
            || request["session_id"] != field(&state, "session").rsplit('/').next().unwrap_or("")
            || state["input"].is_null()
            || !matches!(
                field(&request["call"], "name"),
                "publish"
                    | "swarm_read_note"
                    | "swarm_reply"
                    | "swarm_read_attachment"
                    | "swarm_mailbox"
                    | "swarm_create"
                    | "swarm_status"
                    | "swarm_list"
                    | "swarm_read"
                    | "swarm_send"
            )
        {
            return Err(invalid("unbound manager publication"));
        }
        if state["input"]["composer"]["origin"]["decision"].is_object()
            && !matches!(field(&request["call"], "name"), "publish" | "swarm_reply")
        {
            return Err(invalid(
                "an informational choice cannot authorize another manager tool",
            ));
        }
        if request["call"]["name"] == "swarm_mailbox" {
            return self.mailbox_tool(cfg, inbox, &request["call"]);
        }
        let mut early_publish = false;
        if state["input"]["turn_id"].is_null() {
            if super::late_mail::late_note(&state["input"]["worker_wake"]) {
                if self.reconcile_late(cfg, inbox, &mut state)? {
                    return Err(invalid("late note is awaiting exact native admission"));
                }
            } else {
                let observed = self.reconcile_input(inbox, &mut state)?;
                // Codex can invoke publish before its observer records the user message.
                // Only this call can wait for the existing native proof below.
                early_publish = observed["state"] == "prepared"
                    && state["binding"]["provider"] == "codex"
                    && request["call"]["name"] == "publish";
            }
        }
        let input = &state["input"];
        if !early_publish && !input["turn_id"].is_string()
            || input["composer"]["manager_admission"]["binding"] != state["binding"]
        {
            return Err(invalid(
                "native manager input is not yet bound to this turn",
            ));
        }
        let call = &request["call"];
        let mut args = call["arguments"].clone();
        let tool = field(call, "name");
        if matches!(
            tool,
            "swarm_create" | "swarm_status" | "swarm_list" | "swarm_read" | "swarm_send"
        ) {
            return self.enrolled_worker_tool(cfg, inbox, api, state, call);
        }
        if tool == "swarm_read_attachment" {
            if args.as_object().is_none_or(|fields| fields.len() != 3)
                || !args["id"].as_str().is_some_and(super::config::snowflake)
                || !args["sha256"].as_str().is_some_and(|hash| {
                    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                })
                || !args["offset"].is_u64()
            {
                return Err(invalid("malformed exact received attachment request"));
            }
            args.sort_all_objects();
            let proof = self.owner.prove_publication(
                &input["composer"],
                tool,
                &hash(&args)?,
                &call["meta"],
            )?;
            if proof["native_turn_id"] != input["turn_id"] {
                return Err(invalid("attachment read belongs to another native turn"));
            }
            return inbox.read_active_attachment(
                cfg,
                input,
                field(&args, "id"),
                field(&args, "sha256"),
                args["offset"].as_u64().unwrap(),
                |id| api.current(cfg, id),
            );
        }
        if tool != "publish" {
            if args.as_object().is_none_or(|fields| {
                fields.keys().any(|key| {
                    if tool == "swarm_reply" {
                        !matches!(
                            key.as_str(),
                            "id" | "session" | "session_instance" | "text" | "attempt"
                        )
                    } else {
                        !matches!(
                            key.as_str(),
                            "id" | "session" | "session_instance" | "attempt"
                        )
                    }
                })
            }) {
                return Err(invalid("invalid worker mailbox tool arguments"));
            }
            args.sort_all_objects();
            let proof = self.owner.prove_publication(
                &input["composer"],
                tool,
                &hash(&args)?,
                &call["meta"],
            )?;
            if proof["native_turn_id"] != input["turn_id"] {
                return Err(invalid("native mailbox tool belongs to another turn"));
            }
            let scope = self.owner.supervisor_root()?;
            if input["composer"]["origin"]["decision"].is_object() {
                Self::publication_source(cfg, inbox, api, input)?;
                return inbox.choice_worker_reply(cfg, &scope, input, &args);
            }
            let wake = &input["worker_wake"];
            if super::late_mail::late_note(wake) {
                let binding = &wake["binding"];
                if args["attempt"] != binding["Attempt"]
                    || args["id"] != wake["id"]
                    || !args["session"].is_null() && args["session"] != binding["Session"]
                    || !args["session_instance"].is_null()
                        && args["session_instance"] != binding["Instance"]
                {
                    return Err(invalid(
                        "late mailbox tools require the exact note ID and attempt",
                    ));
                }
                let answer = if tool == "swarm_reply" {
                    Some(
                        args["text"]
                            .as_str()
                            .ok_or_else(|| invalid("missing late mailbox answer"))?,
                    )
                } else {
                    None
                };
                return mail_store::late::manager_note(&scope, binding, field(wake, "id"), answer);
            }
            if !args["attempt"].is_null() {
                return Err(invalid("no exact late note selected"));
            }
            let session = if input["worker_wake"].is_null() {
                field(&state, "session")
                    .rsplit('/')
                    .next()
                    .unwrap_or_default()
            } else {
                field(&input["worker_wake"]["binding"], "Parent")
            };
            let input_hash = if input["worker_wake"].is_null() {
                crate::supervisor::mail::parent_hash(field(&proof, "native_input_id"))
            } else {
                let wake = &input["worker_wake"];
                if args.as_object().is_some_and(|fields| !fields.is_empty())
                    && (!args["id"].is_null() && args["id"] != wake["id"]
                        || !args["session"].is_null()
                            && args["session"] != wake["binding"]["Session"]
                        || !args["session_instance"].is_null()
                            && args["session_instance"] != wake["binding"]["Instance"])
                {
                    return Err(invalid(
                        "worker wake tools require their exact selected note",
                    ));
                }
                args["id"] = wake["id"].clone();
                args["session"] = wake["binding"]["Session"].clone();
                args["session_instance"] = wake["binding"]["Instance"].clone();
                field(&wake["binding"], "ParentInputHash").to_owned()
            };
            let mut result = mail_store::manager_note(
                &scope,
                field(&state["binding"], "conversation_id"),
                session,
                &input_hash,
                &args,
                tool == "swarm_reply",
            )?;
            if let Some(binding) = result
                .as_object_mut()
                .and_then(|result| result.shift_remove("file_binding"))
            {
                let selection = json!({
                    "id":result["id"],"binding":binding,"files":result["files"]
                });
                if selection != state["input"]["selected_note"]
                    && inbox
                        .turn_publications(&state)?
                        .iter()
                        .any(|nonce| !inbox.publication(nonce)["proof"]["file_source"].is_null())
                    || !state["input"]["final_nonce"].is_null()
                    || !state["input"]["aggregated_nonce"].is_null()
                {
                    return Err(invalid(
                        "cannot change the worker note after a file or final publication",
                    ));
                }
                state["input"]["selected_note"] = selection;
                inbox.set_manager(state)?;
            }
            return Ok(result);
        }
        if !publication_args(&args) {
            return Err(invalid("invalid publication arguments"));
        }
        if args.get("recipient_id").is_some() && self.owner.guild().is_empty() {
            return Err(invalid(
                "directed publication requires a linked guild discussion",
            ));
        }
        let output = field(&args, "output_id").to_owned();
        let body = field(&args, "text").to_owned();
        args.sort_all_objects();
        let proof = self.owner.prove_publication(
            &input["composer"],
            "publish",
            &hash(&args)?,
            &call["meta"],
        )?;
        if early_publish && self.reconcile_input(inbox, &mut state)?["state"] != "running" {
            return Err(invalid("native manager publication is no longer active"));
        }
        let input = &state["input"];
        if proof["native_turn_id"] != input["turn_id"] {
            return Err(invalid("manager publication belongs to another turn"));
        }
        let mut publication = json!({
            "binding":state["binding"], "turn_id":input["turn_id"],
            "source_id":input["source_id"], "output_id":output,"body":body,
            "native_call_id":proof["native_call_id"], "call_receipt":proof,
            "host_meta":call["meta"], "arguments":args, "arguments_hash":hash(&args)?
        });
        let link = mail_wake::link(&input["worker_wake"]);
        if !link.is_null() {
            publication["voice_worker"] = link;
        }
        if !self.owner.guild().is_empty() {
            publication["audience"] =
                json!({"guild_id":self.owner.guild(),"thread_id":self.owner.channel()});
        }
        if !args["file_ids"].is_null() {
            let ids = args["file_ids"]
                .as_array()
                .filter(|ids| !ids.is_empty() && ids.len() <= 10)
                .ok_or_else(|| invalid("select 1 to 10 exact worker file IDs"))?;
            let selected_note = &input["selected_note"];
            let candidates = selected_note["files"].as_array().ok_or_else(|| {
                invalid("read the exact worker completion before publishing its files")
            })?;
            let mut picked = Vec::new();
            for requested in ids {
                let file = candidates
                    .iter()
                    .find(|file| requested.is_string() && &file["id"] == requested)
                    .ok_or_else(|| {
                        invalid("publication file does not belong to the read worker note")
                    })?;
                if picked.contains(&file) {
                    return Err(invalid("publication requested a duplicate worker file"));
                }
                picked.push(file);
            }
            publication["file_source"] =
                json!({"id":selected_note["id"],"binding":selected_note["binding"],"files":picked});
        }
        let nonce = publication_nonce(&publication)?;
        let mut order = inbox.turn_publications(&state)?;
        let fresh = !order.contains(&nonce);
        if fresh
            && (!input["final_nonce"].is_null()
                || !input["aggregated_nonce"].is_null()
                || order.last().is_some_and(|prior| {
                    let prior = inbox.publication(prior);
                    args["sequence"].as_u64() <= prior["proof"]["arguments"]["sequence"].as_u64()
                }))
        {
            return Err(invalid(
                "publication must advance the sequence before the final reply",
            ));
        }
        let mut grant = None;
        if args.get("presentation").is_some() {
            if !self.owner.guild().is_empty()
                || cfg.text("mode") != "personal"
                || !input["composer"]["origin"]["voice"].is_null()
                || !input["composer"]["origin"]["decision"].is_null()
            {
                return Err(invalid(
                    "only ordinary personal controls may request a presentation",
                ));
            }
            let generation = registration::presentation_generation(inbox.place_dir(), cfg)?
                .ok_or_else(|| invalid("personal controls are unavailable"))?;
            Self::publication_source(cfg, inbox, api, input)?;
            let root = self.owner.supervisor_root()?;
            match inbox.prepare_presentation(&mut publication, input, &generation, &root, millis()?)
            {
                Ok(true) => {
                    if args["final"] == true {
                        return Ok(
                            json!({"output_id":output,"state":"refused","delivery":"none",
                            "reason":"An unchanged update cannot close this turn. Publish a distinct closing answer with a new output_id and higher sequence."}),
                        );
                    }
                    return Ok(
                        json!({"output_id":output,"state":"unchanged","delivery":"no new message"}),
                    );
                }
                Ok(false) => grant = Some(generation),
                Err(_) if args["presentation"]["kind"] == "watch" => {
                    publication.as_object_mut().unwrap().shift_remove("control");
                    publication["watch_fallback"] = json!(true);
                }
                Err(err) => return Err(err),
            }
        }
        if fresh {
            if args.get("recipient_id").is_some() {
                Self::publication_recipient(cfg, api, input, &publication)?;
                Self::publication_source(cfg, inbox, api, input)?;
            }
            if !order.is_empty() || args["final"] == false {
                order.push(nonce.clone());
                state["input"]["publication_nonces"] = json!(order);
            }
            if args["final"] == true {
                state["input"]["final_nonce"] = json!(nonce);
            }
        }
        if fresh && grant.is_some() && args["presentation"]["kind"] == "decision" {
            inbox.recheck_publication_worker(&self.owner, &state["input"], &publication)?;
        }
        let _guard = grant
            .as_deref()
            .map(|generation| registration::lock_presentation(inbox.place_dir(), cfg, generation))
            .transpose()?;
        inbox.prepare_publication(&nonce, publication, state)?;
        Ok(json!({"output_id":output,"state":inbox.publication(&nonce)["state"]}))
    }
}

fn publication_origin(input: &Value) -> &Value {
    if input["worker_wake"]["voice_origin"].is_object() {
        &input["worker_wake"]["voice_origin"]
    } else {
        &input["composer"]["origin"]
    }
}

// turn_publications already verified the ordered receipts against this exact manager input.
fn spoken_final(entry: &Value) -> Option<&str> {
    let args = &entry["proof"]["arguments"];
    if entry["state"] != "sent"
        || args["final"] != true
        || !args["recipient_id"].is_null()
        || !args["file_ids"].is_null()
    {
        return None;
    }
    let first = entry["body"].as_str()?.lines().next()?;
    let words = first.strip_suffix(['.', '!', '?', '。', '！', '？'])?;
    (first.chars().count() <= 240
        && words.starts_with(char::is_alphabetic)
        && !words.ends_with(' ')
        && !words
            .split(|c: char| !c.is_alphanumeric())
            .any(sensitive_word)
        && words.chars().all(|c| {
            c.is_alphanumeric() || matches!(c, ' ' | ',' | '’' | '\'' | '-' | '，' | '、')
        }))
    .then_some(first)
}

// Prefer a text-only reply for credential labels, log levels and opaque identifiers.
fn sensitive_word(word: &str) -> bool {
    let digits = word.chars().filter(|c| c.is_numeric()).count();
    digits >= 6
        || digits > 0 && word.chars().any(char::is_alphabetic)
        || word.is_ascii() && word.len() >= 20
        || matches!(
            word.to_ascii_lowercase().as_str(),
            "password"
                | "passphrase"
                | "passcode"
                | "pin"
                | "otp"
                | "bearer"
                | "authorization"
                | "secret"
                | "secrets"
                | "credential"
                | "credentials"
                | "token"
                | "tokens"
                | "cookie"
                | "key"
                | "apikey"
                | "sk"
                | "debug"
                | "trace"
                | "info"
                | "warn"
        )
}

fn can_retire_turn(
    status: &Value,
    observation: &Value,
    published: bool,
    selected_call: bool,
) -> bool {
    // An unanswered input needs matching observations before it can leave quota recovery.
    // During a call, retain the binding through readout even after written delivery.
    if !selected_call && published {
        return true;
    }
    let turn = &status["turn"];
    (!selected_call || status["ready_for_input"] == true)
        && turn["state"] == "completed"
        && status["completion_pending"] != true
        && observation["completion_pending"] != true
        && turn["native_input_id"] == observation["native_input_id"]
        && turn["native_turn_id"] == observation["native_turn_id"]
        && turn["external_input"] == observation["external_input"]
}

fn quota_input_settled(state: &Value, turn: &Value) -> bool {
    let input = &state["input"];
    let admission = &input["composer"]["manager_admission"];
    let origin = &input["composer"]["origin"];
    // Preserve the original file selection and voice admission until their effects can be reconciled.
    let exact_input = input.is_null()
        || admission["binding"] == state["binding"]
            && admission["nonce"] == turn["native_input_id"]
            && admission["expected_external_input"] == turn["external_input"]
            && (input["turn_id"].is_null() || input["turn_id"] == turn["native_turn_id"])
            && input["final_nonce"].is_null()
            && input["publication_nonces"].is_null()
            && input["selected_note"].is_null()
            && origin["voice"].is_null()
            && input["worker_wake"]["voice_origin"].is_null();
    exact_input
        && !state["worker_actions"]
            .as_object()
            .into_iter()
            .flatten()
            .any(|(_, action)| {
                action["kind"] == "send"
                    && !matches!(field(action, "state"), "native_accepted" | "rejected")
            })
}

fn deleted_session(err: &io::Error, session: &str) -> bool {
    crate::ipc::refused_with(
        err,
        &format!("semantic_status: unknown session {session:?}"),
    )
}

/// The broker refuses a message only before Claude submits it, so it can be sent again.
fn never_submitted(input: &Value, receipt: &Value) -> bool {
    let composer = &input["composer"];
    let origin = &composer["origin"];
    input["operation"].is_string()
        && input["turn_id"].is_null()
        && origin["voice"].is_null()
        && origin["decision"].is_null()
        && !super::late_mail::late_note(&input["worker_wake"])
        && receipt["operation_id"] == input["operation"]
        && receipt["session"] == composer["session"]
        && receipt["session_instance"] == composer["session_instance"]
        // Its supervisor names no dispatcher when it refused before reaching one.
        && (receipt["agent"].is_null() && receipt["native_generation"].is_null()
            || receipt["agent"] == "claude"
                && receipt["native_generation"]
                    == composer["manager_admission"]["binding"]["native_generation"])
        && receipt["state"] == "rejected"
        && receipt["rejection_code"].is_null()
        && receipt["native_turn_id"].is_null()
}

fn exact_draft_refusal(input: &Value, receipt: &Value) -> bool {
    let composer = &input["composer"];
    let instance = &composer["session_instance"];
    input["turn_id"].is_null()
        && input["operation"].is_string()
        && composer["session"].is_string()
        && instance.is_string()
        && receipt["operation_id"] == input["operation"]
        && receipt["session"] == composer["session"]
        && receipt["session_instance"] == *instance
        && receipt["state"] == "rejected"
        && receipt["rejection_code"] == crate::shim::manager_terminal::CODE
        && receipt["native_turn_id"].is_null()
        && receipt["native_input_id"].is_null()
        && (receipt["native_generation"].is_null()
            || receipt["native_generation"]
                == composer["manager_admission"]["binding"]["native_generation"])
}

#[derive(Debug, Eq, PartialEq)]
enum SelectedRefusal {
    Reconcile,
    Settled,
    VerifyVoice,
}

fn consume_selected_refusal(
    scope: &Value,
    inbox: &mut Inbox,
    state: &Value,
    receipt: &Value,
    observation: &Value,
    calls: Option<(&Path, &super::call_runtime::Readouts)>,
) -> io::Result<SelectedRefusal> {
    let input = &state["input"];
    let composer = &input["composer"];
    let admission = &composer["manager_admission"];
    let origin = &composer["origin"];
    let id = field(input, "source_id");
    let row = inbox.message(id);
    let selected = scope["discussion_slot"].is_string();
    let withdrawn = crate::providers::codex_receipt::exact_voice_rejection(
        field(input, "operation"),
        composer,
        receipt,
        observation,
    )?;
    let refused = withdrawn
        || selected
            && observation["state"] == "unknown"
            && crate::providers::codex_receipt::exact_selected_rejection(
                field(input, "operation"),
                composer,
                receipt,
            )?;
    let exact = refused
        && inbox.manager() == state
        && state["handoff"].is_null()
        && state["session"] == composer["session"]
        && state["binding"] == admission["binding"]
        && (!selected || state["binding"]["provider"] == scope["discussion_slot"])
        && state["binding"]["session"] == composer["session"]
        && state["binding"]["session_instance"] == composer["session_instance"]
        && input["worker_wake"].is_null()
        && input["turn_id"].is_null()
        && input["final_nonce"].is_null()
        && input["publication_nonces"].is_null()
        && (input["draft_retry"].is_null() || input["draft_retry"] == "executing")
        && row["state"] == "sending"
        && row["replayed_from"].is_null()
        && row["native_turn_id"].is_null()
        && row["native_completion"].is_null()
        && row["native_binding"] == state["binding"]
        && row["native_input_id"] == admission["nonce"]
        && row["operation_id"] == origin["request_id"]
        && row["revision"] == origin["revision"]
        && observation["native_turn_id"] == ""
        && observation["native_input_id"] == admission["nonce"]
        && observation["external_input"] == admission["expected_external_input"]
        && observation["externally_steered"] != true
        && composer["text"]
            == crate::manager_prompt::saved_input(
                input,
                field(row, "text"),
                scope["launch"]["manager"]["native_cli"] == true,
            )?
        && if super::call_origin::key(id) {
            row["voice_origin"] == *origin
                && origin["request_id"] == id
                && if selected {
                    super::call_origin::matches_binding(origin, &state["binding"])
                        && calls.is_none_or(|(place, _)| scope["call_place"] == json!(place))
                } else {
                    origin["voice"]["target"].is_null()
                }
        } else if presentation::answer_id(id) {
            origin["voice"].is_null()
                && origin["request_id"] == id
                && origin["decision"].is_object()
                && row["decision_origin"] == origin["decision"]
        } else {
            super::config::snowflake(id)
                && row["route"]["message_id"] == id
                && origin["message_id"] == id
                && origin["voice"].is_null()
                && origin["decision"].is_null()
        };
    if !exact {
        return Ok(SelectedRefusal::Reconcile);
    }
    if withdrawn {
        inbox.abort_voice(id)?;
    } else if origin["voice"].is_null() {
        let mut next = state.clone();
        next["input"]["operation"] = json!(operation("semantic")?);
        next["input"]["draft_retry"] = json!("prepared");
        inbox.set_manager(next)?;
    } else if calls.is_none_or(|(_, driver)| driver.superseded(origin))
        || origin["voice"]["target"]["registration"] != scope["control_generation"]
    {
        // Only the selected discussion's writer supplies these readouts.
        // No target means that its old arm has already been released.
        inbox.abort_voice(id)?;
    } else {
        // Keep the immutable refusal until this call can be verified again.
        return Ok(SelectedRefusal::VerifyVoice);
    }
    Ok(SelectedRefusal::Settled)
}

fn settle_worker_send(action: &mut Value, result: Value) {
    if result["state"] == "pending" {
        action["state"] = json!("queued");
    } else {
        action["state"] = result["state"].clone();
        action["receipt"] = result;
    }
}

fn enrolled_send_status(action: &Value) -> Value {
    json!({"action_id":action["key"],"state":action["state"],
        "operation_id":action["operation_id"],"receipt":action["receipt"]})
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.socket)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.socket_identity)
        {
            let _ = fs::remove_file(&self.socket);
        }
    }
}

pub(super) fn read_tool_bytes(
    stream: &std::os::unix::net::UnixStream,
    credential: &str,
) -> io::Result<Vec<u8>> {
    read_rpc(stream, credential, None).map(|(_, bytes)| bytes)
}

fn read_rpc(
    stream: &std::os::unix::net::UnixStream,
    credential: &str,
    mailbox: Option<&str>,
) -> io::Result<(bool, Vec<u8>)> {
    let mut reader =
        BufReader::new(DeadlineReader(stream, Instant::now() + Duration::from_secs(2)).take(8193));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let proposal = line == "POST /manager/mailbox HTTP/1.0\r\n" && mailbox.is_some();
    if !proposal
        && !matches!(
            line.as_str(),
            "POST /manager/call HTTP/1.1\r\n" | "POST /manager/call HTTP/1.0\r\n"
        )
    {
        return Err(invalid("invalid manager request path"));
    }
    let mut headers = std::collections::BTreeMap::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(invalid("missing manager request headers"));
        }
        if line == "\r\n" {
            break;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid manager request header"))?;
        if headers
            .insert(key.to_ascii_lowercase(), value.trim().to_owned())
            .is_some()
        {
            return Err(invalid("duplicate manager request header"));
        }
    }
    let expected = format!(
        "Bearer {}",
        if proposal {
            mailbox.unwrap_or("")
        } else {
            credential
        }
    );
    if !headers
        .get("authorization")
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(expected.as_bytes())))
        || headers.get("host").is_none_or(|v| v != "voice")
        || headers
            .get("content-type")
            .is_none_or(|v| v != "application/json")
        || headers.contains_key("origin")
        || headers.contains_key("transfer-encoding")
    {
        return Err(invalid("manager tool request not authenticated"));
    }
    let size = headers
        .get("content-length")
        .and_then(|n| n.parse::<usize>().ok())
        .filter(|n| (1..=8192).contains(n))
        .ok_or_else(|| invalid("invalid manager tool content length"))?;
    let remaining = reader.get_ref().limit();
    reader
        .get_mut()
        .set_limit(remaining.saturating_add(size as u64));
    let mut body = vec![0; size];
    reader.read_exact(&mut body)?;
    Ok((proposal, body))
}

fn auth_file(path: &Path) -> io::Result<String> {
    let open = || {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    };
    let mut file = match open() {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let value = random_hex::<32>()?;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(value.as_bytes())?;
            file.sync_all()?;
            File::open(path.parent().unwrap())?.sync_all()?;
            open()?
        }
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    // SAFETY: the effective UID function takes no arguments.
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(invalid("manager auth file lacks private owner custody"));
    }
    let mut value = String::new();
    (&mut file).take(65).read_to_string(&mut value)?;
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("manager auth file has an invalid credential"));
    }
    Ok(value)
}

fn random_hex<const N: usize>() -> io::Result<String> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
thread_local! {
    static TEST_MILLIS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn steered_replacement_ready(state: &Value, status: &Value, published: bool) -> bool {
    state["input"].is_null()
        && published
        && status["retirement_ready"] == true
        && matches!(field(&status["turn"], "state"), "idle" | "completed")
        && !state["worker_actions"].as_object().is_some_and(|actions| {
            actions
                .values()
                .any(|action| matches!(field(action, "state"), "queued" | "executing"))
        })
}

/// Explain a sustained dispatcher or permission hold once per source.
pub(super) fn notice_stall(
    cfg: &Config,
    inbox: &mut Inbox,
    api: &impl Audience,
    stalled: &mut Option<(String, Instant)>,
    held: bool,
    permission: bool,
    stage: impl FnOnce(&mut Inbox, &str) -> io::Result<()>,
) -> io::Result<()> {
    inbox.ensure_healthy()?;
    let waiting = if permission {
        Some(field(&inbox.manager()["input"], "source_id").to_owned())
    } else {
        held.then(|| inbox.next_prepared())
            .flatten()
            .filter(|row| row["decision_origin"].is_null())
            .map(|row| field(&row["route"], "message_id").to_owned())
    };
    match (&waiting, stalled.as_ref()) {
        (None, _) => *stalled = None,
        (Some(id), Some((seen, _))) if seen == id => {}
        (Some(id), _) => *stalled = Some((id.clone(), Instant::now())),
    }
    if let Some((id, _)) = stalled
        .as_ref()
        .filter(|(_, since)| since.elapsed() >= STALL_NOTICE_AFTER)
    {
        stage(inbox, id)?;
    }
    let now = millis()?;
    for (key, waiting) in inbox.manager_notices() {
        let entry = inbox.publication(&key);
        let proof = &entry["proof"];
        if !waiting || proof["cause"] == "permission" && !permission {
            inbox.drop_manager_notice(&key)?;
            continue;
        }
        if entry["retry_at"].as_u64().is_some_and(|retry| retry > now) {
            continue;
        }
        let manager = inbox.manager().clone();
        match inbox.claim_publication(&key, &manager, &entry, |inbox| {
            if manager_notice::about_turn(proof) {
                api.verify(cfg)?;
                Dispatcher::publication_text_source(
                    cfg,
                    inbox,
                    api,
                    field(proof, "source_id"),
                    &proof["revision"],
                )?;
            }
            inbox.manager_notice_source(&key)
        }) {
            Ok(()) => {
                Dispatcher::post_claimed(cfg, inbox, api, &key, field(&entry, "body"), None, &[])?
            }
            Err(PublicationClaimError::BeforeWrite(_)) => {}
            Err(PublicationClaimError::Commit(error)) => return Err(error),
        }
    }
    Ok(())
}

fn adoptable(template: &Value, launch: &Value) -> bool {
    let mut expected = template.clone();
    expected["agent"] = launch["agent"].clone();
    *launch == expected && matches!(field(launch, "agent"), "codex" | "claude")
}

/// A planned provider switch lands on a successor only for a plain VM dispatcher whose
/// configured provider is healthy; otherwise the successor keeps its predecessor's provider.
fn successor_agent<'a>(
    cfg: &'a Config,
    state: &Value,
    healthy: impl FnOnce(&str) -> bool,
) -> Result<Option<&'a str>, &'static str> {
    let primary = cfg.text("manager_cli");
    let active = field(&state["launch"], "agent");
    let lineage = state["manager_cli"].as_str().unwrap_or(active);
    let fallback = cfg.text("manager_fallback");
    // An exhausted provider fails over to the first other configured provider, and a failed
    // primary to its fallback only, so a failing fallback holds. Otherwise a changed primary
    // is a planned switch; a dispatcher on its fallback stays there.
    let target = if state["resume_request"]["replacement"]
        == crate::supervisor::manager::QUOTA_REPLACEMENT
    {
        [primary, fallback]
            .into_iter()
            .find(|agent| !agent.is_empty() && *agent != active)
    } else if lineage == primary && state["primary_failed"] == true {
        (!fallback.is_empty()).then_some(fallback)
    } else {
        (lineage != primary || fallback.is_empty()).then_some(primary)
    };
    let Some(target) = target.filter(|target| *target != active) else {
        return Ok(None);
    };
    if cfg.text("project_access") != "vm" {
        return Err("needs VM project access");
    }
    if cfg.0["calls"].is_object() {
        return Err("waits while calls are configured");
    }
    if !healthy(target) {
        return Err("did not pass its health check");
    }
    Ok(Some(target))
}

/// The note a fresh successor gets about the retired predecessor it does not resume.
fn predecessor_note(request: &Value, provider: &str) -> Option<String> {
    let binding = &request["binding"];
    crate::manager_prompt::successor_note(
        request["replacement"].as_str().unwrap_or("parked"),
        provider,
        field(binding, "native_session_id"),
        field(binding, "session"),
    )
    .ok()
}

/// A refused launch moves only a failed primary to its fallback: a quota successor already
/// switched at retirement, and switching back on every refusal would ping-pong.
fn refused_successor_agent<'a>(
    cfg: &'a Config,
    state: &Value,
    healthy: impl FnOnce(&str) -> bool,
) -> Result<Option<&'a str>, &'static str> {
    if state["primary_failed"] == true
        && field(&state["launch"], "agent") == cfg.text("manager_cli")
    {
        successor_agent(cfg, state, healthy)
    } else {
        Ok(None)
    }
}

/// A dispatcher on its primary that cannot start sends the next successor to the fallback.
/// Without a fallback the flag would change nothing, so the state stays untouched.
fn mark_primary_failed(cfg: &Config, state: &mut Value) -> bool {
    let changed = !cfg.text("manager_fallback").is_empty()
        && field(&state["launch"], "agent") == cfg.text("manager_cli")
        && state["primary_failed"] != true;
    if changed {
        state["primary_failed"] = json!(true);
    }
    changed
}

/// A plain owner input that an exhausted provider accepted but never settled is replayed
/// to a successor under another provider; the same provider resumes its own thread.
fn land_successor(state: &mut Value, template: &Value, agent: &str, primary: &str) {
    // A state persisted before the lineage field keeps its predecessor's provider as lineage.
    if state["manager_cli"].is_null() {
        state["manager_cli"] = state["launch"]["agent"].clone();
    }
    state["launch"] = template.clone();
    state["launch"]["agent"] = json!(agent);
    // A failover to the fallback leaves the configured lineage unchanged.
    if agent == primary {
        state["manager_cli"] = json!(agent);
    }
}

/// A quota successor that does not continue its predecessor's conversation, under another
/// provider or reconstructed fresh, replays the exhausted input; one that does already has it.
fn quota_handoff(state: &mut Value, inbox: &Inbox) {
    let exhausted = state["history"]
        .as_array()
        .and_then(|history| history.last())
        .map_or(Value::Null, |entry| entry["exhausted_input"].clone());
    let source = field(&exhausted, "source_id");
    let continued = crate::supervisor::manager::native_resume(state)
        .map_or("", |request| field(&request["binding"], "provider"));
    if quota_replay(
        &state["resume_request"],
        &exhausted,
        inbox.message(source),
        continued,
        field(&state["launch"], "agent"),
    ) {
        state["handoff"] = json!({"source_id":source,
            "native_input_id":exhausted["composer"]["manager_admission"]["nonce"]});
    } else if state["handoff"]["source_id"] == source
        && let Some(fields) = state.as_object_mut()
    {
        fields.shift_remove("handoff");
    }
}

fn quota_replay(request: &Value, exhausted: &Value, row: &Value, from: &str, to: &str) -> bool {
    request["replacement"] == crate::supervisor::manager::QUOTA_REPLACEMENT
        && from != to
        && exhausted["worker_wake"].is_null()
        && exhausted["composer"]["origin"]["voice"].is_null()
        && exhausted["composer"]["origin"]["decision"].is_null()
        && row["state"] == "accepted"
        && row["native_input_id"] == exhausted["composer"]["manager_admission"]["nonce"]
        && row["replayed_from"].is_null()
        && row["native_completion"].is_null()
}

fn activation_direct_input(manager: &Value, runtime: &Value) -> Option<bool> {
    let turn = &runtime["turn"];
    if turn["externally_steered"] == true {
        return Some(true);
    }
    // A steered or exited predecessor's ledger is abandoned, and another provider's
    // conversation is never resumed; such a successor's ledger starts clean.
    let fresh = [
        crate::supervisor::manager::STEERED_REPLACEMENT,
        crate::supervisor::manager::EXITED_REPLACEMENT,
    ];
    let expected = if let Some(resume) = crate::supervisor::manager::native_resume(manager)
        && !fresh.iter().any(|cause| resume["replacement"] == *cause)
    {
        resume["expected_turn"]["external_input"].as_u64()?
    } else {
        0
    };
    Some(turn["external_input"].as_u64()? != expected)
}

/// The quiet period before replacing a dispatcher that stopped soon after its own replacement.
use crate::supervisor::manager::REPLACEMENT_BACKOFF_MS;

/// How long after a refused message the same live dispatcher is offered it again.
const REFUSAL_RETRY_MS: u64 = 5_000;

/// How long a successor waits when every session slot is taken.
const CAPACITY_RETRY_MS: u64 = 15_000;

/// How long a hold lasts before Discord hears why.
pub(super) const STALL_NOTICE_AFTER: Duration = Duration::from_secs(120);

fn millis() -> io::Result<u64> {
    #[cfg(test)]
    if let Some(now) = TEST_MILLIS.with(std::cell::Cell::get) {
        return Ok(now);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis()
        .try_into()
        .map_err(io::Error::other)
}

pub(super) fn operation(kind: &str) -> io::Result<String> {
    Ok(format!("{kind}:{}:{}", millis()?, random_hex::<16>()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn personal_caps() -> Vec<&'static str> {
        let mut caps = super::super::manager::CAPS.to_vec();
        caps.push(crate::discord::INBOX_V4);
        caps
    }
    use crate::ipc::wire;
    use sha2::{Digest, Sha256};
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn old_supervisor_after_reconnect_keeps_personal_manager_and_worker_inputs_prepared()
    -> io::Result<()> {
        use crate::discord::{config::INBOX_UPGRADE, worker};
        let dir = crate::test_temp::root().join(format!("mix-{}", &runtime::random_id()?[..8]));
        runtime::private_dir(&dir)?;
        let socket = dir.join("daemon.sock");
        let endpoint = crate::supervisor::endpoint(&dir);
        let token = dir.join("token");
        runtime::write_atomic(&token, |f| f.write_all(b"synthetic"))?;
        let cfg = Config(
            json!({"version":1,"mode":"personal","enabled":true,"name":"fixture",
          "manager_cli":"codex","project_access":"vm","work_dir":dir,"token_file":token,
          "application_id":"200","owner_id":"300","installation_id":"fixture","dm_channel_id":"400",
          "daemon_socket":socket,"supervisor":{"state_dir":dir}}),
        );
        let listener = runtime::bind(&socket)?;
        let server = std::thread::spawn(move || {
            for i in 0..5 {
                let (mut peer, _) = listener.accept().unwrap();
                peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let hello = runtime::read_control(&mut peer).unwrap();
                assert_eq!(hello["op"], "hello");
                let requested = hello["capabilities"].as_array().unwrap();
                assert!(requested.contains(&json!(crate::discord::INBOX_V4)));
                let caps: Vec<_> = requested
                    .iter()
                    .filter(|cap| i == 0 || **cap != crate::discord::INBOX_V4)
                    .collect();
                runtime::write_control(
                    &mut peer,
                    &json!({"op":"hello","protocol_version":1,
                    "endpoint_id":endpoint,"capabilities":caps}),
                )
                .unwrap();
                assert!(
                    runtime::read_control(&mut peer).is_err(),
                    "unexpected operation after hello"
                );
            }
        });
        let mut inbox = Inbox::open(&dir, &cfg)?;
        inbox.enable_replies("99")?;
        let dm = inbox.admit(&source(&cfg, "101"))?.unwrap();
        let id = ((crate::ipc::spawn::now_ms() - 1_420_070_400_000) << 22).to_string();
        let mut msg = source(&cfg, &id);
        msg["content"] = json!("ep-1234abcd/1234567890abcdef12345678 private worker message");
        inbox.admit(&msg)?.unwrap();
        let saved = fs::read(dir.join("rust-text-v1.json"))?;
        let dispatcher = Dispatcher::open(&cfg, &dir)?.unwrap();
        let api = Discord::loopback_fixture(&cfg, 1)?;
        let err = dispatcher.tick(&cfg, &mut inbox, &api).unwrap_err();
        assert_eq!(err.to_string(), INBOX_UPGRADE);
        let route = crate::discord::service::routes::entry(
            &cfg,
            &inbox,
            true,
            Some(&dispatcher),
            true,
            true,
        );
        assert_eq!(route["last_failure"], "supervisor_update");
        assert!(field(&route, "next_action").contains("supervisor"));
        let status = json!({"binding":{"conversation_id":dispatcher.launch()["manager"]["conversation_id"],
             "provider":"codex","session":"ep/test","session_instance":"instance"},
             "ready_for_input":true,"turn":{"state":"idle","external_input":0}});
        let err = dispatcher
            .dispatch(&cfg, &mut inbox, json!({}), &status, "101", &dm)
            .unwrap_err();
        assert_eq!(err.to_string(), INBOX_UPGRADE);
        let mut flight = None;
        worker::tick(&cfg, &mut inbox, &api, &mut None, &mut flight)?;
        assert!(flight.is_none());
        assert_eq!(inbox.pending_counts(), (2, 0));
        assert_eq!(fs::read(dir.join("rust-text-v1.json"))?, saved);
        assert_eq!(
            Dispatcher::open(&cfg, &dir)?.err().unwrap(),
            format!("native dispatcher disabled: {INBOX_UPGRADE}")
        );
        server.join().unwrap();
        drop(dispatcher);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn only_speak_a_plain_first_sentence_from_a_sent_final() {
        let mut entry = json!({"state":"sent","proof":{"arguments":{"final":true}},
            "body":"All 12 checks passed.\n```\nlogs\n```"});
        assert_eq!(spoken_final(&entry), Some("All 12 checks passed."));
        for state in ["prepared", "sending", "uncertain", "withdrawn"] {
            entry["state"] = json!(state);
            assert_eq!(spoken_final(&entry), None);
        }
        entry["state"] = json!("sent");
        for args in [
            json!({"final":false}),
            json!({"final":true,"file_ids":["file"]}),
            json!({"final":true,"recipient_id":"401"}),
        ] {
            entry["proof"]["arguments"] = args;
            assert_eq!(spoken_final(&entry), None);
        }
        entry["proof"]["arguments"] = json!({"final":true});
        for body in [
            "",
            "part one",
            "Yes. But only in staging.",
            "See example.org.",
            "View https://example.org.",
            "Run `make`.",
            "    code.",
            "ERROR: denied.",
            "Open /etc/hosts.",
            "Prompt\u{202e} text.",
            "Your password is sample.",
            "The API key is sk-test-abc123.",
            "Use bearer ExampleValue.",
            "Token sk-test-123.",
            "Result abc123XY.",
            "Use 123456.",
            "TRACE request completed.",
            "Value QWERTYUIOPASDFGHJKLZ.",
        ] {
            entry["body"] = json!(body);
            assert_eq!(spoken_final(&entry), None, "{body}");
        }
        entry["body"] = json!(format!("{}。", "語".repeat(239)));
        assert_eq!(spoken_final(&entry), entry["body"].as_str());
        entry["body"] = json!(format!("{}。", "語".repeat(240)));
        assert_eq!(spoken_final(&entry), None);

        let wake = json!({"worker_wake":{"voice_origin":{"voice":{"turn_id":2}}},
            "composer":{"origin":{"voice":{"turn_id":5}}}});
        assert_eq!(publication_origin(&wake)["voice"]["turn_id"], 2);
    }

    #[test]
    fn activation_evidence_distinguishes_held_cleared_and_unknown_input() {
        let fresh = json!({});
        let resumed = json!({"resume_request":{"expected_turn":{"external_input":7}}});
        let status = |counter| json!({"turn":{"external_input":counter}});
        assert_eq!(activation_direct_input(&fresh, &status(1)), Some(true));
        assert_eq!(activation_direct_input(&fresh, &status(0)), Some(false));
        assert_eq!(activation_direct_input(&resumed, &status(8)), Some(true));
        assert_eq!(activation_direct_input(&resumed, &status(7)), Some(false));
        assert_eq!(activation_direct_input(&fresh, &Value::Null), None);
        assert_eq!(
            activation_direct_input(&fresh, &json!({"turn":{"externally_steered":true}})),
            Some(true)
        );
    }

    #[test]
    fn successor_of_a_steered_manager_starts_from_a_clean_ledger() {
        let steered = json!({"resume_request":{
            "replacement":crate::supervisor::manager::STEERED_REPLACEMENT,
            "expected_turn":{"external_input":1,"externally_steered":true}}});
        let status = |counter| json!({"turn":{"external_input":counter}});
        assert_eq!(activation_direct_input(&steered, &status(0)), Some(false));
        assert_eq!(activation_direct_input(&steered, &status(1)), Some(true));
    }

    #[test]
    fn quota_fails_over_without_changing_the_configured_lineage() {
        let cfg = |primary: &str, fallback: &str| {
            Config(json!({"manager_cli":primary,"manager_fallback":fallback,"project_access":"vm"}))
        };
        let state = |lineage: &str, active: &str, quota: bool| {
            let mut state = json!({"manager_cli":lineage,"launch":{"agent":active},
                "resume_request":{"replacement":null}});
            if quota {
                state["resume_request"]["replacement"] =
                    json!(crate::supervisor::manager::QUOTA_REPLACEMENT);
            }
            state
        };
        let healthy = |_: &str| true;
        // An exhausted primary fails over to the fallback, and back again.
        assert_eq!(
            successor_agent(
                &cfg("codex", "claude"),
                &state("codex", "codex", true),
                healthy
            ),
            Ok(Some("claude"))
        );
        assert_eq!(
            successor_agent(
                &cfg("codex", "claude"),
                &state("codex", "claude", true),
                healthy
            ),
            Ok(Some("codex"))
        );
        // Without exhaustion a dispatcher on its fallback stays there.
        assert_eq!(
            successor_agent(
                &cfg("codex", "claude"),
                &state("codex", "claude", false),
                |_| { panic!("health checked without a pending switch") }
            ),
            Ok(None)
        );
        // Without a fallback an exhausted provider resumes itself, as before.
        assert_eq!(
            successor_agent(&cfg("codex", ""), &state("codex", "codex", true), |_| {
                panic!("health checked without a candidate")
            }),
            Ok(None)
        );
        // An unhealthy failover target keeps the exhausted provider.
        assert!(
            successor_agent(
                &cfg("codex", "claude"),
                &state("codex", "codex", true),
                |_| false
            )
            .is_err()
        );
        // A planned switch still lands, exhausted or not.
        for quota in [false, true] {
            assert_eq!(
                successor_agent(
                    &cfg("claude", "codex"),
                    &state("codex", "codex", quota),
                    healthy
                ),
                Ok(Some("claude"))
            );
        }
    }

    #[test]
    fn a_failed_primary_fails_over_like_quota_without_ping_pong() {
        use crate::supervisor::manager::{EXITED_REPLACEMENT, QUOTA_REPLACEMENT};
        let cfg = Config(
            json!({"manager_cli":"claude","manager_fallback":"codex","project_access":"vm"}),
        );
        // (case, lineage, active, replacement, primary_failed, successor)
        let table = [
            (
                "quota",
                "claude",
                "claude",
                QUOTA_REPLACEMENT,
                false,
                Some("codex"),
            ),
            (
                "quota on fallback",
                "claude",
                "codex",
                QUOTA_REPLACEMENT,
                false,
                Some("claude"),
            ),
            (
                "exited",
                "claude",
                "claude",
                EXITED_REPLACEMENT,
                false,
                None,
            ),
            (
                "exited, primary failed",
                "claude",
                "claude",
                EXITED_REPLACEMENT,
                true,
                Some("codex"),
            ),
            (
                "primary failed",
                "claude",
                "claude",
                "",
                true,
                Some("codex"),
            ),
            (
                "fallback failed too",
                "claude",
                "codex",
                EXITED_REPLACEMENT,
                true,
                None,
            ),
            (
                "planned switch",
                "codex",
                "codex",
                "",
                false,
                Some("claude"),
            ),
            (
                "planned switch, primary failed",
                "codex",
                "codex",
                "",
                true,
                Some("claude"),
            ),
        ];
        for (case, lineage, active, replacement, failed, successor) in table {
            let mut state = json!({"manager_cli":lineage,"launch":{"agent":active},
                "resume_request":{"replacement":replacement}});
            if failed {
                state["primary_failed"] = json!(true);
            }
            assert_eq!(
                successor_agent(&cfg, &state, |_| true),
                Ok(successor),
                "{case}"
            );
        }
        // The failover target still passes the VM, calls and health gates.
        let state = json!({"manager_cli":"claude","launch":{"agent":"claude"},
            "primary_failed":true});
        assert!(successor_agent(&cfg, &state, |_| false).is_err());
        let shared = Config(json!({"manager_cli":"claude","manager_fallback":"codex"}));
        assert!(successor_agent(&shared, &state, |_| true).is_err());
    }

    #[test]
    fn a_refused_launch_moves_only_a_failed_primary_to_its_fallback() {
        use crate::supervisor::manager::QUOTA_REPLACEMENT;
        let cfg = Config(
            json!({"manager_cli":"claude","manager_fallback":"codex","project_access":"vm"}),
        );
        let quota = json!({"replacement":QUOTA_REPLACEMENT});
        // A quota successor already switched at retirement: switching back on each
        // refusal would ping-pong between the providers.
        let on_fallback = json!({"manager_cli":"claude","launch":{"agent":"codex"},
            "resume_request":quota,"primary_failed":true});
        assert_eq!(
            refused_successor_agent(&cfg, &on_fallback, |_| true),
            Ok(None)
        );
        let on_primary = json!({"manager_cli":"claude","launch":{"agent":"claude"},
            "resume_request":quota});
        assert_eq!(
            refused_successor_agent(&cfg, &on_primary, |_| true),
            Ok(None)
        );
        let mut failed = on_primary;
        failed["primary_failed"] = json!(true);
        assert_eq!(
            refused_successor_agent(&cfg, &failed, |_| true),
            Ok(Some("codex"))
        );
    }

    #[test]
    fn only_an_unsettled_exhausted_owner_input_is_replayed_across_providers() {
        let nonce = "a".repeat(64);
        let request = json!({"replacement":crate::supervisor::manager::QUOTA_REPLACEMENT});
        let exhausted = json!({"source_id":"101","composer":{"manager_admission":{"nonce":nonce},
            "origin":{"message_id":"101"}}});
        let row = json!({"state":"accepted","native_input_id":nonce});
        assert!(quota_replay(&request, &exhausted, &row, "codex", "claude"));
        // The same provider resumes its own thread, as before.
        assert!(!quota_replay(&request, &exhausted, &row, "codex", "codex"));
        assert!(!quota_replay(
            &json!({"replacement":crate::supervisor::manager::EXITED_REPLACEMENT}),
            &exhausted,
            &row,
            "codex",
            "claude"
        ));
        let mut wake = exhausted.clone();
        wake["worker_wake"] = json!({"key":"k"});
        let mut voice = exhausted.clone();
        voice["composer"]["origin"]["voice"] = json!({});
        for changed in [wake, voice] {
            assert!(!quota_replay(&request, &changed, &row, "codex", "claude"));
        }
        for (key, value) in [
            ("state", json!("sending")),
            ("native_input_id", json!("b".repeat(64))),
            ("replayed_from", json!({"native_input_id":"c".repeat(64)})),
            ("native_completion", json!({})),
        ] {
            let mut changed = row.clone();
            changed[key] = value;
            assert!(
                !quota_replay(&request, &exhausted, &changed, "codex", "claude"),
                "{key}"
            );
        }
    }

    #[test]
    fn a_replay_cutover_moves_an_accepted_source_to_sending_once() {
        let dir =
            crate::test_temp::root().join(format!("y-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(
            json!({"installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400"}),
        );
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("100").unwrap();
        let row = inbox.admit(&source(&cfg, "101")).unwrap().unwrap();
        let revision = field(&row, "revision").to_owned();
        let (old, new) = ("a".repeat(64), "b".repeat(64));
        let old_binding = json!({"provider":"codex","session":"ep/old"});
        let manager = |binding: &Value, nonce: &str, turn: Value| {
            json!({"binding":binding,"input":{"turn_id":turn,"source_id":"101",
                "composer":{"manager_admission":{"nonce":nonce}}}})
        };
        inbox
            .cutover("101", &revision, manager(&old_binding, &old, Value::Null))
            .unwrap();
        inbox
            .settled_input("101", manager(&old_binding, &old, json!("old-turn")))
            .unwrap();
        let mut parked =
            json!({"generation":2,"handoff":{"source_id":"101","native_input_id":old}});
        inbox.set_manager(parked.clone()).unwrap();
        let binding = json!({"provider":"claude","session":"ep/new"});
        let replay = manager(&binding, &new, Value::Null);
        // A stale revision, a missing handoff removal or a reused nonce never replays.
        assert!(
            inbox
                .replay_cutover("101", "stale", replay.clone())
                .is_err()
        );
        let mut kept = replay.clone();
        kept["handoff"] = parked["handoff"].clone();
        assert!(inbox.replay_cutover("101", &revision, kept).is_err());
        assert!(
            inbox
                .replay_cutover("101", &revision, manager(&binding, &old, Value::Null))
                .is_err()
        );
        assert_eq!(inbox.message("101")["state"], "accepted");

        inbox
            .replay_cutover("101", &revision, replay.clone())
            .unwrap();
        let replayed = inbox.message("101").clone();
        assert_eq!(replayed["state"], "sending");
        assert_eq!(replayed["native_input_id"], new);
        assert_eq!(replayed["native_binding"], binding);
        assert!(replayed["native_turn_id"].is_null());
        assert_eq!(
            replayed["replayed_from"],
            json!({"native_input_id":old,"native_binding":old_binding,"native_turn_id":"old-turn"})
        );
        assert!(inbox.manager()["handoff"].is_null());

        // A source replays at most once, even under another handoff.
        inbox
            .settled_input("101", manager(&binding, &new, json!("new-turn")))
            .unwrap();
        parked["handoff"]["native_input_id"] = json!(new);
        inbox.set_manager(parked).unwrap();
        let again = manager(
            &json!({"provider":"codex","session":"ep/third"}),
            &"c".repeat(64),
            Value::Null,
        );
        assert!(inbox.replay_cutover("101", &revision, again).is_err());
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failover_from_a_state_without_lineage_keeps_its_fallback() {
        let cfg = Config(
            json!({"manager_cli":"claude","manager_fallback":"codex","project_access":"vm"}),
        );
        let template = json!({"agent":"claude","name":"fixture"});
        // A dispatcher persisted before the lineage field fails over to Codex.
        let mut state = json!({"launch":template,"resume_request":{"replacement":null}});
        land_successor(&mut state, &template, "codex", "claude");
        assert_eq!(state["launch"]["agent"], "codex");
        assert_eq!(state["manager_cli"], "claude");
        assert_eq!(
            successor_agent(&cfg, &state, |_| panic!("no planned switch is pending")),
            Ok(None)
        );
        land_successor(&mut state, &template, "claude", "claude");
        assert_eq!(state["launch"], template);
        assert_eq!(state["manager_cli"], "claude");
    }

    #[test]
    fn cross_provider_successor_starts_from_a_clean_ledger() {
        let quota = |agent: &str| {
            json!({"launch":{"agent":agent},"resume_request":{
                "replacement":crate::supervisor::manager::QUOTA_REPLACEMENT,
                "binding":{"provider":"codex"},"expected_turn":{"external_input":3}}})
        };
        let status = |counter| json!({"turn":{"external_input":counter}});
        assert_eq!(
            activation_direct_input(&quota("claude"), &status(0)),
            Some(false)
        );
        assert_eq!(
            activation_direct_input(&quota("claude"), &status(3)),
            Some(true)
        );
        assert_eq!(
            activation_direct_input(&quota("codex"), &status(0)),
            Some(true)
        );
        assert_eq!(
            activation_direct_input(&quota("codex"), &status(3)),
            Some(false)
        );
    }

    #[test]
    fn a_persisted_launch_is_adopted_only_for_another_qualified_provider() {
        let template = json!({"agent":"codex","name":"fixture","cwd":"/work","options":{},
            "env":null,"cols":120,"rows":32,"initial_prompt":"",
            "manager":{"conversation_id":"c","bridge_socket":"/b.sock","auth_file":"/b.auth","native_cli":true}});
        assert!(adoptable(&template, &template));
        let mut claude = template.clone();
        claude["agent"] = json!("claude");
        assert!(adoptable(&template, &claude));
        let mut other = template.clone();
        other["agent"] = json!("opencode");
        assert!(!adoptable(&template, &other));
        for (key, value) in [("name", json!("renamed")), ("cwd", json!("/elsewhere"))] {
            let mut changed = claude.clone();
            changed[key] = value;
            assert!(!adoptable(&template, &changed), "{key}");
        }
        let mut bridge = claude.clone();
        bridge["manager"]["native_cli"] = json!(false);
        assert!(!adoptable(&template, &bridge));
        assert!(!adoptable(&template, &Value::Null));
    }

    #[test]
    fn a_planned_switch_lands_only_on_a_healthy_plain_vm_successor() {
        let cfg = |agent: &str, access: &str, calls: bool| {
            let mut cfg = Config(json!({"manager_cli":agent,"project_access":access}));
            if calls {
                cfg.0["calls"] = json!({});
            }
            cfg
        };
        let state = |lineage: Option<&str>, active: &str| {
            let mut state = json!({"launch":{"agent":active}});
            if let Some(lineage) = lineage {
                state["manager_cli"] = json!(lineage);
            }
            state
        };
        let unused = |_: &str| -> bool { panic!("health checked without a pending switch") };
        // No pending switch: the lineage already runs under the configured provider.
        assert_eq!(
            successor_agent(&cfg("codex", "vm", false), &state(None, "codex"), unused),
            Ok(None)
        );
        assert_eq!(
            successor_agent(
                &cfg("claude", "vm", false),
                &state(Some("claude"), "claude"),
                unused
            ),
            Ok(None)
        );
        // A pending switch lands when every precondition holds.
        let healthy = |agent: &str| agent == "claude";
        assert_eq!(
            successor_agent(&cfg("claude", "vm", false), &state(None, "codex"), healthy),
            Ok(Some("claude"))
        );
        assert_eq!(
            successor_agent(
                &cfg("codex", "vm", false),
                &state(Some("claude"), "claude"),
                |agent| agent == "codex"
            ),
            Ok(Some("codex"))
        );
        // Otherwise the successor keeps its predecessor's provider.
        for (cfg, healthy) in [
            (cfg("claude", "vm", false), false),
            (cfg("claude", "enrolled", false), true),
            (cfg("claude", "", false), true),
            (cfg("claude", "vm", true), true),
        ] {
            assert!(successor_agent(&cfg, &state(Some("codex"), "codex"), |_| healthy).is_err());
        }
    }

    #[test]
    fn only_a_quiet_steered_manager_without_dispatcher_effects_is_replaced() {
        let quiet = json!({"retirement_ready":true,
            "turn":{"state":"idle","externally_steered":true,"external_input":1}});
        let idle = json!({"input":null});
        assert!(steered_replacement_ready(&idle, &quiet, true));
        // An unsettled Discord turn or publication keeps its original custody.
        assert!(!steered_replacement_ready(
            &json!({"input":{"operation":"x"}}),
            &quiet,
            true
        ));
        assert!(!steered_replacement_ready(&idle, &quiet, false));
        let queued = json!({"input":null,"worker_actions":{"a":{"kind":"send","state":"queued"}}});
        assert!(!steered_replacement_ready(&queued, &quiet, true));
        // The owner's own turn or tool calls are still running.
        let mut busy = quiet.clone();
        busy["retirement_ready"] = json!(false);
        assert!(!steered_replacement_ready(&idle, &busy, true));
    }

    #[test]
    fn selected_refusal_survives_restart_and_only_renews_unsubmitted_text() -> io::Result<()> {
        use crate::providers::{codex_proof, codex_receipt};
        for (voice, bound, selected) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            (true, true, false),
        ] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            let dir = root.join("selected");
            runtime::private_dir(&root)?;
            runtime::private_dir(&dir)?;
            let parent = Config(
                json!({"enabled":true,"mode":"personal","installation_id":"fixture",
                "owner_id":"300","application_id":"200","dm_channel_id":"400","manager_cli":"claude",
                "project_access":"vm","daemon_socket":root.join("daemon.sock"),
                "supervisor":{"state_dir":root},"calls":{"mode":"personal-command"}}),
            );
            let cfg = if selected {
                slots::select(&parent, "codex")?
            } else {
                parent
            };
            let owner = Manager::new(&cfg)?;
            let session = "ep/manager";
            let instance = codex_receipt::instance("token");
            let binding = json!({"session":session,"session_instance":instance,"provider":"codex",
                "native_session_id":"019dc0a0-6bd5-71e1-9bd7-629de956bfe4",
                "conversation_id":format!("discord-teammate-{}",slots::discussion(&cfg)?)});
            let generation = runtime::random_id()?;
            let mut scope = json!({"application_id":"200","owner_id":"300","channel_id":"400",
                "installation_id":"fixture","supervisor_socket":cfg.text("daemon_socket"),
                "discussion_slot":"codex","binding":binding,"call_place":root,
                "launch":{"agent":"codex","manager":{"native_cli":true,"conversation_id":binding["conversation_id"]}},
                "control_generation":generation,"voice_arm":{"registration":generation,"endpoint":"ep",
                    "guild_id":"500","room_id":"600","id":runtime::random_id()?}});
            if !selected {
                scope
                    .as_object_mut()
                    .unwrap()
                    .shift_remove("discussion_slot");
            }
            let mut inbox = Inbox::open(&dir, &cfg)?;
            inbox.checkpoint("100")?;
            let row = if voice {
                let origin =
                    crate::discord::call_origin::origin(&scope, &"1".repeat(32), 1, 1, "hello")?;
                inbox.admit_voice(&scope, origin, "hello")?
            } else {
                inbox.admit(&source(&cfg, "101"))?.unwrap()
            };
            let id = if voice {
                field(&row, "operation_id")
            } else {
                "101"
            };
            let composer = owner.composer(
                &row,
                &json!({"ready_for_input":true,"binding":binding,
                "turn":{"external_input":0,"state":"idle"}}),
                "",
            )?;
            let op = operation("semantic")?;
            let manager = json!({"session":session,"binding":binding,"input":{
                "operation":op,"source_id":id,"composer":composer}});
            inbox.cutover(id, field(&row, "revision"), manager.clone())?;
            let mut proof = codex_proof::Ledger::open(&dir, &binding)?;
            if bound {
                codex_receipt::bind(&root, &op, session, &instance, field(&composer, "text"))?;
                assert!(!codex_receipt::manager_dispatch(
                    &dir, &op, &composer, false
                )?);
                let file = dir
                    .join("semantic")
                    .join(format!("{:x}.json", Sha256::digest(&op)));
                runtime::FAIL_WRITE.with(|f| f.replace(Some((file, false))));
                assert!(
                    codex_receipt::reject_voice(
                        io::Error::other(codex_receipt::VoiceWithdrawn),
                        &dir,
                        &mut proof,
                        &op,
                        &composer,
                        None,
                    )
                    .is_err()
                );
            } else {
                codex_receipt::reject_selected(&root, &dir, &op, session, &instance, &composer)?;
            }
            drop(inbox);
            let mut inbox = Inbox::open(&dir, &cfg)?;
            let receipt = if bound {
                codex_receipt::load(
                    &dir,
                    &op,
                    session,
                    "token",
                    field(&binding, "native_session_id"),
                )?
                .unwrap()["receipt"]
                    .clone()
            } else {
                codex_receipt::unadmitted_rejection(&root, &op, session)?.unwrap()
            };
            let observed = codex_proof::input_status(
                &codex_proof::Ledger::snapshot(&dir, &binding)?,
                field(&composer["manager_admission"], "nonce"),
            );
            let check = |inbox: &mut Inbox, proof: &Value, status: &Value| {
                consume_selected_refusal(&scope, inbox, &manager, proof, status, None)
            };
            for (key, value) in [
                ("state", "prepared"),
                ("state", "running"),
                ("native_input_id", "other"),
                ("native_turn_id", "possible"),
            ] {
                let mut uncertain = observed.clone();
                uncertain[key] = json!(value);
                assert_eq!(
                    check(&mut inbox, &receipt, &uncertain)?,
                    SelectedRefusal::Reconcile
                );
            }
            let mut changed = receipt.clone();
            changed["composer_hash"] = json!("changed");
            assert_eq!(
                check(&mut inbox, &changed, &observed)?,
                SelectedRefusal::Reconcile
            );
            assert_eq!(inbox.manager(), &manager);
            assert_eq!(inbox.message(id)["state"], "sending");
            if voice && selected {
                let readouts = crate::discord::call_runtime::Readouts::default();
                assert_eq!(
                    consume_selected_refusal(
                        &scope,
                        &mut inbox,
                        &manager,
                        &receipt,
                        &observed,
                        Some((&dir, &readouts)),
                    )?,
                    SelectedRefusal::Reconcile
                );
                assert_eq!(inbox.manager(), &manager);
            }
            assert_eq!(
                check(&mut inbox, &receipt, &observed)?,
                SelectedRefusal::Settled
            );
            let mut inbox = Inbox::open(&dir, &cfg)?;
            assert_eq!(
                check(&mut inbox, &receipt, &observed)?,
                SelectedRefusal::Reconcile
            );
            if voice {
                assert!(inbox.manager()["input"].is_null());
                assert_eq!(inbox.message(id)["state"], "withdrawn");
                assert!(inbox.message(id)["text"].is_null());
            } else {
                let retry = inbox.manager().clone();
                assert_eq!(retry["input"]["composer"], composer);
                assert_ne!(retry["input"]["operation"], op);
                assert_eq!(retry["input"]["draft_retry"], "prepared");
                assert_eq!(inbox.message(id)["state"], "sending");
                assert_eq!(
                    inbox.begin_draft_retry(&retry)?["input"]["draft_retry"],
                    "executing"
                );
                assert!(inbox.begin_draft_retry(&retry).is_err());
            }
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn only_an_exact_pre_effect_draft_refusal_renews_a_cutover() {
        let mut input = json!({"operation":"original","composer":{
            "session":"ep/dispatcher","session_instance":"instance",
            "manager_admission":{"binding":{"native_generation":"current"}}}});
        let receipt = json!({"operation_id":"original","session":"ep/dispatcher",
            "session_instance":"instance","state":"rejected",
            "rejection_code":crate::shim::manager_terminal::CODE});
        assert!(exact_draft_refusal(&input, &receipt));
        for (key, value) in [
            ("operation_id", "earlier"),
            ("session", "ep/other"),
            ("session_instance", "previous"),
            ("state", "outcome_unknown"),
            ("rejection_code", "structured_unsupported"),
            ("native_turn_id", "turn"),
            ("native_input_id", "input"),
            ("native_generation", "replaced"),
        ] {
            let mut changed = receipt.clone();
            changed[key] = json!(value);
            assert!(!exact_draft_refusal(&input, &changed), "{key}");
        }
        input["turn_id"] = json!("turn");
        assert!(!exact_draft_refusal(&input, &receipt));
    }

    #[derive(Clone, Copy)]
    enum LiveSource {
        Exact,
        Unavailable,
        Edited,
        Deleted,
        RecipientMoved,
        RecipientDeleted,
    }

    struct MockDiscord {
        source: std::rc::Rc<std::cell::Cell<LiveSource>>,
        outcome: RefCell<Post>,
        posted: RefCell<Vec<(String, String)>>,
    }

    impl Audience for MockDiscord {
        fn post_view(&self, cfg: &Config, nonce: &str, payload: &Value) -> Post {
            match self.post(cfg, nonce, field(payload, "content"), None, &[]) {
                Post::Acknowledged(mut msg) => {
                    msg["type"] = json!(0);
                    msg["components"] = payload["components"].clone();
                    msg["flags"] = payload["flags"].clone();
                    msg["embeds"] = json!([]);
                    Post::Acknowledged(msg)
                }
                other => other,
            }
        }

        fn current(&self, cfg: &Config, id: &str) -> io::Result<Option<Value>> {
            let mut message = source(cfg, id);
            match self.source.get() {
                LiveSource::Exact => {}
                LiveSource::Unavailable => return Err(io::ErrorKind::TimedOut.into()),
                LiveSource::Deleted => return Ok(None),
                LiveSource::Edited => {
                    message["content"] = json!("edited while disconnected");
                    message["edited_timestamp"] = json!("2026-11-26T01:00:00Z");
                }
                LiveSource::RecipientMoved if id == "105" => message["channel_id"] = json!("999"),
                LiveSource::RecipientDeleted if id == "105" => return Ok(None),
                LiveSource::RecipientMoved | LiveSource::RecipientDeleted => {}
            }
            Ok(Some(message))
        }

        fn verify(&self, cfg: &Config) -> io::Result<()> {
            assert_eq!(cfg.text("dm_channel_id"), "400");
            Ok(())
        }

        fn admit(
            &self,
            cfg: &Config,
            inbox: &mut Inbox,
            source: &Value,
        ) -> io::Result<Option<Value>> {
            if let Some(route) = super::super::team_thread::Route::configured(cfg)? {
                return inbox.admit_team(cfg, &route, source);
            }
            inbox.admit(source)
        }

        fn post(
            &self,
            cfg: &Config,
            nonce: &str,
            body: &str,
            recipient: Option<&str>,
            files: &[Captured],
        ) -> Post {
            if cfg.text("mode") == "teammate" {
                assert_eq!(recipient, Some("401"));
            } else {
                assert!(recipient.is_none());
            }
            self.posted
                .borrow_mut()
                .push((nonce.to_owned(), body.to_owned()));
            match self.outcome.replace(Post::Unconfirmed) {
                Post::Acknowledged(_) => Post::Acknowledged(json!({
                    "id":(101 + self.posted.borrow().len()).to_string(),
                    "author":{"id":"200","bot":true},"channel_id":cfg.text("dm_channel_id"),
                    "nonce":nonce,"content":body,
                    "attachments":files.iter().enumerate().map(|(i, item)| json!({
                        "id":(10_000 + 10*self.posted.borrow().len() + i).to_string(),
                        "filename":item.file.name,"size":item.file.size
                    })).collect::<Vec<_>>()
                })),
                result => result,
            }
        }
    }

    fn source(cfg: &Config, id: &str) -> Value {
        let mut row = json!({"id":id, "type":0, "channel_id":cfg.text("dm_channel_id"),"content":if id=="100" {"x".repeat(3500)} else {"hello".into()},
            "author":{"id":cfg.text("owner_id")},"attachments":[]});
        if cfg.text("mode") == "teammate" {
            row["guild_id"] = json!("2000");
            if id == "105" {
                row["author"]["id"] = json!("401");
            }
            row["webhook_id"] = row["author"]["id"].clone();
            row["author"]["bot"] = json!(true);
        }
        row
    }

    struct Record {
        row: Value,
        binding: Value,
        launch: Value,
        composer: Value,
        sends: usize,
        refusal: Value,
        input_observed: bool,
        direct_input: bool,
        wrong_turn: bool,
        wrong_binding: bool,
        snapshot_busy: bool,
        custody_changed: bool,
        completed: bool,
        startup_receipt: Option<Value>,
        provider: &'static str,
        note: String,
        controls: bool,
    }

    impl Record {
        fn respond(&mut self, endpoint: &str, request: Value) -> Value {
            let mut response = match field(&request, "op") {
                "owner_launch_status" => json!({
                    "op":"owner_launch_status", "subject_operation_id":request["subject_operation_id"],
                    "operation_outcome":self.startup_receipt.as_ref()
                        .filter(|receipt| receipt.is_object())
                        .cloned()
                        .unwrap_or_else(|| json!({"state":"unknown_operation"}))
                }),
                "owner_launch" => {
                    assert!(self.launch.is_null(), "manager launched more than once");
                    self.launch = request["launch"].clone();
                    assert!(
                        self.launch["env"].is_null(),
                        "Discord credentials must not cross into native launch environment"
                    );
                    assert!(self.launch["manager"].get("token").is_none());
                    let conversation = &self.launch["manager"]["conversation_id"];
                    self.row = json!({"id":format!("{endpoint}/local"),"endpoint_id":endpoint,
                        "agent":self.provider,"role":"manager","manager_conversation_id":conversation,
                        "cwd":self.launch["cwd"],"status":{"Process":if self.startup_receipt.is_some() {"exited"} else {"running"}},
                        "capabilities":{"session_instance":"incarnation"}});
                    self.binding = json!({"session":self.row["id"],"session_instance":"incarnation",
                        "conversation_id":conversation,"provider":self.provider,"native_session_id":"provider-thread",
                        "native_generation":"native","observation_generation":"observed","login_epoch":"account"});
                    json!({"op":"launch","operation_id":request["operation_id"],"session":self.row})
                }
                "list" if self.row["choice_worker"].is_object() => {
                    json!({"op":"list","sessions":[self.row,self.row["choice_worker"]]})
                }
                "list" => json!({"op":"list","sessions":[self.row]}),
                "manager_retire_status" | "manager_retire" => {
                    assert_eq!(self.row["status"]["Process"], "exited");
                    if request["op"] == "manager_retire" {
                        self.row["retired"] = json!(request["operation_id"]);
                    }
                    json!({"op":request["op"],"operation_id":request["operation_id"],
                        "session_id":self.row["id"],"manager_retire":{
                            "operation_id":request["operation_id"],
                            "state":if self.row["retired"] == request["operation_id"] {"retired"} else {"unknown"}}})
                }
                "manager_runtime" if self.direct_input => json!({"op":"error",
                    "error_code":crate::shim::manager_terminal::CODE,
                    "error":crate::shim::manager_terminal::UNRESOLVED}),
                "manager_runtime" if self.custody_changed => json!({"op":"error",
                    "error_code":"invalid_field","error":"manager account custody was replaced"}),
                "manager_runtime" if self.snapshot_busy => json!({"op":"error",
                    "error_code":"temporarily_unavailable","error":"manager runtime snapshot is busy"}),
                "manager_runtime" => {
                    let mut binding = self.binding.clone();
                    if self.wrong_binding {
                        binding["observation_generation"] = json!("different-writer");
                    }
                    assert_eq!(
                        request["manager_runtime_request"]["session_instance"],
                        "incarnation"
                    );
                    let mut runtime = if self.row["fixture_runtime"].is_object() {
                        self.row["fixture_runtime"].clone()
                    } else {
                        json!({"ready_for_input":true,"binding":binding,"turn":{
                            "state":if self.composer.is_null() {"idle"} else {"running"},"external_input":0}})
                    };
                    runtime["native_cli"] = json!(false);
                    runtime["bridge_socket"] = self.launch["manager"]["bridge_socket"].clone();
                    runtime["auth_file"] = self.launch["manager"]["auth_file"].clone();
                    json!({"op":"manager_runtime","session_id":self.row["id"],"manager_runtime":runtime})
                }
                "semantic_send" => {
                    self.sends += 1;
                    self.composer = request["composer_send"].clone();
                    assert_eq!(self.composer["manager_admission"]["binding"], self.binding);
                    assert_eq!(self.composer["origin"]["installation_id"], "fixture");
                    assert_eq!(self.composer["origin"]["actor_id"], "300");
                    assert_eq!(self.composer["origin"]["channel_id"], "400");
                    assert_eq!(
                        self.composer["text"],
                        crate::manager_prompt::render_noted(
                            &"P".repeat(800),
                            "hello",
                            false,
                            if self.controls { 3 } else { 1 },
                            &self.note
                        )
                        .unwrap()
                    );
                    if self.sends == 1 {
                        self.refusal = json!({"operation_id":request["operation_id"],"session":self.row["id"],
                            "session_instance":self.composer["session_instance"],"state":"rejected",
                            "rejection_code":crate::shim::manager_terminal::CODE});
                        json!({"op":"error","error_code":crate::shim::manager_terminal::CODE,"error":"draft"})
                    } else {
                        assert_eq!(self.sends, 2, "an uncertain renewed operation was resent");
                        json!({"op":"error","error_code":"outcome_unknown","error":"fixture lost the reply"})
                    }
                }
                "semantic_status" => {
                    if self.refusal["unanswered"] == true {
                        return json!({"op":"error","error_code":"internal","error":"receipt read failed"});
                    }
                    json!({"op":"semantic_status","operation_id":request["operation_id"],
                    "semantic_receipt":if request["operation_id"] == self.refusal["operation_id"] {
                        self.refusal.clone()
                    } else {
                        json!({"state":"unknown_operation"})
                    }})
                }
                "manager_input_status" => {
                    assert_eq!(
                        request["manager_input_status_request"],
                        self.composer["manager_admission"]
                    );
                    let lag = self
                        .row
                        .as_object_mut()
                        .unwrap()
                        .shift_remove("observe_next")
                        .is_some();
                    json!({"op":"manager_input_status","session_id":self.row["id"],
                    "manager_input_status":{
                       "state":if lag {"prepared"} else if !self.input_observed {"unknown"} else if self.completed {"completed"} else {"running"}, "external_input":0,
                       "native_input_id":self.composer["manager_admission"]["nonce"],
                       "native_turn_id":if !lag && self.input_observed {"authorized-turn"} else {""}
                    }})
                }
                "manager_resolve_call" => {
                    assert_eq!(request["manager_call"]["binding"], self.binding);
                    assert_eq!(request["manager_call"]["tool_name"], "publish");
                    json!({"op":"manager_resolve_call","session_id":self.row["id"],
                       "manager_call_proof":{"main":true, "native_input_id":self.composer["manager_admission"]["nonce"],
                           "native_turn_id":if self.wrong_turn {"old-turn"} else {"authorized-turn"},
                           "native_call_id":request["manager_call"]["host_meta"]["callId"]}})
                }
                op => panic!("unsupported fixture operation {op}"),
            };
            response["endpoint_id"] = json!(endpoint);
            response
        }
    }

    #[test]
    fn exact_rest_acknowledgement_has_distinct_evidence() {
        let dir =
            crate::test_temp::root().join(format!("r-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(
            json!({"installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400"}),
        );
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("100").unwrap();
        let (nonce, proof) = super::super::receipt::fixture_publication("deliberate reply");
        inbox
            .prepare_publication(&nonce, proof, Value::Null)
            .unwrap();
        inbox.publication_state(&nonce, "sending", None).unwrap();
        let api = MockDiscord {
            source: std::rc::Rc::new(std::cell::Cell::new(LiveSource::Exact)),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };
        let Post::Acknowledged(receipt) = api.post(&cfg, &nonce, "deliberate reply", None, &[])
        else {
            panic!("expected acknowledgement")
        };
        assert!(inbox.observe(&receipt, Observation::Rest).unwrap());
        assert_eq!(inbox.publication(&nonce)["rest_acknowledged"], true);
        assert!(inbox.publication(&nonce)["history_seen"].is_null());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn owner_dm_runs_through_bound_manager_and_exact_reply_once() {
        owner_dm_after_draft(ReplyFixture::Final);
    }

    #[test]
    fn a_sent_voice_result_waits_for_its_own_idle_turn_before_readout() {
        let mut observed = json!({"state":"completed","native_input_id":"mine","native_turn_id":"main","external_input":0});
        let mut status = json!({"turn":observed,"ready_for_input":false,"completion_pending":true});
        assert!(!can_retire_turn(&status, &observed, true, true));
        assert!(can_retire_turn(&status, &observed, true, false));
        status["completion_pending"] = json!(false);
        assert!(!can_retire_turn(&status, &observed, true, true));
        status["ready_for_input"] = json!(true);
        assert!(can_retire_turn(&status, &observed, true, true));
        assert!(can_retire_turn(&status, &observed, false, false));
        observed["completion_pending"] = json!(true);
        assert!(!can_retire_turn(&status, &observed, true, true));
        observed["completion_pending"] = json!(false);
        observed["native_turn_id"] = json!("another");
        assert!(!can_retire_turn(&status, &observed, true, true));
    }

    #[test]
    fn a_turn_closing_between_observations_preserves_the_unanswered_quota_input() {
        owner_dm_after_draft(ReplyFixture::QuotaRace);
    }

    #[test]
    fn a_turn_completed_on_the_primary_clears_its_failure() {
        owner_dm_after_draft(ReplyFixture::PrimaryRecovered);
    }

    #[test]
    fn exited_bound_manager_holds_exact_input_and_newly_queued_dm() {
        owner_dm_after_draft(ReplyFixture::BoundExit);
    }

    #[test]
    fn a_dm_the_live_dispatcher_never_received_is_sent_again() {
        owner_dm_after_draft(ReplyFixture::Refused { exited: false });
    }

    #[test]
    fn a_dm_a_stopped_dispatcher_never_received_waits_for_its_successor() {
        owner_dm_after_draft(ReplyFixture::Refused { exited: true });
    }

    #[test]
    fn an_unreachable_supervisor_never_retires_a_bound_dispatcher() {
        owner_dm_after_draft(ReplyFixture::SupervisorGone);
    }

    #[test]
    fn replaced_account_custody_holds_the_bound_dispatcher_and_tells_the_owner_once() {
        owner_dm_after_draft(ReplyFixture::CustodyChanged);
    }

    #[test]
    fn sustained_permission_hold_notifies_the_accepted_source_once() {
        owner_dm_after_draft(ReplyFixture::Permission);
    }

    #[test]
    fn held_dispatcher_tells_the_owner_once_that_a_waiting_dm_is_saved() {
        owner_dm_after_draft(ReplyFixture::StalledExit);
    }

    #[test]
    fn exited_startup_manager_reports_hold_only_with_exact_applied_launch() {
        owner_dm_after_draft(ReplyFixture::StartupExit);
    }

    #[test]
    fn an_unverified_supervisor_disables_the_dispatcher_with_its_reason() {
        let dir =
            crate::test_temp::root().join(format!("u-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":dir.join("daemon.sock"),"work_dir":dir,"manager_cli":"codex","supervisor":{"state_dir":dir}}),
        );
        let Err(reason) = Dispatcher::open(&cfg, &dir).unwrap() else {
            panic!("a missing supervisor must disable the dispatcher");
        };
        assert!(
            reason.starts_with("native dispatcher disabled: "),
            "{reason}"
        );
        assert!(reason.len() > "native dispatcher disabled: ".len());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn activation_direct_input_holds_the_prepared_message_and_surfaces_the_child_once() {
        let dir =
            crate::test_temp::root().join(format!("a-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
        let endpoint = format!("ep-{}", &digest[..8]);
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"codex","supervisor":{"state_dir":dir}}),
        );
        let listener = runtime::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(Record {
            controls: false,
            row: Value::Null,
            binding: Value::Null,
            launch: Value::Null,
            composer: Value::Null,
            sends: 0,
            refusal: Value::Null,
            input_observed: false,
            direct_input: true,
            wrong_turn: false,
            wrong_binding: false,
            snapshot_busy: false,
            custody_changed: false,
            completed: false,
            startup_receipt: None,
            provider: "codex",
            note: String::new(),
        }));
        let server = {
            let done = done.clone();
            let state = state.clone();
            let endpoint = endpoint.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let (mut socket, _) = listener.accept().unwrap();
                    let send = |socket: &mut _, frame: Value| {
                        wire::write_frame(
                            socket,
                            wire::CONTROL,
                            &serde_json::to_vec(&frame).unwrap(),
                        )
                        .unwrap();
                    };
                    let Ok((_, hello)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let hello: Value = serde_json::from_slice(&hello).unwrap();
                    assert_eq!(hello["op"], "hello");
                    send(
                        &mut socket,
                        json!({"op":"hello","protocol_version":1,"endpoint_id":endpoint,"capabilities":personal_caps()}),
                    );
                    let Ok((_, raw)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let request = serde_json::from_slice(&raw).unwrap();
                    let response = state.lock().unwrap().respond(&endpoint, request);
                    send(&mut socket, response);
                }
            })
        };
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };

        assert!(!dispatcher.blocked());
        dispatcher
            .blocked_since
            .set(Some(Instant::now() - Duration::from_secs(61)));
        assert!(dispatcher.blocked());
        dispatcher.blocked_since.set(None);

        // The owner finishes the draft while the connector waits for the send claim.
        let live = state.clone();
        super::super::receipt::fixture_before_claim(move || {
            live.lock().unwrap().direct_input = false;
        });
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert!(api.posted.borrow().is_empty());
        let prepared = inbox.manager()["activation_hold"]["notice_nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(inbox.publication(&prepared)["state"], "prepared");
        state.lock().unwrap().direct_input = true;

        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();

        let manager = inbox.manager();
        assert!(
            manager["binding"].is_null(),
            "an activation hold must not bind the direct-input child"
        );
        assert_eq!(manager["session"], format!("{endpoint}/local"));
        assert_eq!(
            manager["pending_manager_session"],
            format!("{endpoint}/local")
        );
        assert_eq!(manager["pending_manager_instance"], "incarnation");
        assert_eq!(manager["activation_hold"]["cause"], "direct_input");
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "101");
        assert_eq!(state.lock().unwrap().sends, 0);
        assert_eq!(
            api.posted.borrow().len(),
            1,
            "a repeated held tick must reuse the same notice"
        );
        let (nonce, body) = &api.posted.borrow()[0];
        assert_eq!(nonce, &prepared);
        let lower = body.to_lowercase();
        assert!(
            lower.contains("starting dispatcher") && lower.contains("direct terminal input"),
            "{body}"
        );
        assert!(
            body.contains("Don’t exit it normally or run resume-manual yet"),
            "{body}"
        );
        assert_eq!(inbox.publication(nonce)["state"], "sent");
        assert_eq!(
            inbox.publication(nonce)["proof"]["kind"],
            "manager_activation_hold"
        );

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_persisted_dispatcher_keeps_its_provider_after_the_configured_one_changes() {
        persisted_claude_dispatcher(None);
    }

    #[test]
    fn a_fresh_cross_provider_successor_gets_its_predecessor_note_once() {
        persisted_claude_dispatcher(Some(
            crate::manager_prompt::successor_note("exited", "codex", "thread", "ep/old").unwrap(),
        ));
    }

    fn persisted_claude_dispatcher(note: Option<String>) {
        let dir =
            crate::test_temp::root().join(format!("p-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
        let endpoint = format!("ep-{}", &digest[..8]);
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"codex","supervisor":{"state_dir":dir}}),
        );
        let listener = runtime::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(Record {
            controls: false,
            row: Value::Null,
            binding: Value::Null,
            launch: Value::Null,
            composer: Value::Null,
            sends: 0,
            refusal: Value::Null,
            input_observed: false,
            direct_input: false,
            wrong_turn: false,
            wrong_binding: false,
            snapshot_busy: false,
            custody_changed: false,
            completed: false,
            startup_receipt: None,
            provider: "claude",
            note: note.clone().unwrap_or_default(),
        }));
        let server = {
            let done = done.clone();
            let state = state.clone();
            let endpoint = endpoint.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let (mut socket, _) = listener.accept().unwrap();
                    let send = |socket: &mut _, frame: Value| {
                        wire::write_frame(
                            socket,
                            wire::CONTROL,
                            &serde_json::to_vec(&frame).unwrap(),
                        )
                        .unwrap();
                    };
                    let Ok((_, hello)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let hello: Value = serde_json::from_slice(&hello).unwrap();
                    assert_eq!(hello["op"], "hello");
                    send(
                        &mut socket,
                        json!({"op":"hello","protocol_version":1,"endpoint_id":endpoint,"capabilities":personal_caps()}),
                    );
                    let Ok((_, raw)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let request = serde_json::from_slice(&raw).unwrap();
                    let response = state.lock().unwrap().respond(&endpoint, request);
                    send(&mut socket, response);
                }
            })
        };
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        // The owner moved the configured provider to Codex after a Claude dispatcher started.
        let mut launch = dispatcher.scope(&cfg)["launch"].clone();
        launch["agent"] = json!("claude");
        let mut persisted =
            json!({"generation":1,"launch_operation":"launch:1:fixture","launch":launch});
        if let Some(note) = &note {
            // A Claude successor of a retired Codex dispatcher starts a fresh conversation.
            persisted["generation"] = json!(2);
            persisted["successor_note"] = json!(note);
            persisted["resume_request"] = json!({"generation":1,
                "replacement":crate::supervisor::manager::EXITED_REPLACEMENT,
                "binding":{"provider":"codex","session":"ep/old","native_session_id":"thread"},
                "expected_turn":{"state":"unknown","external_input":2}});
        }
        inbox.set_manager(persisted).unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };

        let result = dispatcher.tick(&cfg, &mut inbox, &api);
        assert!(
            result
                .as_ref()
                .err()
                .is_none_or(|error| !error.to_string().contains("launch differs")),
            "{result:?}"
        );
        let observed = state.lock().unwrap();
        assert_eq!(observed.launch, launch);
        assert_eq!(observed.sends, 1);
        assert_eq!(
            observed.composer["manager_admission"]["binding"]["provider"],
            "claude"
        );
        assert_eq!(dispatcher.scope(&cfg)["launch"], launch);
        assert_eq!(inbox.manager()["launch"], launch);
        assert!(inbox.manager()["successor_note"].is_null());
        assert_eq!(
            inbox.manager()["input"]["successor_note"].as_str(),
            note.as_deref()
        );
        drop(observed);

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_oauth_park_starts_fresh_under_the_gateway_and_replies() {
        oauth_park_to_gateway(GatewayTurn::Answered);
    }

    #[test]
    fn a_rejected_gateway_token_is_told_to_the_requester_and_the_operator() {
        oauth_park_to_gateway(GatewayTurn::Rejected);
    }

    #[test]
    fn another_failure_does_not_clear_a_refused_login() {
        oauth_park_to_gateway(GatewayTurn::Overloaded);
    }

    #[test]
    fn a_refused_login_seen_after_its_turn_settled_is_still_reported() {
        oauth_park_to_gateway(GatewayTurn::LateFailure);
    }

    #[derive(PartialEq)]
    enum GatewayTurn {
        Answered,
        Rejected,
        Overloaded,
        LateFailure,
    }

    /// A conversation parked under the OAuth login meets a host that moved to a gateway. The
    /// supervisor is a fixture; its refusal and new login epoch come from the real account check.
    fn oauth_park_to_gateway(case: GatewayTurn) {
        use crate::providers::claude::manager_account;
        const GATEWAY: &str = "https://gateway.example/v1";
        let dir =
            crate::test_temp::root().join(format!("g-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir.join("h/.claude")).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let home = dir.join("h");
        runtime::write_json(
            &home.join(".claude.json"),
            &json!({"oauthAccount":{"accountUuid":"account","organizationUuid":"org"}}),
        )
        .unwrap();
        let oauth = manager_account(&home, &Value::Null).unwrap();
        runtime::write_json(
            &home.join(".claude/settings.json"),
            &json!({"env":{"ANTHROPIC_BASE_URL":GATEWAY,"ANTHROPIC_AUTH_TOKEN":"secret-token"}}),
        )
        .unwrap();
        let gateway = manager_account(&home, &json!(GATEWAY)).unwrap();
        // The account a resume names, and the one the host uses now.
        let accounts = Arc::new(Mutex::new((oauth.clone(), gateway.clone())));

        let socket = dir.join("daemon.sock");
        let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
        let endpoint = format!("ep-{}", &digest[..8]);
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"claude","manager_gateway":GATEWAY,
            "supervisor":{"state_dir":dir}}),
        );
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let old = format!("{endpoint}/old");
        let listener = runtime::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let refused = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(Mutex::new(Record {
            controls: false,
            row: Value::Null,
            binding: Value::Null,
            launch: Value::Null,
            composer: Value::Null,
            sends: 0,
            refusal: Value::Null,
            input_observed: false,
            direct_input: false,
            wrong_turn: false,
            wrong_binding: false,
            snapshot_busy: false,
            custody_changed: false,
            completed: false,
            startup_receipt: None,
            provider: "claude",
            note: crate::manager_prompt::successor_note("parked", "claude", "conv", &old).unwrap(),
        }));
        let server = {
            let (done, state, refused) = (done.clone(), state.clone(), refused.clone());
            let (place, accounts) = (dir.clone(), accounts.clone());
            let endpoint = endpoint.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let (mut socket, _) = listener.accept().unwrap();
                    if wire::read_frame(&mut socket).is_err() {
                        continue;
                    }
                    let mut caps = personal_caps();
                    caps.extend([
                        "manager-retire",
                        "manager-retire-resume-v1",
                        crate::supervisor::manager::EXITED_RETIRE_CAP,
                    ]);
                    let (oauth, gateway) = accounts.lock().unwrap().clone();
                    runtime::write_control(
                        &mut socket,
                        &json!({"op":"hello","protocol_version":1,"endpoint_id":endpoint,"capabilities":caps}),
                    )
                    .unwrap();
                    let Ok(request) = runtime::read_control(&mut socket) else {
                        continue;
                    };
                    let ledger = runtime::read_json(&place.join("rust-text-v1.json")).unwrap();
                    let resume = crate::supervisor::manager::native_resume(&ledger["manager"]);
                    let mut response = if request["op"] == "owner_launch"
                        && resume.is_some_and(|resume| resume["binding"]["login_epoch"] != gateway)
                    {
                        assert_eq!(resume.unwrap()["binding"]["login_epoch"], oauth);
                        refused
                            .lock()
                            .unwrap()
                            .push(request["operation_id"].clone());
                        json!({"op":"error","operation_id":request["operation_id"],
                            "error_code":"invalid_field",
                            "error":"launch: Claude parking transcript has another native identity"})
                    } else {
                        let mut record = state.lock().unwrap();
                        let reply = record.respond(&endpoint, request.clone());
                        if request["op"] == "owner_launch" {
                            record.binding["login_epoch"] = json!(gateway);
                        }
                        reply
                    };
                    response["endpoint_id"] = json!(endpoint);
                    runtime::write_control(&mut socket, &response).unwrap();
                }
            })
        };
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let launch = dispatcher.scope(&cfg)["launch"].clone();
        let binding = json!({"provider":"claude","session":old,"session_instance":"parked",
            "conversation_id":launch["manager"]["conversation_id"],"native_session_id":"conv",
            "native_generation":"native","observation_generation":"observed","login_epoch":oauth});
        let request = json!({"generation":1,"binding":binding,
            "expected_turn":{"state":"idle","external_input":0}});
        let retired = crate::supervisor::manager::retirement_id(&request).unwrap();
        inbox
            .set_manager(json!({"generation":1,"launch_operation":"launch:1:fixture",
                "launch":launch,"manager_cli":"claude","session":old,"binding":binding,
                "retirement":{"operation_id":retired,"request":request}}))
            .unwrap();
        state.lock().unwrap().row =
            json!({"id":old,"status":{"Process":"exited"},"retired":retired});
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };

        // Nothing happens until a message arrives; it is refused once, then launched fresh.
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert!(refused.lock().unwrap().is_empty() && state.lock().unwrap().launch.is_null());
        inbox.admit(&source(&cfg, "101")).unwrap();
        for _ in 0..12 {
            // The fixture refuses the first send as a draft, which the dispatcher retries.
            let _ = dispatcher.tick(&cfg, &mut inbox, &api);
            if state.lock().unwrap().sends == 2 {
                break;
            }
        }
        assert_eq!(refused.lock().unwrap().len(), 1);
        assert_eq!(state.lock().unwrap().sends, 2);
        assert_eq!(inbox.manager()["binding"]["login_epoch"], json!(gateway));
        state.lock().unwrap().input_observed = true;
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert_eq!(inbox.manager()["input"]["turn_id"], "authorized-turn");

        let admission = inbox.manager()["input"]["composer"]["manager_admission"].clone();
        let finish = |outcome: &str| {
            let mut native = state.lock().unwrap();
            native.completed = true;
            let mut runtime = json!({"ready_for_input":true,"binding":native.binding,"turn":{
                "native_input_id":admission["nonce"],"native_turn_id":"authorized-turn",
                "state":"completed","external_input":0}});
            if !outcome.is_empty() {
                runtime[outcome] = json!(true);
            }
            native.row["fixture_runtime"] = runtime;
        };
        let route = |inbox: &Inbox| {
            crate::discord::service::routes::entry(
                &cfg,
                inbox,
                true,
                Some(&dispatcher),
                true,
                false,
            )
        };
        if case == GatewayTurn::Rejected {
            finish("authentication_failed");
            for _ in 0..3 {
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            }
            assert!(inbox.manager()["input"].is_null());
            let posted = api.posted.borrow().clone();
            assert_eq!(posted.len(), 1, "one notice: {posted:?}");
            assert!(posted[0].1.contains("login"), "{posted:?}");
            assert_eq!(route(&inbox)["last_failure"], "authentication_failed");
            // It survives a connector restart until a turn succeeds.
            drop(inbox);
            let mut inbox = Inbox::open(&dir, &cfg).unwrap();
            assert_eq!(route(&inbox)["last_failure"], "authentication_failed");
            // A worker may already run, so the requester is not told to repeat the request.
            assert!(posted[0].1.contains("status update before"), "{posted:?}");

            // Rotating the token under the running dispatcher holds it until it is stopped.
            runtime::write_json(
                &home.join(".claude/settings.json"),
                &json!({"env":{"ANTHROPIC_BASE_URL":GATEWAY,"ANTHROPIC_AUTH_TOKEN":"rotated"}}),
            )
            .unwrap();
            let rotated = manager_account(&home, &json!(GATEWAY)).unwrap();
            *accounts.lock().unwrap() = (gateway.clone(), rotated.clone());
            state.lock().unwrap().custody_changed = true;
            inbox.admit(&source(&cfg, "104")).unwrap();
            assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
            assert!(inbox.manager()["input"].is_null());
            {
                let mut native = state.lock().unwrap();
                let session = field(&native.row, "id").to_owned();
                native.note = crate::manager_prompt::successor_note(
                    "exited",
                    "claude",
                    "provider-thread",
                    &session,
                )
                .unwrap();
                native.row["status"]["Process"] = json!("exited");
                native.custody_changed = false;
                native.input_observed = false;
                native.completed = false;
                native.launch = Value::Null;
                native.composer = Value::Null;
                native.sends = 0;
            }
            for _ in 0..12 {
                let _ = dispatcher.tick(&cfg, &mut inbox, &api);
                if state.lock().unwrap().sends == 2 {
                    break;
                }
            }
            assert_eq!(state.lock().unwrap().sends, 2);
            assert_eq!(refused.lock().unwrap().len(), 2);
            assert_eq!(inbox.manager()["binding"]["login_epoch"], json!(rotated));
            assert_eq!(inbox.manager()["input"]["source_id"], "104");
            // The new token is not proven until a turn succeeds.
            assert_eq!(route(&inbox)["last_failure"], "authentication_failed");
        } else if case == GatewayTurn::LateFailure {
            let request = json!({"version":1,
                "conversation_id":inbox.manager()["binding"]["conversation_id"],"session_id":"local",
                "call":{"name":"publish","meta":{"claudecode/toolUseId":"tool","callId":"tool"},
                    "arguments":{"output_id":"note","sequence":1,"text":"Working on it.","final":false}}});
            let reply = publish_request(&dispatcher, &cfg, &mut inbox, &api, &request);
            assert_eq!(reply["data"]["state"], "prepared", "{reply}");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            finish("completion_pending");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(inbox.manager()["input"].is_null());
            assert!(route(&inbox)["last_failure"].is_null());
            finish("authentication_failed");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert_eq!(route(&inbox)["last_failure"], "authentication_failed");
            assert_eq!(api.posted.borrow().len(), 1);
        } else {
            let mut manager = inbox.manager().clone();
            manager["authentication_failed"] = json!(true);
            inbox.set_manager(manager).unwrap();
            let request = json!({"version":1,
                "conversation_id":inbox.manager()["binding"]["conversation_id"],"session_id":"local",
                "call":{"name":"publish","meta":{"claudecode/toolUseId":"tool","callId":"tool"},
                    "arguments":{"output_id":"reply","sequence":1,"text":"Hello again.","final":true}}});
            let reply = publish_request(&dispatcher, &cfg, &mut inbox, &api, &request);
            assert_eq!(reply["data"]["state"], "prepared", "{reply}");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            if case == GatewayTurn::Overloaded {
                finish("");
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                assert!(inbox.manager()["input"].is_null());
                assert_eq!(route(&inbox)["last_failure"], "authentication_failed");
            }
            finish("turn_succeeded");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            let posted = api.posted.borrow().clone();
            assert_eq!(posted.len(), 1, "{posted:?}");
            assert_eq!(posted[0].1, "Hello again.");
            assert!(inbox.manager()["input"].is_null());
            assert_ne!(route(&inbox)["last_failure"], "authentication_failed");
        }
        let ledger = fs::read_to_string(dir.join("rust-text-v1.json")).unwrap();
        assert!(!ledger.contains("secret-token"));

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        fs::remove_dir_all(dir).unwrap();
    }

    type RefusingSupervisor = (
        Arc<AtomicBool>,
        Arc<Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    );

    /// A supervisor that refuses every owner launch deterministically, recording each one.
    fn refusing_supervisor(dir: &Path, socket: &Path) -> RefusingSupervisor {
        // A Claude predecessor that never wrote its transcript.
        refusing_supervisor_with(dir, socket, "launch: No such file or directory")
    }

    fn refusing_supervisor_with(
        dir: &Path,
        socket: &Path,
        refusal: &'static str,
    ) -> RefusingSupervisor {
        let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
        let endpoint = format!("ep-{}", &digest[..8]);
        let listener = runtime::bind(socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let launches = Arc::new(Mutex::new(Vec::new()));
        let server = {
            let done = done.clone();
            let launches = launches.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let (mut socket, _) = listener.accept().unwrap();
                    let send = |socket: &mut _, frame: Value| {
                        wire::write_frame(
                            socket,
                            wire::CONTROL,
                            &serde_json::to_vec(&frame).unwrap(),
                        )
                        .unwrap();
                    };
                    let Ok((_, hello)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let hello: Value = serde_json::from_slice(&hello).unwrap();
                    assert_eq!(hello["op"], "hello");
                    send(
                        &mut socket,
                        json!({"op":"hello","protocol_version":1,"endpoint_id":endpoint,"capabilities":personal_caps()}),
                    );
                    let Ok((_, raw)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let request: Value = serde_json::from_slice(&raw).unwrap();
                    let mut response = match field(&request, "op") {
                        "owner_launch_status" => json!({"op":"owner_launch_status",
                            "subject_operation_id":request["subject_operation_id"],
                            "operation_outcome":{"state":"unknown_operation"}}),
                        "owner_launch" => {
                            launches
                                .lock()
                                .unwrap()
                                .push(field(&request, "operation_id").to_owned());
                            json!({"op":"error","operation_id":request["operation_id"],
                                "error_code":"invalid_field","error":refusal})
                        }
                        op => panic!("unexpected supervisor request {op}"),
                    };
                    response["endpoint_id"] = json!(endpoint);
                    send(&mut socket, response);
                }
            })
        };
        (done, launches, server)
    }

    #[test]
    fn a_refusal_that_outlives_reconstruct_marks_the_primary_failed_and_holds() {
        let dir =
            crate::test_temp::root().join(format!("p-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        // The fallback cannot take over: it fails the VM project access gate.
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"claude","manager_fallback":"codex",
            "supervisor":{"state_dir":dir}}),
        );
        let (done, launches, server) = refusing_supervisor(&dir, &socket);
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let mut launch = dispatcher.scope(&cfg)["launch"].clone();
        launch["agent"] = json!("claude");
        let request = json!({"generation":1,
            "replacement":crate::supervisor::manager::EXITED_REPLACEMENT,
            "binding":{"provider":"claude","session":"ep/old","native_session_id":"conv"},
            "expected_turn":{"state":"unknown","external_input":2}});
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:2:fixture",
                "launch":launch,"manager_cli":"claude","resume_request":request}))
            .unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };

        // The first refusal only reconstructs.
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert!(inbox.manager()["primary_failed"].is_null());

        // The fresh launch is refused too: the primary failed, and with no usable fallback
        // the dispatcher holds on the primary behind the backoff.
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
        let state = inbox.manager().clone();
        assert_eq!(state["primary_failed"], true);
        assert_eq!(state["launch"]["agent"], "claude");
        assert!(state["launch_after"].is_u64());

        // A refused fallback holds too; it never switches back to the failed primary.
        let mut fallback = state.clone();
        fallback["launch"]["agent"] = json!("codex");
        fallback["launch_operation"] = json!("launch:3:fixture");
        fallback
            .as_object_mut()
            .unwrap()
            .shift_remove("launch_after");
        inbox.set_manager(fallback).unwrap();
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
        let state = inbox.manager().clone();
        assert_eq!(state["launch"]["agent"], "codex");
        assert_eq!(state["primary_failed"], true);
        assert!(state["launch_after"].is_u64());
        assert_eq!(launches.lock().unwrap().len(), 3);

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resume_recovery_preserves_the_dm_and_budget_across_restart() {
        let dir =
            crate::test_temp::root().join(format!("rc-{}", &runtime::random_id().unwrap()[..8]));
        runtime::private_dir(&dir).unwrap();
        let socket = dir.join("daemon.sock");
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"codex","supervisor":{"state_dir":dir}}),
        );
        let (done, launches, server) = refusing_supervisor(&dir, &socket);
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let launch = dispatcher.launch();
        let previous = json!({"generation":1,"binding":{"provider":"codex","session":"ep/previous",
            "login_epoch":"account","session_instance":"parent",
            "conversation_id":launch["manager"]["conversation_id"],"native_session_id":"019dc0a0-6bd5-71e1-9bd7-629de956bfe4"},
            "expected_turn":{"state":"idle","external_input":0}});
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:1:fixture",
            "launch":launch,"resume_request":previous}))
            .unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Unconfirmed),
            posted: RefCell::new(Vec::new()),
        };
        let original = inbox.message("101").clone();
        let mut status = json!({"proof":{"attempt":1, "operation_id":"launch:1:fixture",
            "retirement":crate::supervisor::manager::retirement_id(&previous).unwrap(),
            "session_id":"1".repeat(24),"session_instance":"a".repeat(64),"request_hash":"b".repeat(64),
            "source":recovery::resume_source(inbox.late_data()).unwrap(),"retry_after":500_000}});
        for key in [
            "worker_operation",
            "voice_origin",
            "native_input_id",
            "native_completion",
            "replayed_from",
        ] {
            let mut data = inbox.late_data().clone();
            data["messages"]["101"][key] = json!("ineligible");
            assert!(recovery::resume_source(&data).is_none(), "{key}");
        }
        for key in ["voice_launch", "activation_hold", "handoff", "input"] {
            let mut data = inbox.late_data().clone();
            data["manager"][key] = json!({});
            assert!(recovery::resume_source(&data).is_none(), "{key}");
        }
        let mut unresolved = inbox.late_data().clone();
        unresolved["outbox"]["old"] = json!({"state":"uncertain"});
        assert!(recovery::resume_source(&unresolved).is_none());
        let step = |inbox: &mut Inbox, status: &Value| {
            dispatcher
                .recover_resume(&cfg, inbox, &api, inbox.manager().clone(), status)
                .unwrap();
        };
        dispatcher.fixture_reply_clock(Some(499_999));
        step(&mut inbox, &Value::Null);
        assert_eq!(dispatcher.launch_hold(), Some(("launch_unconfirmed", None)));
        step(&mut inbox, &json!({"hold":"idle_resume_unproven"}));
        assert_eq!(
            dispatcher.launch_hold(),
            Some(("idle_resume_unproven", None))
        );
        step(&mut inbox, &status);
        assert_eq!(
            dispatcher.launch_hold(),
            Some(("recovery_backoff", Some(500_000)))
        );
        dispatcher.fixture_reply_clock(Some(500_000));
        api.source.set(LiveSource::Deleted);
        step(&mut inbox, &status);
        assert_eq!(
            dispatcher.launch_hold(),
            Some(("recovery_source_changed", None))
        );
        assert_eq!(inbox.manager()["launch_operation"], "launch:1:fixture");
        api.source.set(LiveSource::Exact);
        step(&mut inbox, &status);
        inbox = Inbox::open(&dir, &cfg).unwrap();
        let retry = inbox.manager().clone();
        assert_eq!(retry["resume_recovery"], status["proof"]);
        assert!(retry["reconstruct"].is_null());
        step(&mut inbox, &status);
        assert_eq!(inbox.manager(), &retry);
        status["proof"]["attempt"] = json!(2);
        status["proof"]["operation_id"] = retry["launch_operation"].clone();
        status["proof"]["session_id"] = json!("2".repeat(24));
        status["proof"]["session_instance"] = json!("c".repeat(64));
        step(&mut inbox, &status);
        inbox = Inbox::open(&dir, &cfg).unwrap();
        let fresh = inbox.manager().clone();
        assert_ne!(fresh["launch_operation"], retry["launch_operation"]);
        assert_eq!(fresh["reconstruct"], true);
        let mut binding = previous["binding"].clone();
        binding["session_instance"] = json!("new");
        assert!(recovery::valid_successor(&retry, &binding));
        assert!(!recovery::valid_successor(&fresh, &binding));
        binding["native_session_id"] = json!("019dc0a0-6bd5-71e1-9bd7-629de956bfe5");
        assert!(!recovery::valid_successor(&retry, &binding));
        assert!(recovery::valid_successor(&fresh, &binding));
        binding["login_epoch"] = json!("changed");
        assert!(!recovery::valid_successor(&fresh, &binding));
        assert_eq!(
            fresh["successor_note"],
            predecessor_note(&previous, "codex").unwrap()
        );
        step(&mut inbox, &status);
        assert_eq!(dispatcher.launch_hold(), Some(("recovery_exhausted", None)));
        assert_eq!(inbox.manager(), &fresh);
        // An older supervisor cannot consume the new marker.
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert!(launches.lock().unwrap().is_empty());
        assert_eq!(inbox.message("101"), &original);
        assert!(api.posted.borrow().is_empty());
        dispatcher.fixture_reply_clock(None);
        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_refused_resume_reconstructs_once_then_waits_out_the_backoff() {
        let dir =
            crate::test_temp::root().join(format!("r-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"claude","supervisor":{"state_dir":dir}}),
        );
        let (done, launches, server) = refusing_supervisor(&dir, &socket);
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let launch = dispatcher.scope(&cfg)["launch"].clone();
        let request = json!({"generation":1,
            "replacement":crate::supervisor::manager::EXITED_REPLACEMENT,
            "binding":{"provider":"claude","session":"ep/old","native_session_id":"conv"},
            "expected_turn":{"state":"unknown","external_input":2}});
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:2:fixture",
                "launch":launch,"manager_cli":"claude","resume_request":request}))
            .unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };
        let now = 1_000_000;
        dispatcher.fixture_reply_clock(Some(now));

        // The refused resume becomes a fresh conversation under a new launch operation.
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        let state = inbox.manager().clone();
        assert_eq!(*launches.lock().unwrap(), ["launch:2:fixture"]);
        assert_eq!(state["resume_request"], request);
        assert!(crate::supervisor::manager::native_resume(&state).is_none());
        assert_ne!(state["launch_operation"], "launch:2:fixture");
        assert_eq!(
            state["successor_note"].as_str(),
            Some(
                crate::manager_prompt::successor_note("exited", "claude", "conv", "ep/old")
                    .unwrap()
                    .as_str()
            )
        );

        // The fresh launch is refused too: it is not reconstructed again but waits.
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
        assert_eq!(launches.lock().unwrap().len(), 2);
        assert_eq!(launches.lock().unwrap()[1], state["launch_operation"]);
        assert_eq!(
            inbox.manager()["launch_operation"],
            state["launch_operation"]
        );
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert_eq!(launches.lock().unwrap().len(), 2);

        dispatcher.fixture_reply_clock(Some(now + REPLACEMENT_BACKOFF_MS));
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
        assert_eq!(launches.lock().unwrap().len(), 3);
        dispatcher.fixture_reply_clock(None);

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_full_supervisor_delays_the_successor_without_dropping_its_conversation() {
        let dir =
            crate::test_temp::root().join(format!("f-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"claude","supervisor":{"state_dir":dir}}),
        );
        let (done, launches, server) =
            refusing_supervisor_with(&dir, &socket, "launch: session limit reached");
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let launch = dispatcher.scope(&cfg)["launch"].clone();
        let request = json!({"generation":1,
            "replacement":crate::supervisor::manager::EXITED_REPLACEMENT,
            "binding":{"provider":"claude","session":"ep/old","native_session_id":"conv"},
            "expected_turn":{"state":"unknown","external_input":2}});
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:2:fixture",
                "launch":launch,"manager_cli":"claude","resume_request":request}))
            .unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };
        let now = 1_000_000;
        for attempt in 0..3 {
            dispatcher.fixture_reply_clock(Some(now + attempt * CAPACITY_RETRY_MS));
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert_eq!(launches.lock().unwrap().len() as u64, attempt + 1);
            let state = inbox.manager();
            assert!(crate::supervisor::manager::native_resume(state).is_some());
            assert!(state["successor_note"].is_null() && state["primary_failed"].is_null());
        }
        dispatcher.fixture_reply_clock(None);

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_retry_after_the_backoff_launches_under_a_fresh_operation() {
        let dir =
            crate::test_temp::root().join(format!("o-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"claude","supervisor":{"state_dir":dir}}),
        );
        let (done, launches, server) = refusing_supervisor(&dir, &socket);
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let launch = dispatcher.scope(&cfg)["launch"].clone();
        let request = json!({"generation":1,
            "replacement":crate::supervisor::manager::EXITED_REPLACEMENT,
            "binding":{"provider":"claude","session":"ep/old","native_session_id":"conv"},
            "expected_turn":{"state":"unknown","external_input":2}});
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:2:fixture",
                "launch":launch,"manager_cli":"claude","resume_request":request}))
            .unwrap();
        inbox.admit(&source(&cfg, "101")).unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };
        let now = 1_000_000;
        dispatcher.fixture_reply_clock(Some(now));
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());

        // The supervisor rejects an operation issued over an hour ago, so a retry
        // behind the backoff never reuses the refused one.
        dispatcher.fixture_reply_clock(Some(now + REPLACEMENT_BACKOFF_MS));
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
        let launched = launches.lock().unwrap().clone();
        assert_eq!(launched.len(), 3);
        assert_ne!(launched[2], launched[1]);
        assert_eq!(inbox.manager()["launch_operation"], launched[2]);
        dispatcher.fixture_reply_clock(None);

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reconstructed_quota_successor_replays_the_exhausted_input() {
        let dir =
            crate::test_temp::root().join(format!("q-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"claude","supervisor":{"state_dir":dir}}),
        );
        let (done, _launches, server) = refusing_supervisor(&dir, &socket);
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        // The exhausted Claude dispatcher had accepted 101 before its quota ran out.
        let row = inbox.admit(&source(&cfg, "101")).unwrap().unwrap();
        let revision = field(&row, "revision").to_owned();
        let old = "a".repeat(64);
        let binding = json!({"provider":"claude","session":"ep/old",
            "native_session_id":"conv","conversation_id":"c"});
        let input = |turn: Value| {
            json!({"binding":binding,"input":{"turn_id":turn,"source_id":"101",
                "composer":{"manager_admission":{"nonce":old}}}})
        };
        inbox.cutover("101", &revision, input(Value::Null)).unwrap();
        inbox
            .settled_input("101", input(json!("old-turn")))
            .unwrap();
        let request = json!({"generation":1,"binding":binding,
            "replacement":crate::supervisor::manager::QUOTA_REPLACEMENT,
            "expected_turn":{"state":"completed","external_input":1}});
        let mut retained = request.clone();
        retained["exhausted_input"] = json!({"source_id":"101",
            "composer":{"manager_admission":{"nonce":old}}});
        // Without a fallback the same provider was to resume its own thread: no handoff.
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:2:fixture",
                "launch":dispatcher.scope(&cfg)["launch"],"manager_cli":"claude",
                "resume_request":request,"history":[retained]}))
            .unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(LiveSource::Exact).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };

        // The refused resume starts a fresh conversation, which lacks 101.
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        let state = inbox.manager();
        assert_eq!(state["reconstruct"], true);
        assert_eq!(
            state["handoff"],
            json!({"source_id":"101","native_input_id":old})
        );

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failover_successor_replays_the_exhausted_input_exactly_once() {
        replayed_handoff(LiveSource::Exact);
    }

    #[test]
    fn a_failover_successor_drops_a_replay_whose_source_is_gone() {
        replayed_handoff(LiveSource::Deleted);
    }

    fn replayed_handoff(live: LiveSource) {
        let dir =
            crate::test_temp::root().join(format!("h-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
        let endpoint = format!("ep-{}", &digest[..8]);
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"codex","manager_fallback":"claude",
            "supervisor":{"state_dir":dir}}),
        );
        let listener = runtime::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(Record {
            controls: false,
            row: Value::Null,
            binding: Value::Null,
            launch: Value::Null,
            composer: Value::Null,
            sends: 0,
            refusal: Value::Null,
            input_observed: false,
            direct_input: false,
            wrong_turn: false,
            wrong_binding: false,
            snapshot_busy: false,
            custody_changed: false,
            completed: false,
            startup_receipt: None,
            provider: "claude",
            note: String::new(),
        }));
        let server = {
            let done = done.clone();
            let state = state.clone();
            let endpoint = endpoint.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let (mut socket, _) = listener.accept().unwrap();
                    let send = |socket: &mut _, frame: Value| {
                        wire::write_frame(
                            socket,
                            wire::CONTROL,
                            &serde_json::to_vec(&frame).unwrap(),
                        )
                        .unwrap();
                    };
                    let Ok((_, hello)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let hello: Value = serde_json::from_slice(&hello).unwrap();
                    assert_eq!(hello["op"], "hello");
                    send(
                        &mut socket,
                        json!({"op":"hello","protocol_version":1,"endpoint_id":endpoint,"capabilities":personal_caps()}),
                    );
                    let Ok((_, raw)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let request = serde_json::from_slice(&raw).unwrap();
                    let response = state.lock().unwrap().respond(&endpoint, request);
                    send(&mut socket, response);
                }
            })
        };
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        // The exhausted Codex dispatcher had accepted 101 before its quota ran out.
        let row = inbox.admit(&source(&cfg, "101")).unwrap().unwrap();
        let revision = field(&row, "revision").to_owned();
        let old = "a".repeat(64);
        let old_binding = json!({"provider":"codex","session":"ep/old","conversation_id":"c"});
        let input = |turn: Value| {
            json!({"binding":old_binding,"input":{"turn_id":turn,"source_id":"101",
                "composer":{"manager_admission":{"nonce":old}}}})
        };
        inbox.cutover("101", &revision, input(Value::Null)).unwrap();
        inbox
            .settled_input("101", input(json!("old-turn")))
            .unwrap();
        let mut launch = dispatcher.scope(&cfg)["launch"].clone();
        launch["agent"] = json!("claude");
        inbox
            .set_manager(json!({"generation":2,"launch_operation":"launch:2:fixture",
                "launch":launch,"manager_cli":"codex",
                "resume_request":{"generation":1,"binding":old_binding,
                    "replacement":crate::supervisor::manager::QUOTA_REPLACEMENT,
                    "expected_turn":{"state":"completed","external_input":0}},
                "handoff":{"source_id":"101","native_input_id":old}}))
            .unwrap();
        let api = MockDiscord {
            source: std::cell::Cell::new(live).into(),
            outcome: RefCell::new(Post::Acknowledged(Value::Null)),
            posted: RefCell::new(Vec::new()),
        };

        let _ = dispatcher.tick(&cfg, &mut inbox, &api);
        let observed = state.lock().unwrap();
        let replayed = inbox.message("101").clone();
        assert!(inbox.manager()["handoff"].is_null());
        assert!(inbox.manager()["binding"].is_object());
        if matches!(live, LiveSource::Exact) {
            assert_eq!(observed.sends, 1);
            assert_eq!(observed.composer["origin"]["message_id"], "101");
            assert_eq!(replayed["state"], "sending");
            assert_eq!(replayed["replayed_from"]["native_input_id"], old);
            assert_eq!(
                replayed["native_input_id"],
                observed.composer["manager_admission"]["nonce"]
            );
            assert_eq!(inbox.manager()["input"]["source_id"], "101");
            // Sent again after a refusal, it is still the same message to Discord.
            inbox.requeue_refused().unwrap();
            let waiting = inbox.message("101").clone();
            assert_eq!(waiting["state"], "prepared");
            let seen = inbox.admit(&source(&cfg, "101")).unwrap().unwrap();
            assert_eq!(seen, waiting);
        } else {
            assert_eq!(observed.sends, 0);
            assert_eq!(replayed["state"], "accepted");
            assert_eq!(replayed["native_input_id"], old);
            assert!(inbox.manager()["input"].is_null());
        }
        drop(observed);

        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        drop(dispatcher);
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconnected_owner_dm_drops_the_edited_source_without_sending() {
        owner_dm_after_draft(ReplyFixture::Edited);
    }

    #[test]
    fn ordered_publications_wait_for_exact_receipts_after_an_uncertain_send() {
        owner_dm_after_draft(ReplyFixture::Ordered(true));
    }

    #[test]
    #[ignore = "native completion and quiet clock qualification"]
    fn completed_enrolled_partial_quiet_check_survives_a_later_turn() {
        owner_dm_after_draft(ReplyFixture::Ordered(false));
    }

    #[test]
    fn file_publications_recheck_a_held_pin_and_release_the_confirmed_prefix() {
        owner_dm_after_draft(ReplyFixture::Files);
    }

    #[test]
    fn exited_manager_withdraws_throttled_publication_only_after_retirement() {
        owner_dm_after_draft(ReplyFixture::ExitAfterThrottle);
    }

    #[test]
    fn exited_manager_waits_for_uncertain_send_then_withdraws_its_prepared_tail() {
        owner_dm_after_draft(ReplyFixture::ExitAfterLostAck);
    }

    #[test]
    fn directed_publication_rechecks_a_participant_and_holds_the_original_nonce() {
        owner_dm_after_draft(ReplyFixture::Directed);
    }

    #[test]
    fn a_codex_publication_can_reach_the_bridge_before_the_observer_records_its_turn() {
        owner_dm_after_draft(ReplyFixture::EarlyPublish);
    }

    #[test]
    fn retired_publication_of_a_finished_turn_cannot_be_republished() {
        owner_dm_after_draft(ReplyFixture::RetiredReplay);
    }

    #[test]
    fn presentation_rechecks_the_owner_at_claim_and_rejects_duplicate_finals() {
        owner_dm_after_draft(ReplyFixture::Presentation(false));
    }

    #[test]
    fn a_429_cannot_retry_a_card_for_a_replaced_worker_with_the_same_note() {
        owner_dm_after_draft(ReplyFixture::Presentation(true));
    }

    enum ReplyFixture {
        Presentation(bool),
        Final,
        BoundExit,
        Permission,
        StalledExit,
        CustodyChanged,
        SupervisorGone,
        StartupExit,
        Edited,
        Ordered(bool),
        Files,
        ExitAfterThrottle,
        ExitAfterLostAck,
        Directed,
        PrimaryRecovered,
        QuotaRace,
        EarlyPublish,
        RetiredReplay,
        Refused { exited: bool },
    }

    fn publish_bridge(
        dispatcher: &Dispatcher,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        arguments: Value,
        tool_id: &str,
    ) -> Value {
        let request = json!({
            "version":1,"conversation_id":inbox.manager()["binding"]["conversation_id"],"session_id":"local",
            "call":{"name":"publish","arguments":arguments,
                "meta":{"callId":tool_id,"threadId":"provider-thread","sessionId":"provider-thread",
                    "x-codex-turn-metadata":{"turn_id":"authorized-turn","thread_id":"provider-thread","session_id":"provider-thread"}}}
        });
        publish_request(dispatcher, cfg, inbox, api, &request)
    }

    fn publish_request(
        dispatcher: &Dispatcher,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        request: &Value,
    ) -> Value {
        let body = serde_json::to_vec(request).unwrap();
        let mut stream = std::os::unix::net::UnixStream::connect(&dispatcher.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(stream,
            "POST /manager/call HTTP/1.0\r\nHost: voice\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            dispatcher.credential, body.len()
        ).unwrap();
        stream.write_all(&body).unwrap();
        dispatcher.serve_tool(cfg, inbox, api).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    fn directed_publication(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        dir: &Path,
    ) {
        let body = "hello <@999> @everyone <@&990>";
        let base = json!({"output_id":"directed","sequence":1,"text":body,"final":true});
        let call = |inbox: &mut Inbox, id: &str, message: Option<&str>| {
            let mut args = base.clone();
            args["recipient_id"] = json!(id);
            if let Some(message) = message {
                args["recipient_message_id"] = json!(message);
            }
            publish_bridge(dispatcher, cfg, inbox, api, args, "directed-call")
        };
        assert_eq!(call(&mut inbox, "401", None)["error"], "unconfirmed");
        assert_eq!(call(&mut inbox, "401", Some("101"))["error"], "unconfirmed");
        api.source.set(LiveSource::RecipientMoved);
        assert_eq!(call(&mut inbox, "401", Some("105"))["error"], "unconfirmed");
        assert!(inbox.pending_publications().is_empty());
        api.source.set(LiveSource::Exact);
        assert_eq!(
            call(&mut inbox, "401", Some("105"))["data"]["state"],
            "prepared"
        );
        let state = inbox.manager().clone();
        let nonce = field(&state["input"], "final_nonce");
        let mut revoked = cfg.clone();
        revoked.0["trusted_webhook_ids"] = json!(["300"]);
        assert!(
            dispatcher
                .deliver(&revoked, &mut inbox, api, &state, 100)
                .is_err()
        );
        let source = api.source.clone();
        super::super::receipt::fixture_before_claim(move || {
            source.set(LiveSource::RecipientDeleted)
        });
        assert!(
            dispatcher
                .deliver(cfg, &mut inbox, api, &state, 100)
                .is_err()
        );
        assert_eq!(inbox.publication(nonce)["state"], "prepared");
        assert!(api.posted.borrow().is_empty());
        assert_eq!(
            call(&mut inbox, "401", Some("105"))["data"]["state"],
            "prepared"
        );
        assert_eq!(call(&mut inbox, "401", Some("106"))["error"], "unconfirmed");
        api.source.set(LiveSource::Exact);
        let original = api.source.clone();
        super::super::receipt::fixture_before_claim(move || original.set(LiveSource::Deleted));
        assert!(
            dispatcher
                .deliver(cfg, &mut inbox, api, &state, 100)
                .is_err()
        );
        assert_eq!(inbox.publication(nonce)["state"], "prepared");
        assert!(api.posted.borrow().is_empty());
        api.source.set(LiveSource::Exact);
        dispatcher
            .deliver(cfg, &mut inbox, api, &state, 100)
            .unwrap();
        let retry_at = inbox.publication(nonce)["retry_at"].as_u64().unwrap();
        dispatcher
            .deliver(cfg, &mut inbox, api, &state, retry_at)
            .unwrap();
        drop(inbox);

        let mut inbox = Inbox::open(dir, cfg).unwrap();
        assert_eq!(
            call(&mut inbox, "401", Some("105"))["data"]["state"],
            "uncertain"
        );
        dispatcher
            .deliver(cfg, &mut inbox, api, &state, 100)
            .unwrap();
        let rendered = format!("<@401> {body}");
        assert_eq!(
            *api.posted.borrow(),
            vec![(nonce.to_owned(), rendered.clone()); 2]
        );
        let mut receipt = json!({"id":"106","guild_id":"2000","channel_id":"400",
            "author":{"id":"200","bot":true},"nonce":nonce,"content":body});
        assert!(!inbox.observe(&receipt, Observation::Gateway).unwrap());
        receipt["content"] = json!(rendered);
        assert!(inbox.observe(&receipt, Observation::Gateway).unwrap());
        assert_eq!(
            call(&mut inbox, "401", Some("105"))["data"]["state"],
            "sent"
        );
    }

    struct PinAudience<'a> {
        inner: &'a MockDiscord,
        override_source: Arc<std::sync::atomic::AtomicU8>,
    }

    impl Audience for PinAudience<'_> {
        fn current(&self, cfg: &Config, id: &str) -> io::Result<Option<Value>> {
            match self.override_source.load(Ordering::Acquire) {
                1 => {
                    let mut edited = source(cfg, id);
                    edited["content"] = json!("edited while the pin was held");
                    edited["edited_timestamp"] = json!("2026-11-26T01:00:00Z");
                    Ok(Some(edited))
                }
                2 => Ok(None),
                _ => self.inner.current(cfg, id),
            }
        }

        fn verify(&self, cfg: &Config) -> io::Result<()> {
            self.inner.verify(cfg)
        }

        fn post(
            &self,
            cfg: &Config,
            nonce: &str,
            body: &str,
            recipient: Option<&str>,
            files: &[Captured],
        ) -> Post {
            self.inner.post(cfg, nonce, body, recipient, files)
        }
    }

    fn file_pins(dir: &Path, note: &Value) -> Value {
        use bbolt_rs::{BucketApi, DbApi, TxApi};
        let (_pin, db) =
            crate::checkout::state::receipts::open_bolt(&dir.join("dispatcher-mail.db"), 256 << 20)
                .unwrap();
        let tx = db.begin().unwrap();
        let notes = tx.bucket(b"note-files").unwrap();
        let key = mail_store::key(&note["binding"], field(note, "id")).unwrap();
        let files = notes.bucket(key).unwrap();
        let manifest: Value = serde_json::from_slice(files.get(b"manifest").unwrap()).unwrap();
        manifest["Pins"].clone()
    }

    fn seed_pinned_prefix(dir: &Path, note: &Value, first: &str, second: &str) -> u64 {
        use bbolt_rs::{Bolt, BucketApi, BucketRwApi, DbRwAPI, TxApi, TxRwApi, TxRwRefApi};
        let path = dir.join("rust-text-v1.json");
        let mut disk = runtime::read_json(&path).unwrap();
        let template = disk["outbox"][first]["proof"].clone();
        let mut order = vec![first.to_owned(), second.to_owned()];
        for sequence in 3..=128 {
            let output = format!("file-{sequence}");
            let body = format!("part {sequence}");
            let call = format!("tool-{sequence}");
            let mut proof = template.clone();
            proof["output_id"] = json!(output);
            proof["body"] = json!(body);
            proof["arguments"]["output_id"] = json!(output);
            proof["arguments"]["text"] = json!(body);
            proof["arguments"]["sequence"] = json!(sequence);
            proof["arguments_hash"] = json!(hash(&proof["arguments"]).unwrap());
            proof["native_call_id"] = json!(call);
            proof["host_meta"]["callId"] = json!(call);
            proof["call_receipt"]["native_call_id"] = json!(call);
            let nonce = publication_nonce(&proof).unwrap();
            disk["outbox"][&nonce] = json!({
                "proof":proof,"proof_digest":hash(&proof).unwrap(),"body":body,
                "state":"sent","message_id":(200 + sequence).to_string(),"rest_acknowledged":true
            });
            verify_publication(&nonce, &disk["outbox"][&nonce]).unwrap();
            order.push(nonce);
        }
        disk["manager"]["input"]["publication_nonces"] = json!(order);
        runtime::write_json(&path, &disk).unwrap();

        let mut db = Bolt::open(dir.join("dispatcher-mail.db")).unwrap();
        let mut tx = db.begin_rw().unwrap();
        {
            let mut notes = tx.bucket_mut(b"note-files").unwrap();
            let key = mail_store::key(&note["binding"], field(note, "id")).unwrap();
            let mut files = notes.bucket_mut(key).unwrap();
            let mut manifest: Value =
                serde_json::from_slice(files.get(b"manifest").unwrap()).unwrap();
            manifest["Pins"] = Value::Object(
                order
                    .into_iter()
                    .map(|nonce| (nonce, json!([note["files"][0]["id"]])))
                    .collect(),
            );
            files
                .put(b"manifest", serde_json::to_vec(&manifest).unwrap())
                .unwrap();
        }
        let seeded = tx.id().0;
        tx.commit().unwrap();
        seeded
    }

    fn hold_writer_until_claim(
        dir: &Path,
        while_held: impl FnOnce() + 'static,
    ) -> std::thread::JoinHandle<()> {
        let writer = super::super::worker_input::lock_ledger_writer(dir).unwrap();
        let (entered, in_claim) = std::sync::mpsc::sync_channel(1);
        let effect = std::thread::spawn(move || {
            in_claim.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(writer);
        });
        let locked_dir = dir.to_owned();
        super::super::receipt::fixture_before_claim(move || {
            assert_eq!(
                super::super::worker_input::lock_ledger(&locked_dir)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
            while_held();
            entered.send(()).unwrap();
        });
        effect
    }

    fn check_file_publications(
        mut dispatcher: Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        native: &Mutex<Record>,
        dir: &Path,
        fixture: ReplyFixture,
    ) {
        let mut manager = inbox.manager().clone();
        let note = mail_store::fixture_file_selection(
            dir,
            field(&manager["binding"], "conversation_id"),
            "local",
            field(&manager["input"]["composer"]["manager_admission"], "nonce"),
        )
        .unwrap();
        manager["input"]["selected_note"] = note.clone();
        inbox.set_manager(manager).unwrap();

        let audience = PinAudience {
            inner: api,
            override_source: Default::default(),
        };
        let queue = |dispatcher: &Dispatcher, inbox: &mut Inbox, sequence| {
            let output = format!("file-{sequence}");
            let published = publish_bridge(
                dispatcher,
                cfg,
                inbox,
                &audience,
                json!({"output_id":output,"sequence":sequence,"text":format!("part {sequence}"),
                    "final":false,"file_ids":[note["files"][0]["id"]]}),
                &format!("tool-{sequence}"),
            );
            assert_eq!(published["data"]["state"], "prepared");
            inbox
                .turn_publications(inbox.manager())
                .unwrap()
                .pop()
                .unwrap()
        };
        let first = queue(&dispatcher, &mut inbox, 1);
        let snapshot = fs::read(dir.join("rust-text-v1.json")).unwrap();
        let manager = inbox.manager().clone();
        let source_during_pin = |value| {
            let injected = audience.override_source.clone();
            let mailbox = dir.join("dispatcher-mail.db");
            mail_store::fixture_while_pin_writer_held(move || {
                assert!(crate::checkout::state::receipts::open_bolt(&mailbox, 256 << 20).is_err());
                injected.store(value, Ordering::Release);
            });
        };
        source_during_pin(1);
        assert!(
            dispatcher
                .deliver(cfg, &mut inbox, &audience, &manager, 100)
                .is_err()
        );
        assert_eq!(fs::read(dir.join("rust-text-v1.json")).unwrap(), snapshot);
        assert!(file_pins(dir, &note)[&first].is_null());
        assert!(api.posted.borrow().is_empty());
        audience.override_source.store(0, Ordering::Release);

        let injected = audience.override_source.clone();
        let effect = hold_writer_until_claim(dir, move || injected.store(1, Ordering::Release));
        assert!(
            dispatcher
                .deliver(cfg, &mut inbox, &audience, &manager, 100)
                .is_err()
        );
        effect.join().unwrap();
        assert_eq!(fs::read(dir.join("rust-text-v1.json")).unwrap(), snapshot);
        assert!(file_pins(dir, &note)[&first].is_null());
        assert!(api.posted.borrow().is_empty());
        audience.override_source.store(0, Ordering::Release);

        let response_time = 90_000;
        let effect = hold_writer_until_claim(dir, move || {
            TEST_MILLIS.with(|clock| clock.set(Some(response_time)))
        });
        dispatcher
            .deliver(cfg, &mut inbox, &audience, &manager, 100)
            .unwrap();
        effect.join().unwrap();
        TEST_MILLIS.with(|clock| clock.set(None));
        let retry = inbox.publication(&first)["retry_at"].as_u64().unwrap();
        assert_eq!(retry, response_time + 60_000);
        for now in [response_time, retry - 1] {
            dispatcher
                .deliver(cfg, &mut inbox, &audience, &manager, now)
                .unwrap();
            assert_eq!(api.posted.borrow().len(), 1);
        }
        let pinned = file_pins(dir, &note);
        assert!(pinned[&first].is_array());
        assert_eq!(api.posted.borrow().len(), 1);
        if !matches!(fixture, ReplyFixture::Files) {
            let lost_ack = matches!(fixture, ReplyFixture::ExitAfterLostAck);
            let unsent = if lost_ack {
                let second = queue(&dispatcher, &mut inbox, 2);
                let state = inbox.manager().clone();
                dispatcher
                    .deliver(cfg, &mut inbox, &audience, &state, retry)
                    .unwrap();
                assert_eq!(inbox.publication(&first)["state"], "uncertain");
                second
            } else {
                first.clone()
            };
            native.lock().unwrap().row["status"]["Process"] = json!("exited");
            if lost_ack {
                dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
                assert!(inbox.manager()["retirement"].is_null());
                assert_eq!(file_pins(dir, &note), pinned);
                let ack = json!({"id":"102","channel_id":"400","author":{"id":"200","bot":true},
                    "nonce":first,"content":"part 1","attachments":[{"id":"200",
                        "filename":note["files"][0]["name"],"size":note["files"][0]["size"]}]});
                assert!(inbox.observe(&ack, Observation::Gateway).unwrap());
            }
            dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
            assert!(inbox.manager()["retirement"].is_object());
            if lost_ack {
                // Exercise compaction through withdrawal, a lost sync and the next owner's unpin.
                let mut retiring = inbox.manager().clone();
                retiring["fixture_pressure"] = json!("x".repeat(512 * 1024));
                inbox.set_manager(retiring).unwrap();
                assert_eq!(inbox.publication(&first)["state"], "sent");
            }
            dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
            assert_eq!(inbox.publication(&unsent)["state"], "prepared");
            assert_eq!(file_pins(dir, &note), pinned);
            inbox.fail_after_commit = true;
            assert!(dispatcher.tick(cfg, &mut inbox, &audience).is_err());
            assert_eq!(file_pins(dir, &note), pinned);
            let mut inbox = Inbox::open(dir, cfg).unwrap();
            assert_eq!(inbox.publication(&unsent)["state"], "withdrawn");
            assert!(inbox.publication(&unsent)["retry_at"].is_null());
            if lost_ack {
                assert_eq!(inbox.publication(&first)["state"], "sent");
            }
            dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
            assert!(file_pins(dir, &note).as_object().unwrap().is_empty());
            assert_eq!(inbox.manager()["generation"], 2);
            assert!(inbox.pending_publications().is_empty());
            assert_eq!(api.posted.borrow().len(), if lost_ack { 2 } else { 1 });
            return;
        }
        source_during_pin(2);
        assert!(
            dispatcher
                .deliver(cfg, &mut inbox, &audience, &manager, retry)
                .is_err()
        );
        assert_eq!(file_pins(dir, &note), pinned);
        assert_eq!(api.posted.borrow().len(), 1);
        assert_eq!(inbox.publication(&first)["state"], "prepared");
        audience.override_source.store(0, Ordering::Release);

        dispatcher
            .deliver(cfg, &mut inbox, &audience, &manager, retry)
            .unwrap();
        assert_eq!(inbox.publication(&first)["state"], "uncertain");
        assert_eq!(file_pins(dir, &note), pinned);
        drop(inbox);
        drop(dispatcher);
        dispatcher = Dispatcher::open(cfg, dir).unwrap().unwrap();
        inbox = Inbox::open(dir, cfg).unwrap();
        dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
        assert_eq!(file_pins(dir, &note), pinned);
        assert_eq!(api.posted.borrow().len(), 2);

        let received = json!({"id":"102","channel_id":"400","author":{"id":"200","bot":true},
            "nonce":first,"content":"part 1","attachments":[{"id":"200","filename":note["files"][0]["name"],
                "size":note["files"][0]["size"]}]});
        assert!(inbox.observe(&received, Observation::Gateway).unwrap());
        drop(inbox);
        drop(dispatcher);
        dispatcher = Dispatcher::open(cfg, dir).unwrap().unwrap();
        inbox = Inbox::open(dir, cfg).unwrap();
        assert_eq!(file_pins(dir, &note), pinned);
        dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
        assert!(file_pins(dir, &note)[&first].is_null());

        let second = queue(&dispatcher, &mut inbox, 2);
        api.outcome.replace(Post::Acknowledged(Value::Null));
        dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
        assert_eq!(inbox.publication(&second)["state"], "sent");
        assert!(file_pins(dir, &note)[&second].is_null());
        assert!(!inbox.manager()["input"].is_null());

        // Recreate the old accumulated prefix in one fixture transaction per store.
        drop(inbox);
        drop(dispatcher);
        let seeded = seed_pinned_prefix(dir, &note, &first, &second);
        assert_eq!(file_pins(dir, &note).as_object().unwrap().len(), 128);
        dispatcher = Dispatcher::open(cfg, dir).unwrap().unwrap();
        inbox = Inbox::open(dir, cfg).unwrap();
        let last = queue(&dispatcher, &mut inbox, 129);
        api.outcome.replace(Post::Acknowledged(Value::Null));
        dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
        assert_eq!(inbox.publication(&last)["state"], "sent");
        assert!(file_pins(dir, &note).as_object().unwrap().is_empty());
        assert!(!inbox.manager()["input"].is_null());
        {
            use bbolt_rs::{DbApi, TxApi};
            let (_pin, mailbox) = crate::checkout::state::receipts::open_bolt(
                &dir.join("dispatcher-mail.db"),
                256 << 20,
            )
            .unwrap();
            // One commit frees the prefix, then one pins and one frees the new output.
            assert!(mailbox.begin().unwrap().id().0 <= seeded + 3);
        }

        let attempts = vec![
            (first.clone(), "part 1".into()),
            (first, "part 1".into()),
            (second, "part 2".into()),
            (last, "part 129".into()),
        ];
        assert_eq!(*api.posted.borrow(), attempts);
        native.lock().unwrap().completed = true;
        dispatcher.tick(cfg, &mut inbox, &audience).unwrap();
        assert!(inbox.manager()["input"].is_null());
        assert_eq!(*api.posted.borrow(), attempts);
    }

    fn ordered_publications(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        native: &Mutex<Record>,
        dir: &Path,
        finish: bool,
    ) {
        let call = |inbox: &mut Inbox,
                    output: &str,
                    sequence: u64,
                    body: &str,
                    final_reply: bool,
                    tool_id: &str| {
            publish_bridge(
                dispatcher,
                cfg,
                inbox,
                api,
                json!({"output_id":output,"sequence":sequence,"text":body,"final":final_reply}),
                tool_id,
            )
        };
        let saved = dir.join("rust-text-v1.json");
        let first = ("progress", 2, "on it", false, "tool-one");
        assert_eq!(
            call(&mut inbox, first.0, first.1, first.2, first.3, first.4)["data"]["state"],
            "prepared"
        );
        let prior = fs::read(&saved).unwrap();
        for wrong in [
            ("lower", 1, "wrong", false, "tool-low"),
            ("equal", 2, "wrong", false, "tool-equal"),
            ("progress", 2, "different", false, "tool-revision"),
            ("stolen", 3, "wrong", false, "tool-one"),
        ] {
            assert_eq!(
                call(&mut inbox, wrong.0, wrong.1, wrong.2, wrong.3, wrong.4)["error"],
                "unconfirmed"
            );
            assert_eq!(fs::read(&saved).unwrap(), prior);
        }
        assert_eq!(
            call(&mut inbox, first.0, first.1, first.2, first.3, "tool-retry")["data"]["state"],
            "prepared"
        );
        assert_eq!(fs::read(&saved).unwrap(), prior);
        if finish {
            assert_eq!(
                call(&mut inbox, "checking", 5, "checking", false, "tool-two")["data"]["state"],
                "prepared"
            );
            assert_eq!(
                call(&mut inbox, "final", 8, "done", true, "tool-final")["data"]["state"],
                "prepared"
            );
            let prior = fs::read(&saved).unwrap();
            assert_eq!(
                call(&mut inbox, "late", 9, "wrong", false, "tool-late")["error"],
                "unconfirmed"
            );
            assert_eq!(
                call(
                    &mut inbox,
                    "checking",
                    5,
                    "checking",
                    false,
                    "tool-two-again"
                )["data"]["state"],
                "prepared"
            );
            assert_eq!(fs::read(&saved).unwrap(), prior);
        }
        let order = inbox.turn_publications(inbox.manager()).unwrap();
        assert_eq!(order.len(), if finish { 3 } else { 1 });
        let first_nonce = &order[0];
        let decision = inbox.manager().clone();
        dispatcher
            .deliver(cfg, &mut inbox, api, &decision, 100)
            .unwrap();
        let retry_at = inbox.publication(first_nonce)["retry_at"].as_u64().unwrap();
        dispatcher
            .deliver(cfg, &mut inbox, api, &decision, retry_at - 1)
            .unwrap();
        assert_eq!(
            api.posted.borrow().as_slice(),
            &[(first_nonce.clone(), "on it".into())]
        );
        dispatcher
            .deliver(cfg, &mut inbox, api, &decision, retry_at)
            .unwrap();
        assert_eq!(inbox.publication(first_nonce)["state"], "uncertain");
        drop(inbox);

        let mut inbox = Inbox::open(dir, cfg).unwrap();
        let pending = inbox.manager().clone();
        dispatcher
            .replace_exited(&mut inbox, pending.clone())
            .unwrap();
        assert!(dispatcher.held() && inbox.manager_exit_held());
        assert_eq!(inbox.manager(), &pending);
        native.lock().unwrap().completed = true;
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(!dispatcher.held() && !inbox.manager_exit_held());
        assert_eq!(api.posted.borrow().len(), 2);
        assert!(!inbox.manager()["input"].is_null());
        let wrong = json!({"id":"102","author":{"id":"200","bot":true},
            "channel_id":"401","nonce":first_nonce,"content":"on it"});
        assert!(!inbox.observe(&wrong, Observation::Gateway).unwrap());
        let mut correct = wrong;
        correct["channel_id"] = json!("400");
        assert!(inbox.observe(&correct, Observation::Gateway).unwrap());
        if finish {
            let prior = inbox.manager().clone();
            let saved_order = fs::read(&saved).unwrap();
            let mut reordered = prior.clone();
            reordered["input"]["publication_nonces"]
                .as_array_mut()
                .unwrap()
                .swap(0, 1);
            assert!(
                dispatcher
                    .deliver(cfg, &mut inbox, api, &reordered, retry_at)
                    .is_err()
            );
            assert_eq!(fs::read(&saved).unwrap(), saved_order);
            api.source.set(LiveSource::Unavailable);
            assert!(
                dispatcher
                    .deliver(cfg, &mut inbox, api, &prior, retry_at)
                    .is_err()
            );
            assert_eq!(api.posted.borrow().len(), 2);
            api.source.set(LiveSource::Exact);

            // Simulate a process exit after claiming a POST and before its transport result.
            inbox.publication_state(&order[1], "sending", None).unwrap();
            drop(inbox);
            inbox = Inbox::open(dir, cfg).unwrap();
            dispatcher.tick(cfg, &mut inbox, api).unwrap();
            assert_eq!(api.posted.borrow().len(), 2);
            assert_eq!(inbox.publication(&order[2])["state"], "prepared");
            correct["id"] = json!("103");
            correct["nonce"] = json!(order[1]);
            correct["content"] = json!("checking");
            assert!(inbox.observe(&correct, Observation::History).unwrap());
            api.outcome.replace(Post::Acknowledged(Value::Null));
        }
        let completed = (!finish).then(|| {
            let admitted = inbox.manager()["input"]["reply_admitted_at"]
                .as_u64()
                .unwrap();
            TEST_MILLIS.with(|clock| clock.set(Some(admitted + 500)));
            admitted
        });
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(inbox.manager()["input"].is_null());
        let mut expected = vec![(first_nonce.clone(), "on it".into()); 2];
        if finish {
            expected.push((order[2].clone(), "done".into()));
        }
        assert_eq!(*api.posted.borrow(), expected);
        for nonce in order {
            assert_eq!(inbox.publication(&nonce)["state"], "sent");
        }
        TEST_MILLIS.with(|clock| clock.set(None));
        drop(inbox);
        let inbox = Inbox::open(dir, cfg).unwrap();
        assert!(inbox.manager()["input"].is_null());
        if let Some(admitted) = completed {
            check_completed_quiet_reply(dispatcher, cfg, inbox, api, dir, admitted);
        }
    }

    fn check_completed_quiet_reply(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        dir: &Path,
        admitted: u64,
    ) {
        let ledger = dir.join("rust-text-v1.json");
        let starting = runtime::read_json(&ledger).unwrap();
        let first = &starting["messages"]["101"]["native_completion"];
        assert_eq!(first["proof"]["completed_at"], admitted + 500);
        assert_eq!(first["proof"]["observation"]["state"], "completed");
        assert!(first["progress_at"].is_null());
        let conversation = field(&first["proof"]["binding"], "conversation_id").to_owned();

        // A later exact completion must not replace the pending historical reply check.
        let row = inbox.admit(&source(cfg, "103")).unwrap().unwrap();
        let mut manager = inbox.manager().clone();
        let composer = dispatcher
            .owner
            .composer(
                &row,
                &json!({"ready_for_input":true,"binding":manager["binding"],"turn":{"state":"completed","external_input":0}}),
                "",
            )
            .unwrap();
        manager["input"] = json!({"source_id":"103","composer":composer,"operation":"fixture"});
        inbox
            .cutover("103", field(&row, "revision"), manager.clone())
            .unwrap();
        manager["input"]["turn_id"] = json!("later-turn");
        inbox.settled_input("103", manager.clone()).unwrap();
        let observation = json!({"state":"completed","external_input":0,"native_turn_id":"later-turn",
            "native_input_id":composer["manager_admission"]["nonce"]});
        let before = fs::read(&ledger).unwrap();
        let mut mismatched = observation.clone();
        mismatched["native_input_id"] = json!("another input");
        assert!(
            inbox
                .retire_completed_input(manager.clone(), &mismatched, admitted + 1_000, &[], true)
                .is_err()
        );
        assert_eq!(fs::read(&ledger).unwrap(), before);
        inbox
            .retire_completed_input(manager, &observation, admitted + 1_000, &[], true)
            .unwrap();
        drop(inbox);
        let pristine = fs::read(&ledger).unwrap();
        let mut inbox = Inbox::open(dir, cfg).unwrap();
        assert_eq!(fs::read(&ledger).unwrap(), pristine);
        let stored = runtime::read_json(&ledger).unwrap();
        assert_eq!(stored["messages"]["101"]["native_completion"], *first);
        assert!(stored["messages"]["103"]["native_completion"]["proof"]["quiet"].is_null());
        let first_due = admitted + 30_000;
        let check = |_inbox: &mut Inbox, _id: &str, _revision: &Value| -> io::Result<()> {
            panic!("wrong scope or due time reached the source")
        };
        assert!(
            !inbox
                .advance_quiet_reply(&conversation, first_due - 1, &mut None, check, millis)
                .unwrap()
        );
        assert!(
            !inbox
                .advance_quiet_reply("different-discussion", first_due, &mut None, check, millis)
                .unwrap()
        );
        assert_eq!(fs::read(&ledger).unwrap(), pristine);

        let original = api.posted.borrow().clone();
        let advance = |inbox: &mut Inbox, now, verified_at| {
            let result = inbox.advance_quiet_reply(
                &conversation,
                now,
                &mut None,
                |inbox, id, revision| {
                    assert_eq!(id, "101");
                    api.verify(cfg)?;
                    Dispatcher::publication_text_source(cfg, inbox, api, id, revision)?;
                    TEST_MILLIS.with(|clock| clock.set(Some(verified_at)));
                    Ok(())
                },
                millis,
            );
            TEST_MILLIS.with(|clock| clock.set(None));
            result.unwrap()
        };
        api.source.set(LiveSource::Edited);
        assert!(!advance(&mut inbox, first_due, first_due));
        assert_eq!(fs::read(&ledger).unwrap(), pristine);
        api.source.set(LiveSource::Exact);

        drop(inbox);
        let nonce = first["proof"]["publications"][0].as_str().unwrap();
        let mut missing_delivery = stored.clone();
        missing_delivery["outbox"][nonce]["gateway_seen"] = json!(false);
        let mut missing_coverage = stored;
        let completion = &mut missing_coverage["messages"]["101"]["native_completion"];
        completion["proof"]["quiet"]["worker_actions"] = Value::Null;
        completion["digest"] = json!(hash(&completion["proof"]).unwrap());
        for damaged in [missing_delivery, missing_coverage] {
            runtime::write_json(&ledger, &damaged).unwrap();
            let uncorr = fs::read(&ledger).unwrap();
            let mut inbox = Inbox::open(dir, cfg).unwrap();
            assert!(
                !inbox
                    .advance_quiet_reply(&conversation, first_due, &mut None, check, millis)
                    .unwrap()
            );
            assert_eq!(fs::read(&ledger).unwrap(), uncorr);
        }
        fs::write(&ledger, &pristine).unwrap();
        let mut inbox = Inbox::open(dir, cfg).unwrap();

        let progress_at = first_due + 10_000;
        assert!(advance(&mut inbox, first_due, progress_at));
        let after_progress = fs::read(&ledger).unwrap();
        drop(inbox);
        let mut inbox = Inbox::open(dir, cfg).unwrap();
        assert_eq!(fs::read(&ledger).unwrap(), after_progress);
        let quiet_due = progress_at + 120_000;
        assert!(
            !inbox
                .advance_quiet_reply(&conversation, first_due + 120_000, &mut None, check, millis)
                .unwrap()
        );
        assert!(
            !inbox
                .advance_quiet_reply(&conversation, quiet_due - 1, &mut None, check, millis)
                .unwrap()
        );
        assert!(advance(&mut inbox, quiet_due, quiet_due));
        let current = runtime::read_json(&ledger).unwrap();
        assert_eq!(
            current["messages"]["101"]["native_completion"]["progress_at"],
            progress_at
        );
        assert_eq!(
            current["messages"]["101"]["native_completion"]["quiet_at"],
            quiet_due
        );
        let settled = fs::read(&ledger).unwrap();
        assert!(
            !inbox
                .advance_quiet_reply(&conversation, quiet_due + 1, &mut None, check, millis)
                .unwrap()
        );
        assert_eq!(fs::read(&ledger).unwrap(), settled);
        assert_eq!(*api.posted.borrow(), original);
        drop(inbox);
        let snapshot: Value = serde_json::from_slice(&pristine).unwrap();
        check_quiet_scan_after_revocation(cfg, dir, api, snapshot, &conversation, admitted);
    }

    fn check_quiet_scan_after_revocation(
        cfg: &Config,
        dir: &Path,
        api: &MockDiscord,
        mut disk: Value,
        conversation: &str,
        admitted: u64,
    ) {
        let earlier = disk["messages"]["101"].clone();
        let nonce = earlier["native_completion"]["proof"]["publications"][0]
            .as_str()
            .unwrap();
        let mut publication = disk["outbox"][nonce]["proof"].clone();
        let completion = &mut disk["messages"]["103"]["native_completion"];
        let proof = &mut completion["proof"];
        publication["binding"] = proof["binding"].clone();
        publication["source_id"] = json!("103");
        publication["turn_id"] = proof["observation"]["native_turn_id"].clone();
        publication["host_meta"]["x-codex-turn-metadata"]["turn_id"] =
            publication["turn_id"].clone();
        publication["host_meta"]["callId"] = json!("later-call");
        publication["native_call_id"] = json!("later-call");
        publication["call_receipt"] = json!({
            "main":true,"native_turn_id":publication["turn_id"],"native_call_id":"later-call",
            "native_input_id":proof["observation"]["native_input_id"]
        });
        let later = publication_nonce(&publication).unwrap();
        proof["publications"] = json!([later]);
        proof["quiet"] = json!({"scope":"enrolled","admitted_at":admitted+900,"worker_actions":{}});
        completion["digest"] = json!(hash(proof).unwrap());
        disk["outbox"][&later] = json!({
            "proof":publication,"proof_digest":hash(&publication).unwrap(),"body":publication["body"],
            "state":"sent","message_id":"104","gateway_seen":true
        });
        let ledger = dir.join("rust-text-v1.json");
        runtime::write_json(&ledger, &disk).unwrap();
        let pending = fs::read(&ledger).unwrap();
        let checks = RefCell::new(Vec::new());
        let verify = |inbox: &mut Inbox, id: &str, revision: &Value| {
            checks.borrow_mut().push(id.to_owned());
            api.source.set(match id {
                "101" => LiveSource::Deleted,
                "103" => LiveSource::Exact,
                _ => panic!("unexpected source {id}"),
            });
            api.verify(cfg)?;
            Dispatcher::publication_text_source(cfg, inbox, api, id, revision)
        };
        let posts = api.posted.borrow().clone();
        let later_due = admitted + 900 + 30_000;
        let mut inbox = Inbox::open(dir, cfg).unwrap();
        let mut cursor = None;
        assert!(
            !inbox
                .advance_quiet_reply(conversation, later_due, &mut cursor, verify, || Ok(
                    later_due
                ))
                .unwrap()
        );
        assert_eq!(fs::read(&ledger).unwrap(), pending);
        assert!(
            inbox
                .advance_quiet_reply(conversation, later_due, &mut cursor, verify, || Ok(
                    later_due
                ))
                .unwrap()
        );
        drop(inbox);

        let mut inbox = Inbox::open(dir, cfg).unwrap();
        let mut cursor = None;
        let quiet_due = later_due + 120_000;
        let waiting = fs::read(&ledger).unwrap();
        assert!(
            !inbox
                .advance_quiet_reply(conversation, quiet_due, &mut cursor, verify, || Ok(
                    quiet_due
                ))
                .unwrap()
        );
        assert_eq!(fs::read(&ledger).unwrap(), waiting);
        assert!(
            inbox
                .advance_quiet_reply(conversation, quiet_due, &mut cursor, verify, || Ok(
                    quiet_due
                ))
                .unwrap()
        );
        let finished = runtime::read_json(&ledger).unwrap();
        assert_eq!(finished["messages"]["101"], earlier);
        assert_eq!(
            finished["messages"]["103"]["native_completion"]["quiet_at"],
            quiet_due
        );
        assert_eq!(checks.into_inner(), ["101", "103", "101", "103"]);
        assert_eq!(*api.posted.borrow(), posts);
    }

    fn owner_dm_after_draft(fixture: ReplyFixture) {
        let dir =
            crate::test_temp::root().join(format!("d-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let socket = dir.join("daemon.sock");
        let digest = format!("{:x}", Sha256::digest(dir.as_os_str().as_encoded_bytes()));
        let endpoint = format!("ep-{}", &digest[..8]);
        let mut cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal",
            "installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":socket,"work_dir":dir,"manager_cli":"codex","supervisor":{"state_dir":dir}}),
        );
        let _personal;
        if matches!(fixture, ReplyFixture::Presentation(_)) {
            use crate::discord::config::{CONFIG, OWNER, SELECTION};
            cfg.0["token_file"] = json!(dir.join("token"));
            cfg.0["supervisor"]["lock"] = json!(dir.join("lock"));
            cfg.0["supervisor"]["log"] = json!(dir.join("log"));
            runtime::write_atomic(&dir.join("token"), |file| file.write_all(b"fixture-token"))
                .unwrap();
            runtime::write_json(&dir.join(SELECTION), &json!(dir)).unwrap();
            runtime::write_json(&dir.join(CONFIG), &cfg.0).unwrap();
            runtime::write_json(&dir.join(OWNER), &json!("fixture")).unwrap();
            let registration = registration::fixture_control_grant(&dir, "fixture").unwrap();
            let place = crate::discord::Place::fixture(dir.clone());
            let lease = runtime::lock(&dir.join("bridge.lock")).unwrap();
            let api = crate::discord::rest::Discord::loopback_fixture(&cfg, 1).unwrap();
            let mut personal = crate::discord::controls::Personal::start(
                &place,
                &cfg,
                &api,
                registration,
                &Default::default(),
                &lease,
            )
            .unwrap();
            let connection = personal.connect(true).unwrap();
            _personal = (connection, personal, lease);
        }
        if matches!(fixture, ReplyFixture::Ordered(false)) {
            cfg.0["project_access"] = json!("enrolled");
        }
        if matches!(fixture, ReplyFixture::Directed) {
            cfg.0["mode"] = json!("teammate");
            cfg.0["guild_ids"] = json!(["2000"]);
            cfg.0["trusted_webhook_ids"] = json!(["300", "401"]);
            cfg.0["team_discussion"] = json!({"guild_id":"2000","thread_id":"400"});
        }
        let mut caps = personal_caps();
        if matches!(fixture, ReplyFixture::QuotaRace) {
            caps.extend([
                "manager-retire",
                "manager-retire-resume-v1",
                crate::supervisor::manager::QUOTA_RETIRE_CAP,
            ]);
        }
        if matches!(
            fixture,
            ReplyFixture::ExitAfterLostAck
                | ReplyFixture::ExitAfterThrottle
                | ReplyFixture::Refused { exited: true }
        ) {
            caps.extend([
                "manager-retire",
                "manager-retire-resume-v1",
                crate::supervisor::manager::EXITED_RETIRE_CAP,
            ]);
        }
        let listener = runtime::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(Record {
            controls: matches!(fixture, ReplyFixture::Presentation(_)),
            row: Value::Null,
            binding: Value::Null,
            launch: Value::Null,
            composer: Value::Null,
            sends: 0,
            refusal: Value::Null,
            input_observed: false,
            direct_input: false,
            wrong_turn: false,
            wrong_binding: false,
            snapshot_busy: false,
            custody_changed: false,
            completed: false,
            startup_receipt: None,
            provider: "codex",
            note: String::new(),
        }));
        let server = {
            let done = done.clone();
            let state = state.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let (mut socket, _) = listener.accept().unwrap();
                    let send = |socket: &mut _, frame: Value| {
                        wire::write_frame(
                            socket,
                            wire::CONTROL,
                            &serde_json::to_vec(&frame).unwrap(),
                        )
                        .unwrap()
                    };
                    let Ok((_, hello)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let hello: Value = serde_json::from_slice(&hello).unwrap();
                    assert_eq!(hello["op"], "hello");
                    send(
                        &mut socket,
                        json!({"op":"hello","protocol_version":1,"endpoint_id":endpoint,"capabilities":caps}),
                    );
                    let Ok((_, raw)) = wire::read_frame(&mut socket) else {
                        continue;
                    };
                    let request = serde_json::from_slice(&raw).unwrap();
                    let response = state.lock().unwrap().respond(&endpoint, request);
                    send(&mut socket, response);
                }
            })
        };
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("99").unwrap();
        if matches!(fixture, ReplyFixture::StartupExit) {
            state.lock().unwrap().startup_receipt = Some(Value::Null);
        }
        if matches!(fixture, ReplyFixture::Directed) {
            inbox.checkpoint_team("99").unwrap();
        }
        crate::manager_prompt::save(&dir, &"P".repeat(800)).unwrap();
        let dispatcher = Dispatcher::open(&cfg, &dir).unwrap().unwrap();
        let api = MockDiscord {
            source: std::rc::Rc::new(std::cell::Cell::new(LiveSource::Exact)),
            outcome: RefCell::new(Post::RateLimited(60_000)),
            posted: RefCell::new(Vec::new()),
        };
        if matches!(fixture, ReplyFixture::StartupExit) {
            api.admit(&cfg, &mut inbox, &source(&cfg, "101")).unwrap();
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(inbox.manager()["binding"].is_null());
            assert!(inbox.manager()["input"].is_null());
            assert!(!inbox.manager_exit_held());
            let session = inbox.manager()["session"].clone();
            assert!(session.is_string());

            state.lock().unwrap().startup_receipt =
                Some(json!({"state":"applied","session_id":"foreign-session"}));
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(!inbox.manager_exit_held());

            state.lock().unwrap().startup_receipt =
                Some(json!({"state":"applied","session_id":session}));
            let mut mismatched = inbox.manager().clone();
            mismatched["pending_manager_session"] = session.clone();
            mismatched["pending_manager_instance"] = json!("different-incarnation");
            inbox.set_manager(mismatched.clone()).unwrap();
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(!inbox.manager_exit_held());
            state.lock().unwrap().row["status"]["Process"] = json!("running");
            assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
            assert_eq!(inbox.manager(), &mismatched);
            state.lock().unwrap().row["status"]["Process"] = json!("exited");

            mismatched["pending_manager_instance"] = json!("incarnation");
            inbox.set_manager(mismatched).unwrap();
            api.admit(&cfg, &mut inbox, &source(&cfg, "102")).unwrap();
            let path = dir.join("rust-text-v1.json");
            let ledger = fs::read(&path).unwrap();
            drop(inbox);
            let mut inbox = Inbox::open(&dir, &cfg).unwrap();
            for _ in 0..2 {
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            }
            let held = inbox.manager_exit_held();
            state.lock().unwrap().row["status"]["Process"] = json!("lost");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(!inbox.manager_startup_exit_held());

            state.lock().unwrap().row["status"]["Process"] = json!("exited");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(!inbox.manager_startup_exit_held());
            let mut inbox = Inbox::open(&dir, &cfg).unwrap();
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(inbox.manager_startup_exit_held());
            {
                let mut observed = state.lock().unwrap();
                observed.row["capabilities"]["session_instance"] = json!("different-incarnation");
            }
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(!inbox.manager_exit_held());
            state.lock().unwrap().row["capabilities"]["session_instance"] = json!("incarnation");
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert!(!inbox.manager_exit_held());
            assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "101");
            assert_eq!(fs::read(&path).unwrap(), ledger);
            assert_eq!(state.lock().unwrap().sends, 0);
            assert!(api.posted.borrow().is_empty());
            done.store(true, Ordering::Relaxed);
            let _ = std::os::unix::net::UnixStream::connect(&socket);
            server.join().unwrap();
            drop(dispatcher);
            fs::remove_dir_all(dir).unwrap();
            assert!(
                held,
                "the exact applied launch exited but still looks like startup"
            );
            return;
        }
        api.admit(&cfg, &mut inbox, &source(&cfg, "100")).unwrap();
        api.admit(&cfg, &mut inbox, &source(&cfg, "101")).unwrap();
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert_eq!(state.lock().unwrap().sends, 0);
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "101");
        assert!(
            api.admit(&cfg, &mut inbox, &source(&cfg, "100"))
                .unwrap()
                .is_none()
        );
        assert!(inbox.manager()["binding"].is_object());
        state.lock().unwrap().snapshot_busy = true;
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert_eq!(state.lock().unwrap().sends, 0);
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "101");
        state.lock().unwrap().snapshot_busy = false;
        assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
        assert_eq!(state.lock().unwrap().sends, 1);
        let held = inbox.manager()["input"].clone();
        state.lock().unwrap().snapshot_busy = true;
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert_eq!(inbox.manager()["input"], held);
        state.lock().unwrap().snapshot_busy = false;
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        let renewed = inbox.manager()["input"].clone();
        assert_ne!(held["operation"], renewed["operation"]);
        assert_eq!(renewed["draft_retry"], "prepared");
        assert_eq!(held["composer"], renewed["composer"]);
        assert_eq!(held["source_id"], renewed["source_id"]);
        let mut stalled = inbox.manager().clone();
        let expired = "semantic:1:00000000000000000000000000000001";
        stalled["input"]["operation"] = json!(expired);
        inbox.set_manager(stalled.clone()).unwrap();
        let renewed = stalled["input"].clone();
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        api.source.set(LiveSource::Unavailable);
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert_eq!(state.lock().unwrap().sends, 1);
        assert_eq!(inbox.manager()["input"], renewed);
        if matches!(fixture, ReplyFixture::Edited) {
            api.source.set(LiveSource::Edited);
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            assert_eq!(state.lock().unwrap().sends, 1);
            assert!(inbox.manager()["input"].is_null());
            assert!(!inbox.matches_owner_admission(
                field(&renewed, "source_id"),
                &renewed["composer"]["origin"]["revision"],
                "sending",
            ));
            done.store(true, Ordering::Relaxed);
            let _ = std::os::unix::net::UnixStream::connect(&socket);
            server.join().unwrap();
            drop(dispatcher);
            fs::remove_dir_all(dir).unwrap();
            return;
        }
        api.source.set(LiveSource::Exact);
        let mut stale_inbox = Inbox::open(&dir, &cfg).unwrap();
        for _ in 0..3 {
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        }
        assert_eq!(state.lock().unwrap().sends, 2);
        assert_eq!(inbox.manager()["input"]["draft_retry"], "executing");
        let chosen = field(&inbox.manager()["input"], "operation");
        assert_ne!(chosen, expired);
        assert!(crate::providers::codex_receipt::timely(chosen));
        assert_eq!(inbox.manager()["input"]["composer"], renewed["composer"]);
        assert!(stale_inbox.begin_draft_retry(&stalled).is_err());
        assert!(inbox.begin_draft_retry(&inbox.manager().clone()).is_err());
        state.lock().unwrap().input_observed = true;
        assert!(api.posted.borrow().is_empty());
        match fixture {
            ReplyFixture::Presentation(worker) => {
                let mut manager = inbox.manager().clone();
                dispatcher
                    .reconcile_input(&mut inbox, &mut manager)
                    .unwrap();
                if worker {
                    let session = field(&manager["binding"], "session").to_owned();
                    let (endpoint, parent) = session.split_once('/').unwrap();
                    let target = format!("{endpoint}/worker");
                    let binding = json!({"Discussion":manager["binding"]["conversation_id"],"Parent":parent,
                        "Session":target,"Instance":"one","Attempt":"worker-attempt","Agent":"codex","Project":"fixture",
                        "ParentInputHash":crate::supervisor::mail::parent_hash(field(inbox.message("101"),"native_input_id"))});
                    let note =
                        mail_store::fixture_submit(&dir, &binding, "note", "needs-input").unwrap();
                    manager["input"]["worker_wake"] = json!({"id":"note","key":mail_wake::key(&note).unwrap(),
                        "owner_revision":inbox.message("101")["revision"],"binding":binding,
                        "note_digest":mail_wake::note_digest(&note).unwrap()});
                    state.lock().unwrap().row["choice_worker"] = json!({"id":target,"endpoint_id":endpoint,
                        "agent":"codex","role":"worker","worker_instance":"one","worker_attempt":"worker-attempt",
                        "worker_discussion":binding["Discussion"],"status":{"Process":"running"}});
                    inbox.set_manager(manager).unwrap();
                }
                let publish = |inbox: &mut Inbox, sequence: u64, final_reply: bool| {
                    let id = format!("choice-{sequence}");
                    publish_bridge(
                        &dispatcher,
                        &cfg,
                        inbox,
                        &api,
                        json!({"output_id":id,"sequence":sequence,
                        "text":"when","final":final_reply,"presentation":{"version":1,"kind":"decision","key":"date",
                            "headline":"Date","change":"Waiting","scope":"Tests","action_kind":"steer","revision":1,
                            "question":"Which day?","recommendation":"Friday","choices":["Friday","Monday"],"expires_in":600}}),
                        &id,
                    )
                };
                assert_eq!(publish(&mut inbox, 1, false)["data"]["state"], "prepared");
                let m = inbox.manager().clone();
                let before = api.source.clone();
                super::super::receipt::fixture_before_claim(move || {
                    before.set(LiveSource::Deleted)
                });
                assert!(
                    dispatcher
                        .deliver(&cfg, &mut inbox, &api, &m, u64::MAX)
                        .is_err()
                );
                assert!(api.posted.borrow().is_empty());
                api.source.set(LiveSource::Exact);
                let order = dispatcher
                    .deliver(&cfg, &mut inbox, &api, &m, u64::MAX)
                    .unwrap();
                let nonce = &order[0];
                assert_eq!(api.posted.borrow().len(), 1);
                assert!(inbox.publication(nonce)["retry_at"].is_u64());
                api.outcome.replace(Post::Acknowledged(Value::Null));
                if worker {
                    let changed = state.clone();
                    super::super::receipt::fixture_before_claim(move || {
                        changed.lock().unwrap().row["choice_worker"]["worker_instance"] =
                            json!("two");
                    });
                    assert!(
                        dispatcher
                            .deliver(&cfg, &mut inbox, &api, &m, u64::MAX)
                            .is_err()
                    );
                    assert_eq!(api.posted.borrow().len(), 1);
                    assert_eq!(inbox.publication(nonce)["state"], "prepared");
                    state.lock().unwrap().row["choice_worker"]["worker_instance"] = json!("one");
                    dispatcher
                        .deliver(&cfg, &mut inbox, &api, &m, u64::MAX)
                        .unwrap();
                    let entry = inbox.publication(nonce);
                    let mut card = presentation::payload(&entry).unwrap();
                    card["type"] = json!(0);
                    card["author"] = json!({"id":"200","bot":true});
                    card["id"] = entry["message_id"].clone();
                    card["channel_id"] = json!("400");
                    card["attachments"] = json!([]);
                    card["embeds"] = json!([]);
                    assert_eq!(inbox.answer_preflight(&cfg, &card).unwrap(), "101");
                    let original = source(&cfg, "101");
                    let reply = json!({"type":19,"id":"808","channel_id":"400","author":{"id":"300"},"content":"choice 1",
                        "attachments":[],"message_reference":{"message_id":card["id"],"channel_id":"400"}});
                    // The worker can stop after the decision is displayed, even during the final GET.
                    assert!(!inbox.answer_replied_card(&reply,&mut |id|{
                        if id==card["id"] {
                            state.lock().unwrap().row["choice_worker"]["status"]["Process"]=json!("exited");
                            Ok(Some(card.clone()))
                        }else if id=="808" { Ok(Some(reply.clone())) }else{Ok(Some(original.clone()))}
                    },|_|true).unwrap());
                    assert!(inbox.answer_preflight(&cfg, &card).is_err());
                    state.lock().unwrap().row["choice_worker"]["status"]["Process"] =
                        json!("running");
                    let mut read = |id: &str| {
                        Ok(Some(if id == card["id"] {
                            card.clone()
                        } else if id == "808" {
                            reply.clone()
                        } else {
                            original.clone()
                        }))
                    };
                    assert!(
                        !inbox
                            .answer_replied_card(&reply, &mut read, |_| false)
                            .unwrap()
                    );
                    assert!(inbox.next_prepared().is_none());
                    assert!(
                        inbox
                            .answer_replied_card(
                                &reply,
                                &mut |id| Ok(Some(if id == card["id"] {
                                    card.clone()
                                } else if id == "808" {
                                    reply.clone()
                                } else {
                                    original.clone()
                                })),
                                |_| true
                            )
                            .unwrap()
                    );
                    let row = inbox.next_prepared().unwrap();
                    assert!(inbox.check_choice_cutover(&dispatcher.owner, &row).is_ok());
                    state.lock().unwrap().row["choice_worker"]["status"]["Process"] =
                        json!("exited");
                    assert!(inbox.check_choice_cutover(&dispatcher.owner, &row).is_err());
                    let id = field(&row, "operation_id");
                    let ready = json!({"ready_for_input":true,"binding":m["binding"],"turn":{"state":"idle","external_input":0}});
                    let composer = dispatcher.owner.composer(&row, &ready, "").unwrap();
                    let mut held = m.clone();
                    held["input"] = json!({"source_id":id,"composer":composer,"operation":operation("semantic").unwrap(),"draft_retry":"prepared"});
                    inbox
                        .cutover(id, field(&row, "revision"), held.clone())
                        .unwrap();
                    {
                        let mut mock = state.lock().unwrap();
                        mock.composer = composer;
                        mock.input_observed = false;
                    }
                    api.source.set(LiveSource::Unavailable);
                    assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
                    assert_eq!(inbox.manager()["input"], held["input"]);
                    assert_eq!(inbox.message(id)["state"], "sending");
                    assert_eq!(state.lock().unwrap().sends, 2);
                    assert!(
                        inbox
                            .choice_worker_reply(
                                &cfg,
                                &dir,
                                &held["input"],
                                &json!({"text":"Friday"})
                            )
                            .is_err()
                    );

                    // A worker can read the exact answer and exit while its manager's final is throttled.
                    state.lock().unwrap().row["choice_worker"]["status"]["Process"] =
                        json!("running");
                    let (_, mut final_proof) = super::super::receipt::fixture_publication(
                        "The worker received your answer.",
                    );
                    let mut accepted = inbox.begin_draft_retry(&held).unwrap();
                    accepted["input"]["turn_id"] = final_proof["turn_id"].clone();
                    inbox.settled_input(id, accepted.clone()).unwrap();
                    inbox
                        .choice_worker_reply(
                            &cfg,
                            &dir,
                            &accepted["input"],
                            &json!({"text":"Friday"}),
                        )
                        .unwrap();
                    final_proof["binding"] = accepted["binding"].clone();
                    final_proof["source_id"] = json!(id);
                    let host = &mut final_proof["host_meta"];
                    for (key, native) in [("threadId", "thread_id"), ("sessionId", "session_id")] {
                        host[key] = accepted["binding"]["native_session_id"].clone();
                        host["x-codex-turn-metadata"][native] = host[key].clone();
                    }
                    final_proof["call_receipt"]["native_input_id"] =
                        accepted["input"]["composer"]["manager_admission"]["nonce"].clone();
                    let final_nonce = publication_nonce(&final_proof).unwrap();
                    accepted["input"]["final_nonce"] = json!(final_nonce);
                    inbox
                        .prepare_publication(&final_nonce, final_proof.clone(), accepted.clone())
                        .unwrap();
                    let claim = |inbox: &mut Inbox| {
                        inbox.claim_publication(
                            &final_nonce,
                            &accepted,
                            &inbox.publication(&final_nonce),
                            |inbox| {
                                inbox.recheck_publication_worker(
                                    &dispatcher.owner,
                                    &accepted["input"],
                                    &final_proof,
                                )
                            },
                        )
                    };
                    assert!(claim(&mut inbox).is_ok());
                    api.outcome.replace(Post::RateLimited(1));
                    Dispatcher::post_claimed(
                        &cfg,
                        &mut inbox,
                        &api,
                        &final_nonce,
                        field(&final_proof, "body"),
                        None,
                        &[],
                    )
                    .unwrap();
                    assert_eq!(inbox.publication(&final_nonce)["state"], "prepared");
                    state.lock().unwrap().row["choice_worker"]["status"]["Process"] =
                        json!("exited");
                    assert!(claim(&mut inbox).is_err());
                    state.lock().unwrap().row["choice_worker"]["status"]["Process"] =
                        json!("running");
                    let worker = &entry["proof"]["control"]["worker"];
                    let receipt =
                        mail_store::fixture_receive(&dir, &worker["binding"], field(worker, "id"))
                            .unwrap();
                    assert_eq!(receipt["Answer"], "Friday");
                    state.lock().unwrap().row["choice_worker"]["status"]["Process"] =
                        json!("exited");
                    assert!(dispatcher.owner.verify_choice_worker(worker).is_err());
                    let mut wrong = accepted["input"].clone();
                    wrong["composer"]["origin"]["decision"]["option"] = json!(2);
                    assert!(
                        inbox
                            .recheck_publication_worker(&dispatcher.owner, &wrong, &final_proof)
                            .is_err()
                    );
                    assert!(
                        inbox
                            .recheck_publication_worker(
                                &dispatcher.owner,
                                &m["input"],
                                &entry["proof"]
                            )
                            .is_err()
                    );
                    assert!(claim(&mut inbox).is_ok());
                    api.outcome.replace(Post::Acknowledged(Value::Null));
                    Dispatcher::post_claimed(
                        &cfg,
                        &mut inbox,
                        &api,
                        &final_nonce,
                        field(&final_proof, "body"),
                        None,
                        &[],
                    )
                    .unwrap();
                    let completed = json!({"state":"completed","native_turn_id":final_proof["turn_id"],
                        "native_input_id":final_proof["call_receipt"]["native_input_id"],"external_input":0});
                    inbox
                        .retire_completed_input(
                            accepted,
                            &completed,
                            millis().unwrap(),
                            &[final_nonce],
                            false,
                        )
                        .unwrap();
                    assert!(inbox.manager()["input"].is_null());
                } else {
                    let pending = state.clone();
                    super::super::receipt::fixture_before_claim(move || {
                        pending.lock().unwrap().input_observed = false
                    });
                    assert!(
                        dispatcher
                            .deliver(&cfg, &mut inbox, &api, &m, u64::MAX)
                            .is_err()
                    );
                    assert_eq!(api.posted.borrow().len(), 1);
                    state.lock().unwrap().input_observed = true;
                    dispatcher
                        .deliver(&cfg, &mut inbox, &api, &m, u64::MAX)
                        .unwrap();
                    assert_eq!(inbox.publication(nonce)["state"], "sent");
                    let refused = publish(&mut inbox, 2, true);
                    assert_eq!(refused["data"]["state"], "refused");
                    assert!(inbox.manager()["input"]["final_nonce"].is_null());
                    let closing = json!({"output_id":"done","sequence":3,"final":true,"text":"Waiting for a date."});
                    assert_eq!(
                        publish_bridge(&dispatcher, &cfg, &mut inbox, &api, closing, "done")["data"]
                            ["state"],
                        "prepared"
                    );
                    assert_eq!(publish(&mut inbox, 4, false)["error"], "unconfirmed");
                }
            }
            ReplyFixture::StartupExit => unreachable!("startup fixture ends before admission"),
            ReplyFixture::Refused { exited } => {
                refused_dm_is_sent_again(&dispatcher, &cfg, inbox, &api, &state, exited);
            }
            ReplyFixture::BoundExit => {
                bound_exit_holds_receipts(&dispatcher, &cfg, inbox, &api, &state, &dir);
            }
            ReplyFixture::Permission => {
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                for interaction in ["permission", "none", "permission"] {
                    state.lock().unwrap().row["status"]["Interaction"] = json!(interaction);
                    dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                    dispatcher.fixture_stall_elapsed();
                }
                assert!(api.posted.borrow().is_empty());
                for _ in 0..3 {
                    dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                }
                let posted = api.posted.borrow();
                assert_eq!(posted.len(), 1);
                assert!(posted[0].1.contains("permission"));
                assert_eq!(inbox.manager()["input"]["turn_id"], "authorized-turn");
            }
            ReplyFixture::StalledExit => {
                stalled_dm_is_noticed_once(&dispatcher, &cfg, inbox, &api, &state)
            }
            ReplyFixture::CustodyChanged => {
                custody_change_holds_and_notices_once(&dispatcher, &cfg, inbox, &api, &state)
            }
            ReplyFixture::SupervisorGone => {
                unreachable_supervisor_never_retires(&dispatcher, &cfg, inbox, &api, &socket)
            }
            ReplyFixture::Ordered(final_reply) => {
                ordered_publications(&dispatcher, &cfg, inbox, &api, &state, &dir, final_reply);
            }
            ReplyFixture::Files
            | ReplyFixture::ExitAfterThrottle
            | ReplyFixture::ExitAfterLostAck => {
                check_file_publications(dispatcher, &cfg, inbox, &api, &state, &dir, fixture)
            }
            ReplyFixture::Directed => directed_publication(&dispatcher, &cfg, inbox, &api, &dir),
            ReplyFixture::RetiredReplay => {
                retired_turn_replay(&dispatcher, &cfg, inbox, &api, &state, &dir)
            }
            ReplyFixture::EarlyPublish => {
                let publish = |inbox: &mut Inbox| {
                    publish_bridge(
                        &dispatcher,
                        &cfg,
                        inbox,
                        &api,
                        json!({
                            "output_id":"early","sequence":1,"text":"deliberate reply","final":true
                        }),
                        "provider-call",
                    )
                };
                assert!(inbox.manager()["input"]["turn_id"].is_null());
                state.lock().unwrap().input_observed = false;
                assert_eq!(publish(&mut inbox)["error"], "unconfirmed");
                assert!(inbox.pending_publications().is_empty());
                {
                    let mut fixture = state.lock().unwrap();
                    fixture.input_observed = true;
                    fixture.wrong_turn = true;
                    fixture.row["observe_next"] = json!(true);
                }
                assert_eq!(publish(&mut inbox)["error"], "unconfirmed");
                assert!(inbox.pending_publications().is_empty());
                assert!(inbox.manager()["input"]["turn_id"].is_null());
                state.lock().unwrap().wrong_turn = false;
                state.lock().unwrap().row["observe_next"] = json!(true);
                let reply = publish(&mut inbox);
                assert_eq!(reply["data"]["state"], "prepared", "{reply}");
                assert_eq!(inbox.manager()["input"]["turn_id"], "authorized-turn");
                assert_eq!(inbox.pending_publications().len(), 1);
                api.outcome.replace(Post::Acknowledged(Value::Null));
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                assert_eq!(api.posted.borrow().len(), 1);
                assert_eq!(state.lock().unwrap().sends, 2);
            }
            ReplyFixture::QuotaRace => {
                let source = inbox.manager()["input"]["source_id"].clone();
                let admission = inbox.manager()["input"]["composer"]["manager_admission"].clone();
                // Runtime still sees a running turn, but the second RPC observes completion.
                state.lock().unwrap().completed = true;
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                let mut inbox = Inbox::open(&dir, &cfg).unwrap();
                let id = source.as_str().unwrap();
                assert!(inbox.message(id)["native_completion"].is_null());
                assert_eq!(inbox.manager()["input"]["source_id"], source);
                let turn = json!({"native_input_id":admission["nonce"],"native_turn_id":"authorized-turn",
                    "state":"completed","external_input":0,"reason":"error"});
                let mut status =
                    json!({"binding":admission["binding"],"turn":turn,"retirement_ready":true});
                // A closed error may be visible before the separate idle and failure events.
                status["completion_pending"] = json!(true);
                state.lock().unwrap().row["fixture_runtime"] = status.clone();
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                let mut inbox = Inbox::open(&dir, &cfg).unwrap();
                assert_eq!(inbox.manager()["input"]["source_id"], source);
                status["completion_pending"] = json!(false);
                status["provider_exhausted"] = json!(true);
                state.lock().unwrap().row["fixture_runtime"] = status;
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                let inbox = Inbox::open(&dir, &cfg).unwrap();
                let retirement = &inbox.manager()["retirement"];
                assert_eq!(retirement["exhausted_input"]["source_id"], source);
                assert_eq!(
                    retirement["exhausted_input"]["composer"]["manager_admission"],
                    admission
                );
                assert!(quota_replay(
                    &retirement["request"],
                    &retirement["exhausted_input"],
                    inbox.message(id),
                    "codex",
                    "claude"
                ));
                assert_eq!(state.lock().unwrap().sends, 2);
                assert!(api.posted.borrow().is_empty());
            }
            ReplyFixture::PrimaryRecovered => {
                let mut manager = inbox.manager().clone();
                manager["primary_failed"] = json!(true);
                inbox.set_manager(manager).unwrap();
                legacy_publication(&dispatcher, &cfg, inbox, &api, &state, &dir);
                let inbox = Inbox::open(&dir, &cfg).unwrap();
                assert!(inbox.manager()["input"].is_null());
                assert!(inbox.manager()["primary_failed"].is_null());
            }
            _ => {
                legacy_publication(&dispatcher, &cfg, inbox, &api, &state, &dir);
            }
        }
        done.store(true, Ordering::Relaxed);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    /// A replayed call from a finished turn is refused by its native turn proof, so a
    /// retired publication of that turn is never recreated.
    fn retired_turn_replay(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        state: &Mutex<Record>,
        dir: &Path,
    ) {
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        let manager = inbox.manager().clone();
        assert_eq!(manager["input"]["turn_id"], "authorized-turn");
        let mut args = json!({"output_id":"old","sequence":1,"text":"old reply","final":true});
        args.sort_all_objects();
        let meta = json!({"callId":"old-call","threadId":"provider-thread","sessionId":"provider-thread",
            "x-codex-turn-metadata":{"turn_id":"old-turn","thread_id":"provider-thread","session_id":"provider-thread"}});
        let proof = json!({"binding":manager["binding"],"turn_id":"old-turn","source_id":"98",
            "output_id":"old","body":"old reply","native_call_id":"old-call","host_meta":meta,
            "arguments":args,"arguments_hash":hash(&args).unwrap(),
            "call_receipt":{"main":true,"native_input_id":"b".repeat(64),
                "native_turn_id":"old-turn","native_call_id":"old-call"}});
        let nonce = publication_nonce(&proof).unwrap();
        let path = dir.join("rust-text-v1.json");
        let mut ledger = runtime::read_json(&path).unwrap();
        ledger["messages"]["98"] = json!({"state":"accepted","authority":"owner_direct",
            "author":{"id":"300"},"route":{"guild_id":"","channel_id":"400","message_id":"98"},
            "revision":"old","operation_id":"old"});
        // Past the retention budget, so the next write may retire the finished turn's row.
        ledger["messages"]["97"] = json!({"state":"accepted","text":"x".repeat(600 * 1024)});
        ledger["outbox"][&nonce] = json!({"proof":proof,"proof_digest":hash(&proof).unwrap(),
            "state":"sent","body":"old reply","message_id":"102","history_seen":true});
        runtime::write_json(&path, &ledger).unwrap();
        let mut inbox = Inbox::open(dir, cfg).unwrap();
        assert_eq!(inbox.publication(&nonce)["state"], "sent");
        inbox.set_manager(manager.clone()).unwrap();
        assert!(inbox.publication(&nonce).is_null());
        let retained = fs::read(&path).unwrap();

        let publish = json!({"version":1,"conversation_id":manager["binding"]["conversation_id"],
            "session_id":"local","call":{"name":"publish","arguments":{
                "output_id":"old","sequence":1,"text":"old reply","final":true},"meta":meta}});
        state.lock().unwrap().wrong_turn = true;
        let error = dispatcher.tool(cfg, &mut inbox, api, &publish).unwrap_err();
        state.lock().unwrap().wrong_turn = false;
        assert!(
            error.to_string().contains("belongs to another turn"),
            "{error}"
        );
        assert_eq!(fs::read(&path).unwrap(), retained);
        assert!(inbox.pending_publications().is_empty());
    }

    fn bound_exit_holds_receipts(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        state: &Mutex<Record>,
        dir: &Path,
    ) {
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert_eq!(inbox.manager()["input"]["turn_id"], "authorized-turn");

        state.lock().unwrap().row["status"]["Process"] = json!("lost");
        assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
        assert!(!inbox.manager_exit_held());
        {
            let mut state = state.lock().unwrap();
            state.row["status"]["Process"] = json!("exited");
            state.row["capabilities"]["session_instance"] = json!("different-instance");
        }
        assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
        assert!(!inbox.manager_exit_held());
        state.lock().unwrap().row["capabilities"]["session_instance"] = json!("incarnation");

        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(inbox.manager_exit_held());
        api.admit(cfg, &mut inbox, &source(cfg, "102")).unwrap();
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "102");
        let ledger = dir.join("rust-text-v1.json");
        let prepared = fs::read(&ledger).unwrap();
        let mut inbox = Inbox::open(dir, cfg).unwrap();
        for _ in 0..2 {
            dispatcher.tick(cfg, &mut inbox, api).unwrap();
            assert!(inbox.manager_exit_held());
        }
        assert_eq!(fs::read(&ledger).unwrap(), prepared);
        assert_eq!(state.lock().unwrap().sends, 2);
        assert!(api.posted.borrow().is_empty());
    }

    /// The dispatcher's broker refused the message before Claude saw it.
    fn refused_dm_is_sent_again(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        state: &Mutex<Record>,
        exited: bool,
    ) {
        let input = inbox.manager()["input"].clone();
        let nonce = input["composer"]["manager_admission"]["nonce"].clone();
        {
            let mut mock = state.lock().unwrap();
            mock.input_observed = false;
            mock.refusal = json!({"operation_id":input["operation"],"session":mock.row["id"],
                "session_instance":input["composer"]["session_instance"],"state":"rejected",
                "agent":"claude","native_generation":"native"});
            if exited {
                mock.row["status"]["Process"] = json!("exited");
            }
        }
        if exited {
            // An unanswered question is not an answer: keep the message until it is known.
            let receipt = std::mem::take(&mut state.lock().unwrap().refusal);
            state.lock().unwrap().refusal =
                json!({"operation_id":input["operation"],"unanswered":true});
            assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
            assert_eq!(inbox.manager()["input"], input);
            let session = field(inbox.manager(), "session");
            for (reason, deleted) in [
                (
                    format!("semantic_status: unknown session {session:?}"),
                    true,
                ),
                ("semantic_status: receipt read failed".to_owned(), false),
            ] {
                let answer = json!({"op":"error","error_code":"internal","error":reason});
                assert_eq!(
                    deleted_session(&crate::ipc::fixture_refusal(&answer), session),
                    deleted
                );
            }
            state.lock().unwrap().refusal = receipt;
        } else {
            // A refusal that just happened waits, so a lasting one cannot spin.
            dispatcher.tick(cfg, &mut inbox, api).unwrap();
            assert_eq!(inbox.manager()["input"], input);
            dispatcher.fixture_reply_clock(Some(crate::ipc::spawn::now_ms() + REFUSAL_RETRY_MS));
        }
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        let row = inbox.message("101");
        assert_eq!(row["state"], "prepared");
        assert_eq!(row["text"], "hello");
        assert!(row["native_input_id"].is_null() && row["native_binding"].is_null());
        assert!(inbox.manager()["input"].is_null());
        assert_eq!(
            inbox.manager()["retirement"]["request"]["replacement"],
            if exited {
                json!(crate::supervisor::manager::EXITED_REPLACEMENT)
            } else {
                Value::Null
            }
        );
        // Nothing was interrupted, so the owner is not asked to check on it.
        assert!(inbox.pending_publications().is_empty());
        if !exited {
            {
                let mut mock = state.lock().unwrap();
                mock.sends = 1;
                mock.composer = Value::Null;
            }
            assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
            assert_eq!(state.lock().unwrap().sends, 2);
            let again = &inbox.manager()["input"];
            assert_eq!(again["composer"]["manager_admission"]["nonce"], nonce);
            assert_ne!(again["operation"], input["operation"]);
            // Refused again, it waits longer.
            let again = again.clone();
            state.lock().unwrap().refusal["operation_id"] = again["operation"].clone();
            let issued = field(&again, "operation").split(':').nth(1).unwrap();
            let now: u64 = issued.parse().unwrap();
            for (wait, waiting) in [(REFUSAL_RETRY_MS, true), (2 * REFUSAL_RETRY_MS, false)] {
                dispatcher.fixture_reply_clock(Some(now + wait));
                dispatcher.tick(cfg, &mut inbox, api).unwrap();
                assert_eq!(
                    inbox.manager()["input"] == again,
                    waiting,
                    "after {wait} ms"
                );
            }
            dispatcher.fixture_reply_clock(None);
        }
    }

    #[test]
    fn only_a_message_that_never_reached_the_model_is_sent_again() {
        let input = json!({"operation":"semantic:1:a","composer":{"session":"ep/dispatcher",
            "session_instance":"instance","origin":{},
            "manager_admission":{"binding":{"native_generation":"current"}}}});
        let receipt = json!({"operation_id":"semantic:1:a","session":"ep/dispatcher","agent":"claude",
            "session_instance":"instance","native_generation":"current","state":"rejected"});
        assert!(never_submitted(&input, &receipt));
        // Its supervisor refused it before any dispatcher saw it.
        let mut unsent = receipt.clone();
        unsent["agent"] = Value::Null;
        unsent["native_generation"] = Value::Null;
        assert!(never_submitted(&input, &unsent));
        for (key, value) in [
            ("operation_id", "semantic:2:b"),
            ("session", "ep/other"),
            ("session_instance", "previous"),
            ("state", "outcome_unknown"),
            ("state", "submitted"),
            ("rejection_code", "structured_unsupported"),
            ("native_turn_id", "turn"),
            ("native_generation", "replaced"),
            ("agent", "codex"),
        ] {
            let mut changed = receipt.clone();
            changed[key] = json!(value);
            assert!(!never_submitted(&input, &changed), "{key}");
        }
        for (path, value) in [
            ("/turn_id", json!("turn")),
            ("/composer/origin/voice", json!({"call_id":"call"})),
            ("/composer/origin/decision", json!({"nonce":"n"})),
        ] {
            let mut changed = input.clone();
            changed["turn_id"] = Value::Null;
            changed["composer"]["origin"] = json!({"voice":null,"decision":null});
            *changed.pointer_mut(path).unwrap() = value;
            assert!(!never_submitted(&changed, &receipt), "{path}");
        }
    }

    #[test]
    fn a_refused_worker_wake_returns_its_note_to_the_queue() {
        let dir = crate::test_temp::root().join(format!("w-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(
            json!({"installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400"}),
        );
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox
            .set_manager(
                json!({"generation":1,"worker_wakes":{"refused":true,"seen":true},
                "input":{"source_id":"101","worker_wake":{"key":"refused"}}}),
            )
            .unwrap();
        inbox.requeue_refused().unwrap();
        assert!(inbox.manager()["input"].is_null());
        assert_eq!(inbox.manager()["worker_wakes"], json!({"seen":true}));
        drop(inbox);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A missing daemon socket proves nothing about the dispatcher, which may still be running.
    fn unreachable_supervisor_never_retires(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        socket: &Path,
    ) {
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(inbox.manager()["binding"].is_object());
        let away = socket.with_extension("away");
        fs::rename(socket, &away).unwrap();
        for _ in 0..2 {
            assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
        }
        fs::rename(&away, socket).unwrap();
        assert!(
            inbox.manager()["retirement"].is_null(),
            "{}",
            inbox.manager()
        );
        assert!(!inbox.manager_exit_held());
    }

    /// A replaced account holds the bound dispatcher, as Go's holdManagerRestart does
    /// (v0.29.32:internal/skeleton/manager_lifecycle.go:31-43): no relaunch or
    /// retirement, the connector keeps waiting on the error, and the owner hears once.
    fn custody_change_holds_and_notices_once(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        state: &Mutex<Record>,
    ) {
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        let bound = inbox.manager().clone();
        state.lock().unwrap().custody_changed = true;
        api.admit(cfg, &mut inbox, &source(cfg, "102")).unwrap();
        let error = dispatcher.tick(cfg, &mut inbox, api).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("manager account custody was replaced"),
            "{error}"
        );
        assert!(api.posted.borrow().is_empty(), "a short wait stays quiet");
        dispatcher.fixture_stall_elapsed();
        for _ in 0..3 {
            assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
        }
        let posted = api.posted.borrow();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(posted[0].1, super::super::receipt::MANAGER_UNAVAILABLE);
        assert_eq!(inbox.manager()["binding"], bound["binding"]);
        assert!(inbox.manager()["retirement"].is_null());
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "102");
    }

    /// A supervisor that cannot replace the stopped dispatcher still holds; the owner hears why.
    fn stalled_dm_is_noticed_once(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        state: &Mutex<Record>,
    ) {
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        state.lock().unwrap().row["status"]["Process"] = json!("exited");
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(inbox.manager_exit_held());
        api.admit(cfg, &mut inbox, &source(cfg, "102")).unwrap();
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(api.posted.borrow().is_empty(), "a short wait stays quiet");
        dispatcher.fixture_stall_elapsed();
        for _ in 0..3 {
            dispatcher.tick(cfg, &mut inbox, api).unwrap();
        }
        let posted = api.posted.borrow();
        assert_eq!(posted.len(), 1, "{posted:?}");
        assert_eq!(posted[0].1, super::super::receipt::MANAGER_UNAVAILABLE);
        assert!(inbox.manager_exit_held());
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "102");
    }

    fn legacy_publication(
        dispatcher: &Dispatcher,
        cfg: &Config,
        mut inbox: Inbox,
        api: &MockDiscord,
        state: &Mutex<Record>,
        dir: &Path,
    ) {
        let publish = json!({"version":1, "conversation_id":inbox.manager()["binding"]["conversation_id"],
            "session_id":"local", "call":{"name":"publish","arguments":{
                "output_id":"final","sequence":1,"text":"deliberate reply","final":true
            },"meta":{"callId":"provider-call","threadId":"provider-thread","sessionId":"provider-thread",
                "x-codex-turn-metadata":{"turn_id":"authorized-turn","thread_id":"provider-thread","session_id":"provider-thread"}}}});
        let mut alien = publish.clone();
        alien["call"]["meta"]["threadId"] = json!("unbound-thread");
        assert!(dispatcher.tool(cfg, &mut inbox, api, &alien).is_err());
        let mut wrong_recipient = publish.clone();
        wrong_recipient["call"]["arguments"]["recipient_id"] = json!("401");
        assert!(
            dispatcher
                .tool(cfg, &mut inbox, api, &wrong_recipient)
                .is_err()
        );
        assert!(inbox.pending_publications().is_empty());
        state.lock().unwrap().wrong_turn = true;
        assert!(dispatcher.tool(cfg, &mut inbox, api, &publish).is_err());
        assert!(inbox.pending_publications().is_empty());
        state.lock().unwrap().wrong_turn = false;
        dispatcher.tool(cfg, &mut inbox, api, &publish).unwrap();
        dispatcher.tool(cfg, &mut inbox, api, &publish).unwrap();
        let nonce = field(&inbox.manager()["input"], "final_nonce").to_owned();
        assert!(inbox.manager()["input"].get("publication_nonces").is_none());
        assert_eq!(inbox.pending_publications(), std::slice::from_ref(&nonce));
        let outbox = dir.join("rust-text-v1.json");
        let original = runtime::read_json(&outbox).unwrap();
        drop(inbox);
        for damage in ["body", "nonce", "arguments", "source"] {
            let mut corrupted = original.clone();
            let entries = corrupted["outbox"].as_object_mut().unwrap();
            if damage == "nonce" {
                let entry = entries.shift_remove(&nonce).unwrap();
                entries.insert("wrong_nonce".into(), entry);
            } else {
                let entry = entries.get_mut(&nonce).unwrap();
                match damage {
                    "body" => entry["body"] = json!("unapproved text"),
                    "arguments" => entry["proof"]["arguments"]["text"] = json!("altered call"),
                    "source" => entry["proof"]["source_id"] = json!("991"),
                    _ => unreachable!(),
                }
            }
            runtime::write_json(&outbox, &corrupted).unwrap();
            assert!(Inbox::open(dir, cfg).is_err());
            assert!(api.posted.borrow().is_empty());
        }
        runtime::write_json(&outbox, &original).unwrap();
        let mut inbox = Inbox::open(dir, cfg).unwrap();
        let mut displaced = inbox.manager().clone();
        displaced["input"]["final_nonce"] = json!("other-output");
        assert!(
            dispatcher
                .deliver(cfg, &mut inbox, api, &displaced, millis().unwrap())
                .is_err()
        );
        assert!(api.posted.borrow().is_empty());
        state.lock().unwrap().wrong_binding = true;
        assert!(dispatcher.tick(cfg, &mut inbox, api).is_err());
        assert!(api.posted.borrow().is_empty());
        state.lock().unwrap().wrong_binding = false;
        state.lock().unwrap().completed = true;
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        let retry_at = inbox.publication(&nonce)["retry_at"].as_u64().unwrap();
        let manager = inbox.manager().clone();
        dispatcher
            .deliver(cfg, &mut inbox, api, &manager, retry_at - 1)
            .unwrap();
        assert_eq!(api.posted.borrow().len(), 1);
        dispatcher
            .deliver(cfg, &mut inbox, api, &manager, retry_at)
            .unwrap();
        assert_eq!(inbox.publication(&nonce)["state"], "uncertain");
        drop(inbox);

        let mut inbox = Inbox::open(dir, cfg).unwrap();
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert_eq!(api.posted.borrow().len(), 2);
        let wrong = json!({
            "id":"102", "author":{"id":"200", "bot":true},"channel_id":"401",
            "nonce":nonce,"content":"deliberate reply"
        });
        assert!(!inbox.observe(&wrong, Observation::Gateway).unwrap());
        let mut observed = wrong.clone();
        observed["channel_id"] = json!("400");
        assert!(inbox.observe(&observed, Observation::History).unwrap());
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        drop(inbox);
        let inbox = Inbox::open(dir, cfg).unwrap();
        assert_eq!(inbox.publication(&nonce)["state"], "sent");
        assert_eq!(inbox.publication(&nonce)["history_seen"], true);
        let mut inbox = inbox;
        let reused = inbox.publication(&nonce)["proof"].clone();
        assert!(
            inbox
                .prepare_publication("different-operation", reused, Value::Null)
                .is_err()
        );
        assert_eq!(
            api.posted.borrow().as_slice(),
            &[
                (nonce.clone(), "deliberate reply".into()),
                (nonce, "deliberate reply".into())
            ]
        );
        assert_eq!(state.lock().unwrap().sends, 2);
    }
}
