mod claude_takeover;
pub(crate) mod context_guard;
mod discussions;
mod guarded;
pub(crate) use guarded::validate_guarded_operation;
pub(crate) mod handoff;
pub(crate) use handoff::verify_handoff_artifact;
mod late_mail;
pub(crate) mod late_mail_peer;
pub(crate) mod mail;
pub(crate) mod mail_files;
pub(crate) mod mail_store;
mod maintenance;
pub(crate) mod manager;
mod pilot_journal;
mod reliable;
mod removal;
pub(crate) mod runtime;
mod scheduling;
pub(crate) mod session;
mod stopped_go;
mod supervision;

use crate::ipc::{self, VERSION, field, wire};
use crate::shim::manager_terminal;
use crate::socket::DeadlineReader;
use runtime::{DATA_IN, DATA_OUT, IO_TIMEOUT, SNAPSHOT};
use serde_json::{Value, json};
use session::Session;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

const DISPATCHER_INPUT_ROUTE: &str = "use Discord or a bound worker note (swarm teammate message) to contact this dispatcher, or attach for manual input";

const SESSION_LIMIT: usize = 64;

pub(crate) fn export_stopped_go() -> io::Result<()> {
    stopped_go::export::run()
}

pub(crate) fn run(args: &[String]) -> u8 {
    if args == ["inspect-stopped-go"] {
        return match stopped_go::inspect() {
            Ok(report) => {
                println!("{report}");
                0
            }
            Err(e) => {
                eprintln!("daemon inspect-stopped-go: {e}");
                1
            }
        };
    }
    if args == ["export-stopped-go"] {
        return match stopped_go::export::run() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("daemon export-stopped-go: {e}");
                1
            }
        };
    }
    if args == ["restart", "--unattended"] {
        return crate::bootstrap::unattended();
    }
    if args.first().is_some_and(|arg| arg == "restart") && args.len() > 1 {
        eprintln!("usage: swarm daemon restart [--unattended]");
        return 2;
    }
    if args == ["restart"] {
        return match crate::bootstrap::restart() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("daemon restart: {e}");
                1
            }
        };
    }
    let mut adopt_tx = None;
    if let [role, pid, birth] = args
        && role == "--replace-idle"
    {
        let (Ok(pid), Ok(birth)) = (pid.parse::<u32>(), birth.parse::<u64>()) else {
            return 2;
        };
        match crate::bootstrap::replace_idle(pid, birth) {
            Ok(true) => {}
            Ok(false) => return 2,
            Err(error) => {
                eprintln!("daemon replacement: {error}");
                return 1;
            }
        }
    } else if let [role, tx_id] = args
        && role == "--adopt-live-switch"
    {
        if !runtime::valid_id(tx_id) {
            eprintln!("daemon adoption: invalid live-switch transaction id");
            return 2;
        }
        adopt_tx = Some(tx_id.as_str());
    } else if !args.is_empty() {
        eprintln!("usage: swarm daemon [restart|inspect-stopped-go|export-stopped-go]");
        return 2;
    }
    let configured = match crate::upgrade::bound_go_state() {
        Ok(bound) => bound.or_else(|| ipc::env_path("SWARM_DAEMON_STATE")),
        Err(err) => {
            eprintln!("daemon: {err}");
            return 1;
        }
    };
    let Some(configured) = configured else {
        eprintln!("daemon: not implemented");
        return 1;
    };
    match serve(configured, adopt_tx) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("daemon: serve: {err}");
            1
        }
    }
}

#[derive(Clone, Debug)]
struct LiveSwitchLock {
    tx_id: String,
    controller_pid: u32,
    controller_birth: u64,
    route: String,
    target: String,
}

#[derive(Clone, Debug)]
struct AdoptedReadiness {
    tx_id: String,
    slot: String,
    adopted: usize,
    exited: usize,
    receipt_listener_ready: bool,
}

struct AttachmentGuard<'a>(&'a AtomicUsize);

impl<'a> AttachmentGuard<'a> {
    fn enter(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter)
    }
}

impl Drop for AttachmentGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PrepareGuard {
    state: Arc<State>,
    tx_id: String,
}

impl Drop for PrepareGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.live_switch.lock()
            && guard.as_ref().is_some_and(|lock| lock.tx_id == self.tx_id)
        {
            *guard = None;
        }
    }
}

struct State {
    late_route: Value,
    lock_identity: [u64; 2],
    socket_identity: [u64; 2],
    stopped_go: Option<stopped_go::Store>,
    go_hermes: Option<Mutex<stopped_go::live::hermes_ledger::Ledger>>,
    root: PathBuf,
    endpoint: String,
    socket: PathBuf,
    sessions: RwLock<BTreeMap<String, Arc<Session>>>,
    subscribers: Mutex<Vec<Weak<Subscriber>>>,
    pilot_journal: Option<pilot_journal::Journal>,
    context_guard: context_guard::Store,
    launch_gate: Mutex<Option<guarded::Reservation>>,
    maintenance_gate: Mutex<String>,
    operation_locks: [Mutex<()>; 64],
    pending_resumes: Mutex<Vec<String>>,
    transactions: RwLock<()>,
    deletion_gate: Mutex<()>,
    handoff_wake: SyncSender<()>,
    generation: AtomicU64,
    attachments: AtomicUsize,
    live_switch: Mutex<Option<LiveSwitchLock>>,
    adopted_ready: Option<AdoptedReadiness>,
    schedule_socket: Option<PathBuf>,
}

fn project_sessions(endpoint: &str, sessions: &[Arc<Session>], rows: &mut [Value]) {
    let linked = discussions::linked_locals(endpoint, rows);
    let hints = sessions
        .iter()
        .zip(rows.iter())
        .filter(|(session, _)| linked.contains(&session.id))
        .map(|(session, row)| (session.id.clone(), session.discussion_hint(row)))
        .collect();
    discussions::project(endpoint, rows, &hints);
}

impl State {
    fn verify_idle(&self) -> io::Result<()> {
        let sessions = self.sessions.read().unwrap();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .filter(|id| runtime::valid_id(id))
                && (!entry.file_type()?.is_dir() || !sessions.contains_key(id))
            {
                return Err(io::Error::other(format!(
                    "cannot establish custody of session {id}"
                )));
            }
        }
        for session in sessions.values() {
            session.reconcile();
            let view = session.view(&self.endpoint);
            let group = field(&view, "group");
            if !matches!(group, "completed" | "ready_for_review")
                || group == "completed" && session.workspace_unconfirmed()
                || group == "ready_for_review" && !session.confirm_idle_observation()?
            {
                return Err(io::Error::other(format!(
                    "session {} is {group} or has unconfirmed custody",
                    session.id
                )));
            }
        }
        Ok(())
    }

    fn rows(&self) -> Vec<Value> {
        let sessions: Vec<_> = self.sessions.read().unwrap().values().cloned().collect();
        let mut rows: Vec<_> = sessions.iter().map(|s| s.view(&self.endpoint)).collect();
        if let Some(store) = &self.stopped_go {
            rows.extend(store.rows(&self.endpoint).into_iter().map(|mut row| {
                if self.go_hermes.is_some() && row["provider_mode"] == "shared-native" {
                    row["summary"] =
                        json!("Read-only Hermes terminal. Use swarm message for native input.");
                }
                row
            }));
        }
        project_sessions(&self.endpoint, &sessions, &mut rows);
        if self.stopped_go.is_some() {
            rows.sort_by_key(|row| std::cmp::Reverse(stopped_go::timestamp(&row["created_at"])));
        } else {
            rows.sort_by(|a, b| field(b, "created_at").cmp(field(a, "created_at")));
        }
        rows
    }

    fn projected_row(&self, mut row: Value) -> Value {
        let id = field(&row, "id");
        let mut current = self.rows();
        if let Some(index) = current
            .iter()
            .position(|candidate| field(candidate, "id") == id)
        {
            return current.swap_remove(index);
        }
        // A buffered event for a deleted viewer must not bring it back.
        if let Some(successor) = discussions::existing_successor(&self.endpoint, &current, id) {
            row["superseded_by"] = json!(successor);
        } else {
            row["roster_hidden"] = json!(true);
        }
        row
    }

    fn live_go(&self, request: &Value) -> Option<Arc<stopped_go::live::Owner>> {
        self.stopped_go
            .as_ref()?
            .live(&self.endpoint, field(request, "session_id"))
    }

    fn session(&self, request: &Value) -> io::Result<Arc<Session>> {
        let id = field(request, "session_id");
        let Some((endpoint, local)) = id.split_once('/') else {
            return Err(io::Error::other("invalid session id"));
        };
        if endpoint != self.endpoint || !runtime::valid_id(local) {
            return Err(io::Error::other("invalid session id"));
        }
        self.sessions
            .read()
            .unwrap()
            .get(local)
            .cloned()
            .ok_or_else(|| io::Error::other(format!("unknown session {id:?}")))
    }

    fn publish(&self, session: &Session) {
        self.pilot_refresh(session);
        let _ = self.handoff_wake.try_send(());
        if !self.subscribers.lock().unwrap().is_empty() {
            self.publish_row(session.view(&self.endpoint));
        }
    }

    fn publish_row(&self, row: Value) {
        let row = self.projected_row(row);
        self.broadcast_row(row);
    }

    fn broadcast_row(&self, row: Value) {
        let event = json!({
            "op": "event", "endpoint_id": self.endpoint, "session": row
        });
        self.subscribers.lock().unwrap().retain(|subscriber| {
            let Some(subscriber) = subscriber.upgrade() else {
                return false;
            };
            if subscriber.events.try_send(event.clone()).is_ok() {
                return true;
            }
            let _ = subscriber.conn.shutdown(Shutdown::Both);
            false
        });
    }

    fn journal(&self) -> io::Result<&pilot_journal::Journal> {
        self.pilot_journal
            .as_ref()
            .ok_or_else(|| io::Error::other("Pilot history requires native Rust state"))
    }

    fn pilot_refresh(&self, session: &Session) {
        let rows = self.sessions.read().unwrap();
        if let Some(journal) = &self.pilot_journal
            && rows
                .get(&session.id)
                .is_some_and(|row| std::ptr::eq(row.as_ref(), session))
        {
            pilot_journal::refresh(journal, session, &self.endpoint);
        }
    }

    fn reserve(
        &self,
        request: &Value,
        caps: &[&str],
        managed: Option<Value>,
        mailbox: Option<Value>,
    ) -> io::Result<Arc<Session>> {
        self.reserve_with_recovery(request, caps, managed, mailbox, None)
    }

    fn reserve_with_recovery(
        &self,
        request: &Value,
        caps: &[&str],
        managed: Option<Value>,
        mailbox: Option<Value>,
        expected_nonce: Option<&str>,
    ) -> io::Result<Arc<Session>> {
        if let Some(store) = &self.stopped_go {
            store.verify_rollback_scope()?;
            let launch = &request["launch"];
            let source = field(&launch["options"], "resume_from");
            let (endpoint, local) = source.split_once('/').unwrap_or((&self.endpoint, source));
            if field(launch, "agent") == "agy"
                && endpoint == self.endpoint
                && store.is_stopped_agent(local, "agy")
            {
                return Err(io::Error::other(
                    "Go Antigravity resume requires native account and checkout custody; resume this session with Go",
                ));
            }
            if field(launch, "agent") == "opencode"
                && endpoint == self.endpoint
                && store.is_stopped_agent(local, "opencode")
            {
                return Err(io::Error::other(
                    "Go OpenCode resume requires a verified native conversation and account binding; resume this session with its original Go owner",
                ));
            }
        }
        if self.stopped_go.is_some()
            && (managed.is_some()
                || mailbox.is_some()
                || !matches!(
                    field(&request["launch"], "agent"),
                    "claude" | "claude-code" | "agy" | "codex"
                )
                || request["launch"]["worktree"] == true
                || request["launch"]["options"].get("resume_from").is_some()
                    && !matches!(
                        field(&request["launch"], "agent"),
                        "codex" | "claude" | "claude-code"
                    )
                || ["resume_conversation_id", "resume_relocate", "handoff_from"]
                    .iter()
                    .any(|key| request["launch"]["options"].get(*key).is_some())
                || ["spawned_from", "spawn_intent", "supervision"]
                    .iter()
                    .any(|key| !field(&request["launch"], key).is_empty()))
        {
            return Err(io::Error::other(
                "stopped rollback supports ordinary non-worktree launches and qualified stopped Go Claude or Codex resume",
            ));
        }
        if managed.is_some()
            && runtime::launch_env(&request["launch"]["env"])
                .iter()
                .any(|(key, value)| key == "OPENAI_API_KEY" && !value.is_empty())
        {
            return Err(io::Error::other(
                "manager refuses API-key account substitution",
            ));
        }
        if !request["operation_id"].is_null() && request["operation_id"] != "" {
            return Err(io::Error::other(
                "launch operation requires the reliable owner launch protocol",
            ));
        }
        if !request["launch"]["profile"].is_null()
            && (!caps.contains(&crate::launch_profiles::CAP)
                || managed.is_some()
                || mailbox.is_some()
                || self.stopped_go.is_some())
        {
            return Err(io::Error::other("launch profile unavailable on this route"));
        }
        let mut request = request.clone();
        // The caller cannot stamp a linked launch; only resolving an owned source can.
        if let Some(fields) = request.as_object_mut() {
            fields.remove("resolved_agy_source");
        }
        let (recovery_revision, carry_stop) = request
            .get_mut("launch")
            .and_then(|launch| launch.get_mut("options"))
            .and_then(Value::as_object_mut)
            .map(|opts| {
                (
                    opts.shift_remove("recovery_revision"),
                    opts.shift_remove("carry_stop"),
                )
            })
            .unwrap_or_default();
        let checked = recovery_revision.is_some() || carry_stop.is_some();
        let launch = &request["launch"];
        let options = &launch["options"];
        if (options.get("resume_choice").is_some() || checked)
            && (!caps.contains(&ipc::resume::CAP)
                || checked && !caps.contains(&session::recovery::CAP)
                || carry_stop.is_some()
                    && (recovery_revision.is_some()
                        || options.as_object().is_none_or(|opts| opts.len() != 1))
                || managed.is_some()
                || mailbox.is_some()
                || expected_nonce.is_some()
                || self.stopped_go.is_some()
                || !matches!(field(launch, "agent"), "claude" | "codex")
                || field(options, "resume_from").is_empty()
                || options.get("resume_relocate").is_some()
                || options.get("resume_conversation_id").is_some()
                || options.get("handoff_from").is_some())
        {
            return Err(io::Error::other(
                "resume choice requires a stopped local owner session",
            ));
        }
        if options.get("handoff_from").is_some() {
            if !caps.contains(&"hands-off-handoff") || managed.is_some() {
                return Err(io::Error::other(
                    "hands-off-handoff capability was not negotiated for this owner route",
                ));
            }
            let _deletion = self.deletion_gate.lock().unwrap();
            let (bound, source, proof) = handoff::hands_off(self, &request)?;
            let mut prepared = Session::prepare(&bound)?;
            prepared.lineage["hands_off"] = proof;
            prepared.durable_checkout = true;
            return self.reserve_prepared(prepared, false, Some(source), None);
        }
        for (key, cap) in [
            ("resume_conversation_id", "external-resume"),
            ("resume_relocate", "resume-relocate"),
        ] {
            if options.get(key).is_some() && !caps.contains(&cap) {
                return Err(io::Error::other(format!(
                    "{cap} capability was not negotiated"
                )));
            }
        }
        if matches!(field(launch, "agent"), "claude" | "claude-code")
            && options.get("resume_conversation_id").is_some()
        {
            if managed.is_some() {
                return Err(io::Error::other(
                    "external Claude resume requires ordinary owner scope",
                ));
            }
            let prepared = Session::prepare_claude_external(launch, true)?;
            return self.reserve_prepared(prepared, false, None, None);
        }
        if field(launch, "agent") == "codex" && options.get("resume_conversation_id").is_some() {
            if managed.is_some() {
                return Err(io::Error::other(
                    "external Codex resume requires ordinary owner scope",
                ));
            }
            let prepared = Session::prepare_codex_external(launch)?;
            return self.reserve_prepared(prepared, false, None, None);
        }
        let resume = matches!(
            field(launch, "agent"),
            "agy" | "opencode" | "hermes" | "claude" | "claude-code" | "codex"
        ) && !field(options, "resume_from").is_empty();
        let _deletion = resume.then(|| self.deletion_gate.lock().unwrap());
        if resume && let Some(root) = self.root.parent() {
            let id = field(options, "resume_from")
                .rsplit('/')
                .next()
                .unwrap_or_default();
            let journal = crate::refresh::records(root)?;
            let row = &journal["records"][id];
            if matches!(field(row, "state"), "claimed" | "waiting")
                && row["nonce"].as_str() != expected_nonce
            {
                return Err(io::Error::other(
                    "the source is held by native maintenance; inspect refresh progress",
                ));
            }
        }
        if field(launch, "agent") == "hermes" && options.get("resume_from").is_some() && !resume {
            return Err(io::Error::other("resume_from requires a saved session"));
        }
        if resume {
            let source = field(options, "resume_from").to_owned();
            if field(launch, "agent") == "hermes" {
                if managed.is_some()
                    || !["spawned_from", "spawn_intent", "supervision"]
                        .into_iter()
                        .all(|key| launch[key].is_null())
                {
                    return Err(io::Error::other("unsupported Hermes resume lineage"));
                }
                let qualified = if source.contains('/') {
                    source
                } else {
                    format!("{}/{}", self.endpoint, source)
                };
                let predecessor = self.session(&json!({"session_id":qualified}))?;
                let prepared = Session::prepare_bound(&request, Some(&predecessor))?;
                return self.reserve_prepared_bound(prepared, false, None, None, Some(predecessor));
            }
            let qualified = if source.contains('/') {
                source.clone()
            } else {
                format!("{}/{}", self.endpoint, source)
            };
            if let Some(store) = &self.stopped_go
                && matches!(field(launch, "agent"), "codex" | "claude" | "claude-code")
            {
                let (endpoint, local) = qualified.split_once('/').expect("qualified source");
                if endpoint != self.endpoint || expected_nonce.is_some() {
                    return Err(io::Error::other(
                        "Go resume requires an ordinary local source",
                    ));
                }
                let mut reservation = self.claim_launch()?;
                let (prepared, _listener) = store.prepare_resume(launch, &qualified, local)?;
                runtime::private_dir(&self.root)?;
                return self.reserve_locked(prepared, false, None, None, None, &mut reservation);
            }
            let session = self.session(&json!({"session_id":qualified}))?;
            if let Some(stop) = carry_stop {
                if !stop.is_null() && !stop.as_str().is_some_and(runtime::valid_id) {
                    return Err(io::Error::other("invalid carry stop"));
                }
                let view = self
                    .rows()
                    .into_iter()
                    .find(|row| row["id"] == qualified)
                    .ok_or_else(|| io::Error::other("carry source no longer exists"))?;
                if let Some(reason) =
                    session::recovery::carry::hold(&session.dir, &qualified, stop.as_str(), &view)?
                {
                    return Err(io::Error::other(reason));
                }
            }
            if let Some(revision) = &recovery_revision {
                let row = self.check_preview(&session, launch, revision)?;
                if !row.actionable() {
                    return Err(io::Error::other(row.next));
                }
            }
            if matches!(field(launch, "agent"), "claude" | "claude-code") {
                if managed.is_some() {
                    return Err(io::Error::other("unsupported Claude resume role"));
                }
                let prepared = session.prepare_claude_resume(launch, &qualified)?;
                return self.reserve_prepared(prepared, false, None, None);
            }
            if field(launch, "agent") == "codex" {
                if managed.is_some() {
                    return Err(io::Error::other("unsupported Codex resume role"));
                }
                let prepared = if let Some(nonce) = expected_nonce {
                    let root = self
                        .root
                        .parent()
                        .ok_or_else(|| io::Error::other("missing maintenance root"))?;
                    let document = crate::refresh::records(root)?;
                    let claim = &document["records"][&session.id];
                    if claim["nonce"] != nonce || claim["source_instance"] != session.incarnation()
                    {
                        return Err(io::Error::other(
                            "native recovery claim no longer matches the source",
                        ));
                    }
                    let proof = claim["account_proof"]
                        .as_object()
                        .map(|_| &claim["account_proof"]);
                    session.prepare_codex_resume_with_relogin(launch, &qualified, proof)?
                } else {
                    session.prepare_codex_resume(launch, &qualified)?
                };
                return self.reserve_prepared(prepared, false, None, None);
            }
            if field(launch, "agent") == "opencode" {
                if managed.is_some()
                    || launch["options"]
                        .as_object()
                        .is_none_or(|options| options.len() != 1)
                    || launch.as_object().is_none_or(|fields| {
                        fields.keys().any(|key| {
                            !matches!(
                                key.as_str(),
                                "agent" | "cwd" | "env" | "name" | "cols" | "rows" | "options"
                            )
                        })
                    })
                {
                    return Err(io::Error::other("unsupported OpenCode resume parameters"));
                }
                let prepared = session.prepare_opencode_resume(launch, &source)?;
                return self.reserve_prepared(prepared, false, None, None);
            }
            session.expand_agy_resume(&mut request, &source)?;
        }
        let (mut bound, source) = if mailbox.is_some() {
            (request, None)
        } else {
            handoff::bind(self, &request)?
        };
        if let Some(scope) = managed
            .as_ref()
            .filter(|scope| scope["launch"]["agent"] == "claude")
        {
            crate::providers::claude::verify_project_authority(
                std::path::Path::new(field(scope, "claude_home")),
                std::path::Path::new(field(&scope["launch"], "cwd")),
                &scope["project_authority"],
            )?;
        }
        // The mailbox is bound by the reliable launch protocol before provider setup.
        if !resume && managed.is_none() {
            mail::name_dispatcher_worker(&mut bound["launch"], mailbox.as_ref());
        }
        let mut prepared = Session::prepare(&bound)?;
        prepared.durable_checkout = source.is_some();
        if let Some(scope) = mailbox {
            prepared.bind_mail(scope);
        }
        if let Some(scope) = managed.as_ref() {
            if source.is_some() {
                return Err(io::Error::other(
                    "manager cannot inherit an ordinary handoff scope",
                ));
            }
            self.bind_manager(&mut prepared, scope)?;
        }
        if self.stopped_go.is_some() {
            prepared.bind_go_rollback(&bound)?;
            runtime::private_dir(&self.root)?;
        }
        self.reserve_prepared(prepared, false, source, managed)
    }

    fn bind_manager(&self, prepared: &mut session::Prepared, scope: &Value) -> io::Result<()> {
        let mut binding = scope.clone();
        if scope["launch"]["agent"] == "claude"
            && let Some(previous) = manager::native_resume(scope)
        {
            let predecessor =
                self.session(&json!({"session_id":previous["binding"]["session"]}))?;
            if !predecessor.manager_parked(previous)? {
                return Err(io::Error::other(
                    "Claude manager predecessor is not proved parked",
                ));
            }
            binding["claude_resume"] =
                predecessor.claude_park_resume_record(&previous["binding"])?;
        }
        prepared.bind_manager(binding)
    }

    fn reserve_prepared(
        &self,
        prepared: session::Prepared,
        scheduled: bool,
        source: Option<(String, String)>,
        managed: Option<Value>,
    ) -> io::Result<Arc<Session>> {
        self.reserve_prepared_bound(prepared, scheduled, source, managed, None)
    }

    fn reserve_prepared_bound(
        &self,
        prepared: session::Prepared,
        scheduled: bool,
        source: Option<(String, String)>,
        managed: Option<Value>,
        predecessor: Option<Arc<Session>>,
    ) -> io::Result<Arc<Session>> {
        let mut reservation = self.claim_launch()?;
        self.reserve_locked(
            prepared,
            scheduled,
            source,
            managed,
            predecessor,
            &mut reservation,
        )
    }

    fn reserve_locked(
        &self,
        mut prepared: session::Prepared,
        scheduled: bool,
        source: Option<(String, String)>,
        managed: Option<Value>,
        predecessor: Option<Arc<Session>>,
        reservation: &mut std::sync::MutexGuard<'_, Option<guarded::Reservation>>,
    ) -> io::Result<Arc<Session>> {
        if let Some((local, instance)) = source {
            if !self.sessions.read().unwrap().get(&local).is_some_and(|s| {
                s.incarnation() == instance
                    && !(prepared.provider.agent == "claude"
                        && prepared.lineage["spawn_intent"] == "handoff"
                        && s.lineage
                            .get("launch_profile")
                            .is_some_and(|saved| prepared.lineage["launch_profile"] != *saved))
                    && if prepared.lineage["hands_off"].is_object() {
                        if prepared.lineage["hands_off"]["kind"] == "opencode" {
                            s.verify_opencode_handoff(&prepared.lineage["hands_off"])
                                .is_ok()
                        } else {
                            s.hands_off_source().is_ok_and(|(_, _, _, proof)| {
                                proof == prepared.lineage["hands_off"]
                            })
                        }
                    } else {
                        s.is_live() && s.verify_effective().is_ok()
                    }
            }) {
                return Err(io::Error::other(
                    "handoff: source changed during provider admission",
                ));
            }
            prepared.lineage["source_instance"] = json!(instance);
        }
        if self
            .sessions
            .read()
            .unwrap()
            .values()
            .filter(|s| s.is_live())
            .count()
            + self
                .stopped_go
                .as_ref()
                .map_or(0, |store| store.live_ids().len())
            >= SESSION_LIMIT
        {
            return Err(io::Error::other("session limit reached"));
        }
        if let Some(predecessor) = &predecessor {
            if !self
                .sessions
                .read()
                .unwrap()
                .get(&predecessor.id)
                .is_some_and(|stored| Arc::ptr_eq(stored, predecessor))
            {
                return Err(io::Error::other(
                    "Hermes resume source is no longer retained",
                ));
            }
            let claim = &prepared.lineage["classic_hermes_resume"];
            if claim.is_object() {
                predecessor.check_classic_hermes_predecessor(claim)?;
                let conversation = field(claim, "conversation");
                if self
                    .sessions
                    .read()
                    .unwrap()
                    .values()
                    .any(|row| row.could_own_classic_hermes(conversation))
                {
                    return Err(io::Error::other(
                        "Hermes conversation already has a live or unconfirmed writer",
                    ));
                }
            } else {
                predecessor.resume_directory()?;
                predecessor.hermes_check_successor()?;
            }
        }
        if let Some(directory) = scheduling::conflict(self, &prepared.cwd, scheduled) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("workspace overlaps active Swarm session in {directory}"),
            ));
        }
        if let Some(id) = prepared.claude_resume["conversation_id"].as_str()
            && self
                .sessions
                .read()
                .unwrap()
                .values()
                .any(|row| row.owns_claude_conversation(id))
        {
            return Err(io::Error::other(
                "Claude conversation already has a live or unconfirmed writer",
            ));
        }
        if let Some(id) = prepared.codex_resume["thread"].as_str()
            && self
                .sessions
                .read()
                .unwrap()
                .values()
                .any(|row| row.owns_codex_thread(id))
        {
            return Err(io::Error::other(
                "Codex thread already has a live or unconfirmed writer",
            ));
        }
        if (prepared.codex_resume["external_rollout"].is_object()
            || prepared.codex_resume["selected"] == true)
            && self.stopped_go.is_none()
        {
            prepared.link_reattachment(&self.endpoint, &self.sessions.read().unwrap());
        }
        if !prepared.resume.is_null()
            && self
                .sessions
                .read()
                .unwrap()
                .values()
                .any(|session| session.opencode_owns(&prepared.resume["rootID"]))
        {
            return Err(io::Error::other("OpenCode root already has a worker"));
        }
        let _recovery_ledger = if let Some(scope) = managed
            .as_ref()
            .filter(|scope| !scope["resume_recovery"].is_null())
        {
            let root = self
                .root
                .parent()
                .ok_or_else(|| io::Error::other("missing manager supervisor root"))?;
            Some(crate::discord::lock_resume_ledger(root, scope)?)
        } else {
            None
        };
        let manager_guard = if let Some(scope) = managed.as_ref() {
            let conversation = field(&scope["launch"]["manager"], "conversation_id");
            let guard_root = self.root.join("manager-launches");
            runtime::private_dir(&guard_root)?;
            let key = format!("{:x}", Sha256::digest(conversation.as_bytes()));
            let marker = guard_root.join(format!("{key}.json"));
            let sessions = self.sessions.read().unwrap();
            let existing = sessions
                .values()
                .find(|session| {
                    session.owns_manager_launch(conversation, &scope["launch_operation"])
                })
                .cloned();
            let recorded = match runtime::read_json(&marker) {
                Ok(record) => Some(record),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Err(err),
            };
            let mut previous_id = None;
            if !scope["resume_request"].is_null() {
                let local = field(&scope["resume_request"]["binding"], "session")
                    .strip_prefix(&format!("{}/", self.endpoint))
                    .filter(|id| runtime::valid_id(id))
                    .ok_or_else(|| io::Error::other("manager predecessor is not retained"))?;
                let retired = match sessions.get(local) {
                    Some(previous) => {
                        previous.owns_manager(conversation)
                            && previous.manager_parked(&scope["resume_request"])?
                    }
                    // A deleted predecessor proves retirement only through its witness.
                    None => manager::deletion(&self.root, local)?
                        .ok_or_else(|| io::Error::other("manager predecessor is not retained"))
                        .map(|witness| {
                            witness["manager"]["launch"]["manager"]["conversation_id"]
                                == conversation
                                && witness["retire"]["request"] == scope["resume_request"]
                        })?,
                };
                if !retired {
                    return Err(io::Error::other(
                        "manager predecessor is not proved retired",
                    ));
                }
                previous_id = Some(if scope["resume_recovery"].is_null() {
                    local.to_owned()
                } else {
                    session::manager_recovery::rollover(
                        self,
                        &sessions,
                        &prepared,
                        recorded.as_ref(),
                        existing.as_deref(),
                    )?
                });
            } else if existing.is_none()
                && sessions
                    .values()
                    .any(|session| session.owns_manager(conversation))
            {
                return Err(io::Error::other(
                    "discussion already has a durable manager reservation",
                ));
            }
            drop(sessions);
            if let Some(session) = existing {
                if reservation.is_some() {
                    return Err(io::Error::other("guarded reservation already exists"));
                }
                let matches = recorded.as_ref().is_some_and(|record| {
                    record["session_id"] == session.id
                        && record["operation_id"] == scope["launch_operation"]
                        && record["request_hash"] == scope["request_hash"]
                });
                if !matches
                    && recorded.as_ref().is_some_and(|record| {
                        record["session_id"].as_str() != previous_id.as_deref()
                    })
                {
                    return Err(io::Error::other(
                        "discussion already has a durable manager reservation",
                    ));
                }
                let session = if let Some(rebound) = session.rebind_unstarted_recovery(&prepared)? {
                    let rebound = Arc::new(rebound);
                    self.sessions
                        .write()
                        .unwrap()
                        .insert(rebound.id.clone(), rebound.clone());
                    rebound
                } else {
                    session
                };
                session.resume_manager_reservation(prepared)?;
                if !matches {
                    runtime::write_json(
                        &marker,
                        &json!({"session_id":session.id,"operation_id":scope["launch_operation"],"request_hash":scope["request_hash"]}),
                    )?;
                }
                return Ok(session);
            }
            if recorded
                .as_ref()
                .and_then(|record| record["session_id"].as_str())
                != previous_id.as_deref()
            {
                return Err(io::Error::other(
                    "discussion already has a durable manager reservation",
                ));
            }
            Some((marker, recorded))
        } else {
            None
        };
        if let Some(guard) = reservation.as_mut() {
            guard.claim(
                &self.root,
                managed.as_ref(),
                manager_guard.and_then(|(_, prior)| prior),
            )?;
            let session = Arc::new(Session::reserve(&self.root, prepared, Some(guard))?);
            guard.publish_marker(&self.root)?;
            // Publication waits until the guarded effect is irrevocable.
            return Ok(session);
        }
        let session = Arc::new(Session::reserve(&self.root, prepared, None)?);
        if let Some(predecessor) = predecessor {
            predecessor.hermes_mark_successor(&session)?;
        }
        self.sessions
            .write()
            .unwrap()
            .insert(session.id.clone(), session.clone());
        if let Some((marker, _)) = manager_guard {
            let scope = managed.as_ref().unwrap();
            runtime::write_json(
                &marker,
                &json!({"session_id":session.id,"operation_id":scope["launch_operation"],"request_hash":scope["request_hash"]}),
            )?;
        }
        Ok(session)
    }

    fn start(&self, session: &Session) -> io::Result<Value> {
        let spawn = self
            .prepare_shim(session, None)
            .and_then(|(mut shim, bootstrap)| Ok((shim.spawn()?, bootstrap)));
        let (child, bootstrap) = match spawn {
            Ok(pair) => pair,
            Err(error) => {
                session.fail_before_spawn()?;
                return Err(error);
            }
        };
        self.finish_start(session, child, &bootstrap)
    }

    fn prepare_shim(
        &self,
        session: &Session,
        session_hash: Option<&str>,
    ) -> io::Result<(Command, Value)> {
        let root = self
            .root
            .parent()
            .ok_or_else(|| io::Error::other("session root has no owner directory"))?;
        let log = if self.stopped_go.is_some() {
            self.root.join("daemon.log")
        } else {
            crate::clean::DiagnosticLog::path(root)
        };
        session.prepare_shim(&log, session_hash)
    }

    fn finish_start(
        &self,
        session: &Session,
        child: Child,
        bootstrap: &Value,
    ) -> io::Result<Value> {
        session.bootstrap(child, bootstrap)?;
        session.await_ready()?;
        self.pilot_refresh(session);
        let _ = self.handoff_wake.try_send(());
        let mut view = session.view(&self.endpoint);
        if view["resumed_from"].is_string() {
            view = self.projected_row(view);
        }
        self.broadcast_row(view.clone());
        Ok(view)
    }
}

/// Keep provider output, paths, titles and caller-supplied fields out of the daemon log.
fn resume_event(
    source: &str,
    operation: &str,
    successor: &str,
    stage: &'static str,
    reason: &'static str,
) -> String {
    let source = if runtime::valid_id(source)
        || source.split_once('/').is_some_and(|(ep, id)| {
            ep.strip_prefix("ep-")
                .is_some_and(|s| s.len() == 8 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                && runtime::valid_id(id)
        }) {
        source
    } else {
        "redacted"
    };
    let operation = if ipc::spawn::issued_at(operation).is_some() {
        operation
    } else {
        "-"
    };
    let successor = if runtime::valid_id(successor) {
        successor
    } else {
        "-"
    };
    let boot = session::boot_id().unwrap_or_else(|| "-".into());
    format!(
        "{} daemon: resume {stage} for {source:?}: {reason} boot={boot} operation={operation} successor={successor}",
        runtime::timestamp_now()
    )
}

fn log_resume_refusal(source: &str, error: &io::Error) {
    if !source.is_empty() {
        eprintln!(
            "{}",
            resume_event(source, "", "", "refused", ipc::resume::reason(error))
        );
    }
}

pub(crate) fn endpoint(root: &std::path::Path) -> String {
    let digest = Sha256::digest(root.as_os_str().as_bytes());
    format!(
        "ep-{}",
        digest[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

fn serve(configured: PathBuf, adopt_tx: Option<&str>) -> io::Result<()> {
    runtime::private_dir(&configured)?;
    let root = fs::canonicalize(configured)?;
    let root_meta = fs::symlink_metadata(&root)?;
    let canonical_lock = root.join("daemon.lock");
    let lock = ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or_else(|| canonical_lock.clone());
    let bound = crate::upgrade::bound_go_state()?.is_some();
    let opted_in = bound || std::env::var(stopped_go::OPT_IN).ok().as_deref() == Some("1");
    let adopt_live = std::env::var(stopped_go::live::OPT_IN).ok().as_deref() == Some("1");
    if adopt_live && !opted_in {
        return Err(io::Error::other(
            "live Go compatibility requires the stopped Go compatibility opt-in",
        ));
    }
    if opted_in && lock != canonical_lock {
        return Err(io::Error::other(
            "stopped Go compatibility requires the canonical daemon lock",
        ));
    }
    // Alternate sockets and lock overrides cannot create two Rust writers for one state root.
    let _lock = runtime::lock(&lock)?;
    use std::os::unix::fs::MetadataExt;
    let lock_meta = _lock.metadata()?;
    let socket = ipc::socket_path()?;
    if opted_in {
        stopped_go::verify_daemon_stopped(&root, &socket)?;
    }
    let stopped_go = if bound {
        Some(stopped_go::Store::open_cutover(&root)?)
    } else {
        stopped_go::Store::open(&root, opted_in, adopt_live)?
    };
    let go_hermes = if std::env::var(stopped_go::live::hermes_ledger::OPT_IN).as_deref() == Ok("1")
    {
        if !stopped_go
            .as_ref()
            .is_some_and(stopped_go::Store::has_live_hermes)
        {
            return Err(io::Error::other(
                "Go Hermes semantic compatibility requires a qualified live Go Hermes viewer",
            ));
        }
        Some(Mutex::new(stopped_go::live::hermes_ledger::Ledger::open(
            &root,
        )?))
    } else {
        None
    };
    let ownership = root.join(".rust-state-writer.lock");
    let _state_lock = if lock == ownership || opted_in {
        None
    } else {
        Some(runtime::lock(&ownership)?)
    };
    let endpoint = endpoint(&root);
    let adopting_journal = if let Some(tx_id) = adopt_tx {
        if stopped_go.is_some() {
            return Err(io::Error::other(
                "live-switch adoption is unsupported during Go cutover",
            ));
        }
        let install = crate::upgrade::verified_install().ok_or_else(|| {
            io::Error::other("live-switch adoption requires a verified managed installation")
        })?;
        let journal = crate::upgrade::live_journal::load(&install.root)?
            .ok_or_else(|| io::Error::other("missing live-switch journal for adoption"))?;
        let slot_matches = match journal.phase.as_str() {
            "adopting" => journal.target == install.slot,
            "recovering-source" => journal.source == install.slot,
            _ => false,
        };
        if journal.tx_id != tx_id
            || !slot_matches
            || journal.endpoint != endpoint
            || std::path::Path::new(&journal.state_root) != root
            || journal.state_identity != [root_meta.dev(), root_meta.ino()]
        {
            return Err(io::Error::other(
                "live-switch journal does not match this adopting supervisor",
            ));
        }
        Some((install.slot.clone(), journal))
    } else {
        None
    };
    let expected_ids: std::collections::BTreeSet<&str> = adopting_journal
        .as_ref()
        .map(|(_, journal)| journal.sessions.iter().map(|s| s.id.as_str()).collect())
        .unwrap_or_default();
    let runtime_root = root.join("rust-v1");
    let mut sessions = BTreeMap::new();
    if let Some(store) = &stopped_go {
        for path in stopped_go::export::collect(&root)? {
            let id = path
                .file_name()
                .and_then(|x| x.to_str())
                .expect("validated Rust ID");
            if store.exported(id)? || stopped_go::export::was_published(&path)? {
                continue;
            }
            let session = Session::load(path)?;
            session.reconcile();
            sessions.insert(session.id.clone(), Arc::new(session));
        }
    } else {
        runtime::private_dir(&runtime_root)?;
        runtime::private_dir(&runtime_root.join("operations"))?;
        guarded::recover(&runtime_root, &endpoint)?;
        removal::recover(&runtime_root)?;
        for entry in fs::read_dir(&runtime_root)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Some(id) = entry
                    .file_name()
                    .to_str()
                    .filter(|id| runtime::valid_id(id))
            {
                match Session::load(entry.path()) {
                    Ok(session) => {
                        if let Err(error) = session.settle_unregistered() {
                            eprintln!("daemon: unsettled resume {}: {error}", session.id);
                        }
                        if let Err(error) = session.repair_checkout_reservation() {
                            eprintln!("daemon: worktree reservation {}: {error}", session.id);
                        }
                        session.reconcile();
                        sessions.insert(session.id.clone(), Arc::new(session));
                    }
                    Err(err) if expected_ids.contains(id) => {
                        return Err(io::Error::other(format!(
                            "live-switch adoption failed to load expected session {id}: {err}"
                        )));
                    }
                    Err(err) => eprintln!("daemon: session {id}: {err}"),
                }
            }
        }
    }
    if stopped_go.is_none() {
        session::roster::link_imports(&mut sessions);
    }
    let mut adopted_ready = None;
    if let Some((slot, journal)) = &adopting_journal {
        let mut adopted = 0usize;
        let mut exited = 0usize;
        for expected in &journal.sessions {
            let session = sessions.get(&expected.id).ok_or_else(|| {
                io::Error::other(format!(
                    "live-switch adoption missing expected session {}",
                    expected.id
                ))
            })?;
            if session.verify_adopted(expected)? {
                adopted += 1;
            } else {
                exited += 1;
            }
        }
        adopted_ready = Some(AdoptedReadiness {
            tx_id: journal.tx_id.clone(),
            slot: slot.clone(),
            adopted,
            exited,
            receipt_listener_ready: false,
        });
    }
    if let Some(parent) = socket.parent().filter(|p| !p.as_os_str().is_empty()) {
        runtime::private_dir(parent)?;
    }
    // The daemon allocates files and sockets only within private state directories.
    // Set the process mask before starting workers so there is no bind/chmod exposure.
    unsafe { libc::umask(0o077) };
    runtime::reclaim_socket(&socket)?;
    // Imported Go sessions keep their original log and writer custody.
    let mut log = stopped_go
        .is_none()
        .then(|| crate::clean::DiagnosticLog::open_owner(&crate::clean::DiagnosticLog::path(&root)))
        .transpose()?;
    let listener = runtime::bind(&socket)?;
    let sock_meta = fs::symlink_metadata(&socket)?;
    let socket_identity = [sock_meta.dev(), sock_meta.ino()];
    let lock_identity = [lock_meta.dev(), lock_meta.ino()];
    let late_route = if stopped_go.is_none() {
        late_mail_peer::register(&root, &socket).unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    if stopped_go.is_none() {
        crate::environment::save(&root)?;
    }
    let (handoff_wake, handoff_events) = mpsc::sync_channel(1);
    let receipt = if stopped_go.is_none() {
        scheduling::socket(&socket)
            .map_err(|e| {
                eprintln!("daemon: scheduled completion listener unavailable: {e}");
                e
            })
            .ok()
    } else {
        None
    };
    if let Some(ready) = adopted_ready.as_mut() {
        ready.receipt_listener_ready = receipt.is_some();
    }
    if stopped_go.is_none() {
        let pin = crate::upgrade::publish_pin(crate::upgrade::PinSpec::Daemon {
            state_root: root.clone(),
            state_identity: [root_meta.dev(), root_meta.ino()],
            endpoint: endpoint.clone(),
            lock_identity,
            socket_identity,
        });
        if let Err(err) = pin {
            if adopt_tx.is_some() {
                return Err(io::Error::other(format!(
                    "live-switch adoption could not publish daemon pin: {err}"
                )));
            }
            eprintln!("daemon: retaining admission lock: {err}");
        }
    }
    let pilot_journal = stopped_go.is_none().then(|| {
        pilot_journal::Journal::load(
            &runtime_root,
            sessions.values().map(|session| session.view(&endpoint)),
        )
    });
    let state = Arc::new(State {
        late_route,
        lock_identity,
        socket_identity,
        context_guard: context_guard::Store::open(&root),
        stopped_go,
        go_hermes,
        handoff_wake,
        pilot_journal,
        root: runtime_root,
        endpoint,
        socket,
        sessions: RwLock::new(sessions),
        subscribers: Mutex::new(Vec::new()),
        launch_gate: Mutex::new(None),
        maintenance_gate: Mutex::new(String::new()),
        operation_locks: std::array::from_fn(|_| Mutex::new(())),
        pending_resumes: Mutex::new(Vec::new()),
        transactions: RwLock::new(()),
        deletion_gate: Mutex::new(()),
        generation: AtomicU64::new(1),
        attachments: AtomicUsize::new(0),
        live_switch: Mutex::new(None),
        adopted_ready,
        schedule_socket: receipt.as_ref().map(|(path, _)| path.clone()),
    });
    if state.stopped_go.is_none() {
        let watcher = state.clone();
        thread::spawn(move || maintenance::run(watcher));
        let handoffs = state.clone();
        let _ = handoffs.handoff_wake.try_send(());
        thread::spawn(move || supervision::run(handoffs, handoff_events));
        if let Some((_, listener)) = receipt {
            scheduling::receipts(listener, state.clone());
        }
    }
    if state.stopped_go.is_none() {
        for session in state.sessions.read().unwrap().values() {
            if let Ok(Some(id)) = session.resume_operation() {
                state.pending_resumes.lock().unwrap().push(id);
            }
        }
        reliable::settle_pending(&state);
    }
    let monitor = state.clone();
    let mut retry_resumes = std::time::Instant::now();
    let mut boots = session::recovery::Boots::start(&state);
    let mut retry_inventory = std::time::Instant::now() + Duration::from_secs(5);
    thread::spawn(move || {
        let mut adopted = monitor
            .stopped_go
            .as_ref()
            .map(stopped_go::Store::live_ids)
            .unwrap_or_default();
        loop {
            if let Some(log) = &mut log {
                log.tick();
            }
            thread::sleep(Duration::from_millis(150));
            if let Some(store) = &monitor.stopped_go {
                adopted.retain(|id| match store.observe_exit(id, &monitor.endpoint) {
                    Ok(Some(row)) => {
                        monitor.publish_row(row);
                        false
                    }
                    _ => true,
                });
            }
            let sessions: Vec<_> = monitor.sessions.read().unwrap().values().cloned().collect();
            let retry = std::time::Instant::now() >= retry_resumes;
            for session in &sessions {
                if retry {
                    session.retry_abandoned();
                }
                if session.reconcile() {
                    monitor.publish(session);
                } else {
                    monitor.pilot_refresh(session);
                }
            }
            if retry {
                reliable::settle_pending(&monitor);
                retry_resumes = std::time::Instant::now() + Duration::from_secs(1);
            }
            if let Some(index) = &mut boots {
                if let Err(error) = index.save(&monitor.root, sessions.iter(), false) {
                    eprintln!("daemon: reboot inventory degraded: {error}");
                    boots = None;
                    retry_inventory = std::time::Instant::now() + Duration::from_secs(5);
                }
            } else if std::time::Instant::now() >= retry_inventory {
                retry_inventory = std::time::Instant::now() + Duration::from_secs(5);
                boots = session::recovery::Boots::start(&monitor);
            }
        }
    });
    for incoming in listener.incoming() {
        let stream = incoming?;
        let state = state.clone();
        thread::spawn(move || {
            let _ = connection(stream, &state);
        });
    }
    Ok(())
}

type Writer = Arc<Mutex<UnixStream>>;

fn reply(destination: &Writer, state: &State, mut message: Value) -> io::Result<()> {
    message["endpoint_id"] = json!(state.endpoint);
    runtime::write_control(&mut *destination.lock().unwrap(), &message)
}

fn connection(mut stream: UnixStream, state: &Arc<State>) -> io::Result<()> {
    let _cleanup = Close(stream.try_clone()?);
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut first = [0];
    stream.read_exact(&mut first)?;
    if first == *b"V" {
        stream.read_exact(&mut [0; 4])?;
        return stream.write_all(&2u32.to_be_bytes());
    }
    let hello = runtime::read_control(&mut first.as_slice().chain(&mut stream))?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    if field(&hello, "op") != "hello" || hello["protocol_version"] != VERSION {
        return reply(
            &writer,
            state,
            json!({"op": "error", "error": "incompatible protocol version"}),
        );
    }
    let manager_available = state.stopped_go.is_none()
        && hello["capabilities"].as_array().is_some_and(|caps| {
            caps.iter()
                .any(|cap| cap.as_str().is_some_and(|cap| cap.starts_with("manager-")))
        })
        && crate::discord::native_manager_available(state.socket.to_string_lossy().as_ref());
    let worker_origin_available = state.stopped_go.is_none()
        && state.root.parent().is_some_and(|root| {
            crate::discord::worker_input_available(root, state.socket.to_string_lossy().as_ref())
        });
    let guild_worker_available = state.stopped_go.is_none()
        && state.root.parent().is_some_and(|root| {
            crate::discord::worker_input_guild_available(
                root,
                state.socket.to_string_lossy().as_ref(),
            )
        });
    let caps: Vec<_> = hello["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|cap| {
            if matches!(*cap, crate::refresh::CAP | ipc::guarded::CAP) {
                return state.stopped_go.is_none();
            }
            if let Some(legacy) = &state.stopped_go {
                return matches!(*cap, "subscribe" | "attach")
                    || *cap == "opencode-history-v1" && legacy.has_live_opencode()
                    || state.go_hermes.is_some()
                        && matches!(*cap, "semantic-send" | "semantic-target");
            }
            (*cap == late_mail_peer::CAP && !state.late_route.is_null())
                || matches!(*cap, crate::teammate::MAIL_CAP | crate::teammate::FILE_CAP)
                || worker_origin_available
                    && matches!(*cap, "message-origin" | "worker-discord-origin-v1")
                || guild_worker_available && *cap == "worker-discord-guild-origin-v1"
                || manager_available
                    && matches!(
                        *cap,
                        "manager-launch"
                            | "manager-provenance"
                            | "message-origin"
                            | "manager-retire"
                            | "manager-retire-resume-v1"
                            | manager::QUOTA_RETIRE_CAP
                            | manager::STEERED_RETIRE_CAP
                            | manager::EXITED_RETIRE_CAP
                            | manager::NATIVE_CLI_CAP
                            | manager::RESUME_RECOVERY_CAP
                            | crate::discord::enrolled_worker::CAP
                    )
                || matches!(
                    *cap,
                    "attach"
                        | "agy-permission-v1"
                        | "agy-permission-cli-v1"
                        | "subscribe"
                        | "owner-launch"
                        | crate::launch_profiles::CAP
                        | crate::discord::INBOX_V4
                        | "hands-off-handoff"
                        | "claude-batch-takeover-v1"
                        | context_guard::CAPABILITY
                        | "external-resume"
                        | "resume-relocate"
                        | ipc::resume::CAP
                        | session::recovery::CAP
                        | "semantic-send"
                        | "journal"
                        | "journal-subscribe-from"
                        | "semantic-target"
                        | "opencode-history-v1"
                        | "native-requests-v1"
                        | crate::bootstrap::UNATTENDED
                        | crate::bootstrap::RESTART
                        | crate::bootstrap::LIVE_SWITCH
                )
                || (state.schedule_socket.is_some() && scheduling::CAPS.contains(cap)
                    || *cap == crate::schedule::catalog::CAP
                    || *cap == crate::schedule::catalog::CONTROL
                    || *cap == crate::schedule::catalog::UPLOAD_CAP)
        })
        .collect();
    let mut welcome = json!({
        "op": "hello", "protocol_version": VERSION,
        "build_version": option_env!("SWARM_BUILD_VERSION").unwrap_or("dev"),
    });
    if !caps.is_empty() {
        welcome["capabilities"] = json!(caps);
    }
    if caps.contains(&late_mail_peer::CAP) {
        welcome["late_mail_route"] = state.late_route.clone();
    }
    reply(&writer, state, welcome)?;
    if caps.contains(&crate::schedule::catalog::UPLOAD_CAP) {
        let root = state
            .root
            .parent()
            .ok_or_else(|| io::Error::other("missing owner state root"))?;
        return crate::schedule::catalog::serve_upload(root, &stream, &state.endpoint);
    }
    stream.set_read_timeout(None)?;
    let mut subscribed = None;
    let mut peek_offer = None;
    let mut held_prepare: Option<PrepareGuard> = None;
    loop {
        let (tag, payload) = wire::read_frame(&mut stream)?;
        if tag != wire::CONTROL {
            continue;
        }
        let request: Value = serde_json::from_slice(&payload)?;
        if request["endpoint_id"] != state.endpoint {
            reply(
                &writer,
                state,
                json!({"op": "error", "error": "invalid endpoint id"}),
            )?;
            continue;
        }
        let op = field(&request, "op");
        if let Some(ledger) = &state.go_hermes
            && (matches!(op, "semantic_send" | "semantic_status")
                && caps.contains(&"semantic-send")
                || op == "semantic_target" && caps.contains(&"semantic-target"))
        {
            let result = state
                .live_go(&request)
                .ok_or_else(|| io::Error::other("Go Hermes viewer is unavailable"))
                .and_then(|owner| owner.hermes_semantic(&mut ledger.lock().unwrap(), &request));
            let message = result.unwrap_or_else(|err| {
                json!({
                    "op":"error","operation_id":request["operation_id"],"error":err.to_string(),
                })
            });
            reply(&writer, state, message)?;
            continue;
        }
        if state.stopped_go.is_some()
            && !matches!(
                op,
                "list"
                    | "subscribe"
                    | "rename"
                    | "set_tag"
                    | "launch"
                    | "attach"
                    | "agy-permission-v1"
                    | "resize"
                    | "terminal_subscribe"
                    | "send_input"
                    | "kill"
                    | "opencode_history"
            )
        {
            reply(
                &writer,
                state,
                json!({"op":"error","error_code":"op_not_implemented","error":"operation is outside stopped Go rollback qualification"}),
            )?;
            continue;
        }
        if op == "owner_idle_restart" && caps.contains(&crate::bootstrap::UNATTENDED) {
            let requested = std::path::Path::new(field(&request, "state_dir"));
            if Some(requested) != state.root.parent() || !request["commit"].is_boolean() {
                reply(
                    &writer,
                    state,
                    json!({"op":"error","error":"idle restart requires the bound supervisor state directory and commit flag"}),
                )?;
                continue;
            }
            if request["lock_identity"] != json!(state.lock_identity) {
                reply(
                    &writer,
                    state,
                    json!({"op":op,"result":"deferred","reason":"configured lock is not the running supervisor lock"}),
                )?;
                continue;
            }
            let _drained = state.transactions.write().unwrap();
            let _reserve = state.launch_gate.lock().unwrap();
            if let Err(reason) = state.verify_idle() {
                reply(
                    &writer,
                    state,
                    json!({"op":op,"result":"deferred","reason":reason.to_string()}),
                )?;
                continue;
            }
            let commit = request["commit"] == true;
            reply(
                &writer,
                state,
                json!({"op":op,"result":if commit {"stopping"} else {"ready"}}),
            )?;
            if commit {
                crate::upgrade::release_pin();
                std::process::exit(0);
            }
            continue;
        }
        if op == "owner_daemon_restart" {
            let requested = std::path::Path::new(field(&request, "state_dir"));
            if !caps.contains(&crate::bootstrap::RESTART) || Some(requested) != state.root.parent()
            {
                reply(
                    &writer,
                    state,
                    json!({"op":"error","error":"restart requires the bound supervisor state directory"}),
                )?;
                continue;
            }
            let _drained = state.transactions.write().unwrap();
            reply(&writer, state, json!({"op":"ok"}))?;
            crate::upgrade::release_pin();
            std::process::exit(0);
        }
        if op == "owner_live_switch" && caps.contains(&crate::bootstrap::LIVE_SWITCH) {
            let response = handle_live_switch(&stream, state, &request, &mut held_prepare);
            let retiring = response
                .as_ref()
                .is_ok_and(|msg| field(msg, "result") == "retiring");
            let message = response.unwrap_or_else(
                |err| json!({"op": "error", "error": format!("owner_live_switch: {err}")}),
            );
            reply(&writer, state, message)?;
            if retiring {
                crate::upgrade::release_pin();
                std::process::exit(0);
            }
            continue;
        }
        if op == "owner_live_switch_ready" && caps.contains(&crate::bootstrap::LIVE_SWITCH) {
            let message = handle_live_switch_ready(state, &request).unwrap_or_else(
                |err| json!({"op": "error", "error": format!("owner_live_switch_ready: {err}")}),
            );
            reply(&writer, state, message)?;
            continue;
        }
        // Attach can stay open for hours. Count it under the transaction lock before
        // releasing that lock so prepare/commit cannot race an attachment admission.
        let mut _attach_guard = None;
        let _transaction = if op == "attach" {
            let guard = state.transactions.read().unwrap();
            if state.live_switch.lock().unwrap().is_some() {
                drop(guard);
                reply(
                    &writer,
                    state,
                    json!({"op": "error", "error": "attach: supervisor is quiesced for live upgrade"}),
                )?;
                continue;
            }
            _attach_guard = Some(AttachmentGuard::enter(&state.attachments));
            None
        } else {
            let guard = state.transactions.read().unwrap();
            if !matches!(op, "list" | "subscribe") && state.live_switch.lock().unwrap().is_some() {
                drop(guard);
                reply(
                    &writer,
                    state,
                    json!({"op": "error", "error": format!("{op}: supervisor is quiesced for live upgrade")}),
                )?;
                continue;
            }
            Some(guard)
        };
        let result = match op {
            "context_guard_get" | "context_guard_set" => reply(&writer,state,state.context_guard.request(&request,caps.contains(&context_guard::CAPABILITY))),
            "native_relogin" if caps.contains(&crate::refresh::CAP) => maintenance::manual(state, &request)
                .and_then(|value| reply(&writer, state, value)),
            "list" => reply(
                &writer,
                state,
                json!({"op": "list", "sessions": state.rows()}),
            ),
            "subscribe" => {
                if subscribed.is_none() {
                    let (sink, events) = mpsc::sync_channel(64);
                    let subscriber = Arc::new(Subscriber {
                        conn: stream.try_clone()?,
                        events: sink,
                    });
                    {
                        let mut subscribers = state.subscribers.lock().unwrap();
                        subscribers.retain(|sink| sink.strong_count() != 0);
                        subscribers.push(Arc::downgrade(&subscriber));
                    }
                    let destination = writer.clone();
                    subscribed = Some(subscriber);
                    thread::spawn(move || {
                        for event in events {
                            let mut conn = destination.lock().unwrap();
                            if runtime::write_control(&mut *conn, &event).is_err() {
                                let _ = conn.shutdown(Shutdown::Both);
                                break;
                            }
                        }
                    });
                }
                reply(&writer, state, json!({"op": "ok"}))
            }
            "schedule_catalog" => {
                let message = if caps.contains(&crate::schedule::catalog::CAP) {
                    crate::schedule::catalog::serve(state.root.parent().ok_or_else(|| io::Error::other("missing owner state root"))?, &request)
                        .unwrap_or_else(|error| json!({"op":"error","error_code":"invalid_field","error":error.to_string()}))
                } else {
                    json!({"op":"error","error_code":"capability_refused","error":"schedule catalog requires the owner catalog capability"})
                };
                reply(&writer, state, message)
            }
            "schedule_templates" => {
                let root = state.root.parent().ok_or_else(|| io::Error::other("missing owner state root"))?;
                if request["stream"] == true && caps.contains(&crate::schedule::catalog::CAP) {
                    match crate::schedule::catalog::templates(root) {
                        Ok(templates) => crate::schedule::catalog::stream_templates(
                            &mut *writer.lock().unwrap(), &state.endpoint, &templates)?,
                        Err(error) => reply(&writer, state, json!({"op":"error","error_code":"invalid_field","error":error.to_string()}))?,
                    }
                    continue;
                }
                let message = if caps.contains(&crate::schedule::catalog::CAP) {
                    crate::schedule::catalog::serve_templates(root)
                    .unwrap_or_else(|error| json!({"op":"error","error_code":"invalid_field","error":error.to_string()}))
                } else {
                    json!({"op":"error","error_code":"capability_refused","error":"schedule catalog requires the owner catalog capability"})
                };
                reply(&writer, state, message)
            }
            "schedule_catalog_change" => {
                let message = if caps.contains(&crate::schedule::catalog::CONTROL) {
                    crate::schedule::catalog::change(
                        state.root.parent().ok_or_else(|| io::Error::other("missing owner state root"))?,
                        &request,
                        |spec| scheduling::activation_readiness(state, spec),
                        |path| scheduling::conflict(state, path, true),
                    )
                        .unwrap_or_else(|error| json!({"op":"error","error_code":"invalid_field","error":error.to_string()}))
                } else {
                    json!({"op":"error","error_code":"capability_refused","error":"schedule change requires the owner control capability"})
                };
                reply(&writer, state, message)
            }
            "schedule_template_change" => {
                let message = if caps.contains(&crate::schedule::catalog::CONTROL) {
                    crate::schedule::catalog::change_template(
                        state.root.parent().ok_or_else(|| io::Error::other("missing owner state root"))?,
                        &request,
                        &state.endpoint,
                    )
                    .unwrap_or_else(|error| json!({"op":"error","error_code":"invalid_field","error":error.to_string()}))
                } else {
                    json!({"op":"error","error_code":"capability_refused","error":"schedule change requires the owner control capability"})
                };
                reply(&writer, state, message)
            }

            crate::schedule::catalog::MANUAL_OP | "schedule_tick" | "schedule_run" | "schedule_workspace_check" | "schedule_route_check" | "schedule_native_status" => {
                let message = match scheduling::handle(state, &request, &caps) {
                    Ok(message) => message,
                    Err(e) => json!({"op":"error","error_code":"invalid_field","error":e.to_string()}),
                };
                reply(&writer, state, message)
            }
            ipc::guarded::LAUNCH | ipc::guarded::STATUS => {
                guarded::handle(state, &stream, &request, &caps)
                    .map_err(|_| io::Error::other("guarded launch could not be verified"))
                    .and_then(|v| reply(&writer, state, v))
            }
            "owner_launch" | "owner_launch_status" => {
                reliable::handle(state, &request, &caps, &stream)
                    .and_then(|v| reply(&writer, state, v))
            }
            "launch" => {
                let source=field(&request["launch"]["options"],"resume_from");
                let message = match state.reserve(&request,&caps,None,None) {
                    Err(e) => {
                        log_resume_refusal(source, &e);
                        reliable::launch_error(source, &caps, &e)
                    }
                    Ok(s) => match state.start(&s) {
                        Ok(view) => json!({"op":"launch","session":view}),
                        Err(e) => {
                            if !source.is_empty() {
                                eprintln!("{}",resume_event(source,"",&s.id,"pending","outcome_unknown"));
                            }
                            json!({"op":"error","error_code":"outcome_unknown","error":e.to_string()})
                        }
                    },
                };
                reply(&writer, state, message)
            }
            "rename" | "set_tag" => (|| {
                let key = if op == "rename" { "name" } else { "tag" };
                let value = match request.get(key) {
                    None | Some(Value::Null) => "",
                    Some(Value::String(s)) => s,
                    _ => return Err(io::Error::other("invalid session label type")),
                };
                if let Some(store) = &state.stopped_go
                    && field(&request, "session_id").split_once('/').is_some_and(|(_, id)| store.contains(id))
                {
                    let mut value = session::sanitize_name(value);
                    if key == "tag" {
                        value = value.trim().to_owned();
                    }
                    if let Some(row) = store.set_label(&state.endpoint, field(&request, "session_id"), key, value)? {
                        state.publish_row(row);
                    }
                } else {
                    let session = state.session(&request)?;
                    if session.set_label(key, value)? {
                        state.publish(&session);
                    }
                }
                reply(
                    &writer,
                    state,
                    json!({"op":"ok","session_id":request["session_id"]}),
                )
            })(),
            "recovery_dismiss" if caps.contains(&session::recovery::CAP) && state.stopped_go.is_none() => {
                let message=state.dismiss(&request).unwrap_or_else(|err|json!({"op":"error","error_code":"invalid_field","error":err.to_string()}));
                reply(&writer,state,message)
            }
            "delete" => removal::delete(state, &request).and_then(|()| {
                if let Some((_, local)) = field(&request, "session_id").split_once('/')
                    && let Some(journal) = &state.pilot_journal
                {
                    journal.deleted(local);
                }
                reply(
                    &writer,
                    state,
                    json!({"op":"ok","session_id":request["session_id"]}),
                )
            }),
            "kill" => state.session(&request).and_then(|session| {
                let stop = if request["stop_reason"] == "upgrade" {
                    let id = field(&request, "carry_id");
                    if !caps.contains(&session::recovery::CAP) || !runtime::valid_id(id) {
                        return Err(io::Error::other("upgrade stop requires a carry ID"));
                    }
                    session.stop(Some(id))
                } else {
                    session.kill()
                };
                if let Err(err) = stop {
                    return if session.is_shared_hermes() {
                        reply(&writer,state,json!({"op":"error","error_code":"outcome_unknown","error":err.to_string()}))
                    } else {
                        Err(err)
                    };
                }
                // A signal acknowledgement can precede the exit report and release of the writer.
                if let Err(err) = session.wait_verified_exit() {
                    return reply(&writer,state,json!({"op":"error","error_code":"outcome_unknown","error":err.to_string()}));
                }
                if session.reconcile() {
                    state.publish(&session);
                }
                reply(
                    &writer,
                    state,
                    json!({"op": "ok", "session_id": request["session_id"]}),
                )
            }),
            "manager_runtime" | "manager_input_status" | "manager_resolve_call"
                if caps.contains(&"manager-provenance") => state.session(&request).and_then(|session| {
                    let result = (|| {
                        if op == "manager_runtime" && caps.contains(&crate::discord::INBOX_V4) {
                            session.require_discord_inbox()?;
                        }
                        if op == "manager_runtime" && session.dispatcher_runtime_has_draft(&request)? {
                            return Ok(json!({"op":"error","error_code":manager_terminal::CODE,"error":manager_terminal::UNRESOLVED}));
                        }
                        session.manager_operation(&request)
                    })();
                    let body = match result {
                        Err(error) if op == "manager_runtime" && error.kind() == io::ErrorKind::Unsupported =>
                            json!({"op":"error","error_code":"capability_refused","error":crate::discord::SHIM_UPGRADE}),
                        Err(error) if op == "manager_runtime" && matches!(error.kind(),io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) =>
                            json!({"op":"error","error_code":"temporarily_unavailable","error":"manager runtime snapshot is busy"}),
                        result => result?,
                    };
                    reply(&writer,state,body)
                }),
            "manager_worker_read" if caps.contains(&crate::discord::enrolled_worker::CAP) =>
                state.session(&request).and_then(|manager| {
                    let call=&request["manager_worker_read"];
                    let context=manager.enrolled_tool_context(&request,call,"swarm_read")?;
                    let args=&call["arguments"];
                    let target=state.session(&json!({"session_id":args["session"]}))?;
                    let result=target.enrolled_worker_result(&context,args)?;
                    reply(&writer,state,json!({"op":"manager_worker_read","session_id":request["session_id"],
                        "worker_result":result}))
                }),
            "manager_worker_reply_evidence" if caps.contains(&crate::discord::enrolled_worker::CAP) =>
                state.session(&request).and_then(|manager| {
                    let proof = manager.enrolled_reply_evidence(state, &request)?;
                    reply(&writer, state, json!({"op":"manager_worker_reply_evidence",
                        "session_id":request["session_id"],"worker_reply_evidence":proof}))
                }),
            "manager_worker_send" if caps.contains(&crate::discord::enrolled_worker::CAP) =>
                state.session(&request).and_then(|manager| {
                    let action=&request["manager_worker_send"];
                    let grant=manager.enrolled_worker_send_context(&request)?;
                    let target=state.session(&json!({"session_id":action["arguments"]["session"]}))?;
                    let result=target.enrolled_worker_send(state,&grant,action,request["submit"]==true)?;
                    reply(&writer,state,json!({"op":"manager_worker_send","session_id":request["session_id"],
                        "operation_id":action["operation_id"],"worker_send":result}))
                }),
            "manager_worker_action" if caps.contains(&crate::discord::enrolled_worker::CAP) =>
                state.session(&request).and_then(|session| {
                    let (launch, association) = session.enrolled_worker_action(&request)?;
                    let operation = field(&request,"operation_id");
                    let body = reliable::handle_structured(state,&json!({
                        "op":"owner_launch","operation_id":operation,"launch":launch
                    }),association,&|| session.enrolled_worker_action(&request).map(drop))?;
                    reply(&writer,state,body)
                }),
            "manager_retire" | "manager_retire_status" if caps.contains(&"manager-retire") =>
                (|| {
                    let replacement = &request["manager_retire_request"]["replacement"];
                    for (cause, cap, name) in [
                        (manager::QUOTA_REPLACEMENT, manager::QUOTA_RETIRE_CAP, "quota"),
                        (manager::STEERED_REPLACEMENT, manager::STEERED_RETIRE_CAP, "steered"),
                        (manager::EXITED_REPLACEMENT, manager::EXITED_RETIRE_CAP, "exited"),
                    ] {
                        if replacement == cause && !caps.contains(&cap) {
                            return Err(io::Error::other(format!("{name} retirement capability was not negotiated")));
                        }
                    }
                    let session = match state.session(&request) {
                        Ok(session) => session,
                        Err(error) => {
                            // A deleted dispatcher answers from the witness its deletion left.
                            let deleted = match field(&request, "session_id").split_once('/') {
                                Some((endpoint, local)) if endpoint == state.endpoint && runtime::valid_id(local) => {
                                    let _deletion = state.deletion_gate.lock().unwrap();
                                    session::retire_deleted(&state.root, local, &request)?
                                }
                                _ => None,
                            };
                            return match deleted {
                                Some(body) => reply(&writer, state, body),
                                None => Err(error),
                            };
                        }
                    };
                    let body = match session.manager_retire(&request) {
                        Err(error) if error.to_string() == manager_terminal::UNRESOLVED =>
                            json!({"op":"error","error_code":manager_terminal::CODE,"error":"unsent terminal draft prevents dispatcher replacement"}),
                        result => result?,
                    };
                    reply(&writer,state,body)
                })(),
            "worker_mail" if caps.contains(&crate::teammate::MAIL_CAP) => mail::request(state,&request).and_then(|body| reply(&writer,state,body)),
            "late_worker_mail" | "late_mail_target" if caps.contains(&late_mail_peer::CAP) => late_mail::request(state, &request, &stream).and_then(|body| reply(&writer, state, body)),
            "claude_batch_takeover" if caps.contains(&"claude-batch-takeover-v1") => {
                claude_takeover::acquire(state,&request).and_then(|results|{
                    reply(&writer,state,json!({"op":"claude_batch_takeover","results":results}))
                })
            },
            "native_requests" if caps.contains(&"native-requests-v1") => state.session(&request).and_then(|session| {
                let body = &request["native_requests"];
                let id = field(&request,"session_id");
                if body["session"] != id
                    || !["request_id","native_session_id"].into_iter().all(|key|body[key].is_null() || body[key].is_string())
                    || field(body,"request_id").is_empty() != field(body,"native_session_id").is_empty()
                {
                    return Err(io::Error::other("invalid native request read"));
                }
                let response = match session.native_requests(id, body) {
                    Ok(result) => json!({"op":"native_requests","session_id":id,"native_requests_result":result}),
                    Err(error) if error.kind() == io::ErrorKind::Unsupported =>
                        json!({"op":"error","error_code":"op_not_implemented","error":error.to_string()}),
                    Err(error) => json!({"op":"error","error_code":"unavailable","error":error.to_string()}),
                };
                reply(&writer, state, response)
            }),
            "interaction_history" if caps.contains(&"journal") => state.session(&request).and_then(|session| {
                let history = &request["history"];
                let limit = history["limit"].as_u64().filter(|limit| *limit > 0)
                    .ok_or_else(||io::Error::other("history requires a positive page size"))?;
                let before = field(history,"before_item");
                if history["session"] != request["session_id"] || history["native"] == true
                    || !history["worker"].is_null() || !field(history,"native_cursor").is_empty()
                    || (!history["before_item"].is_null() && !history["before_item"].is_string())
                    || before.len() > 128
                {
                    return Err(io::Error::other("invalid interaction history request"));
                }
                state.pilot_refresh(&session);
                let (result,floor)=state.journal()?.history(&session.id,before,limit)?;
                reply(&writer,state,json!({"op":"interaction_history","session_id":request["session_id"],"journal":result,"history_floor":floor}))
            }),
            "journal_subscribe_from" if caps.contains(&"journal") && caps.contains(&"journal-subscribe-from") => {
                let rows:Vec<_>=state.sessions.read().unwrap().values().cloned().collect();
                for session in rows{state.pilot_refresh(&session)}
                let from=request["cursor"].as_u64().unwrap_or_default();
                let bytes=request["journal_max_bytes"].as_u64().unwrap_or_default();
                return state.journal()?.stream(stream,&state.endpoint,from,bytes);
            },
            "opencode_history" if caps.contains(&"opencode-history-v1") => (|| {
                let limit = request["limit"].as_u64().unwrap_or(50);
                let before = field(&request, "before");
                let page = if let Some(owner) = state.live_go(&request) {
                    owner.opencode_history(limit, before)?
                } else {
                    state.session(&request)?.opencode_history(limit, before)?
                };
                reply(&writer,state,json!({"op":"opencode_history","session_id":request["session_id"],"history_result":page}))
            })(),
            "native_decide" if caps.contains(&"native-requests-v1") => state.session(&request).and_then(|session| {
                let id = field(&request,"session_id");
                let operation = field(&request,"operation_id");
                let body = &request["native_decision"];
                if request["body_version"] != 1 || !body.is_object() {
                    return Err(io::Error::other("invalid native decision envelope"));
                }
                let result = session.opencode_action(id,operation,"decision",body,state)?;
                reply(&writer,state,json!({"op":"native_decide","session_id":id,"operation_id":operation,"native_decision_receipt":result}))
            }),
            "native_decision_status" if caps.contains(&"native-requests-v1") => state.session(&request).and_then(|session| {
                let id = field(&request,"session_id");
                let operation = field(&request,"operation_id");
                let result = session.opencode_operation_status(id,operation,"decision",&state.root)?
                    .ok_or_else(||io::Error::other("native decision operation is unknown"))?;
                reply(&writer,state,json!({"op":"native_decision_status","session_id":id,"operation_id":operation,"native_decision_receipt":result}))
            }),
            "semantic_target" if caps.contains(&"semantic-target") => state.session(&request).and_then(|session| {
                if caps.contains(&crate::discord::INBOX_V4) {
                    session.require_discord_inbox()?;
                }
                let instance = session.semantic_target()?;
                reply(&writer,state,json!({"op":"semantic_target","session_id":request["session_id"],"semantic_target_instance":instance}))
            }),
            "semantic_status" if caps.contains(&"semantic-send") => state.session(&request).and_then(|session| {
                let operation = field(&request,"operation_id");
                let receipt = session.semantic_status(operation,field(&request,"session_id"),&state.root)?.unwrap_or_else(|| json!({
                    "state":"unknown_operation", "session":request["session_id"],"operation_id":operation,
                }));
                reply(&writer,state,json!({"op":"semantic_status","operation_id":operation,"semantic_receipt":receipt}))
            }),
            "semantic_send" if caps.contains(&"semantic-send") => state.session(&request).and_then(|session| {
                let operation = field(&request,"operation_id");
                if session.requires_worker_origin_cap()
                    && !request["composer_send"]["origin"].is_null()
                    && !caps.contains(&"worker-discord-origin-v1") {
                    return reply(&writer,state,json!({"op":"error","operation_id":operation,"error_code":"capability_refused","error":"worker Discord origin was not negotiated"}));
                }
                if session.requires_worker_origin_cap()
                    && !field(&request["composer_send"]["origin"], "guild_id").is_empty()
                    && !caps.contains(&"worker-discord-guild-origin-v1") {
                    return reply(&writer,state,json!({"op":"error","operation_id":operation,"error_code":"capability_refused","error":"guild worker Discord origin was not negotiated"}));
                }
                if !request["composer_send"]["origin"].is_null() && !caps.contains(&"message-origin") {
                    return reply(&writer,state,json!({"op":"error","operation_id":operation,"error_code":"capability_refused","error":"message origin was not negotiated"}));
                }
                if !request["composer_send"]["manager_admission"].is_null()
                    && !(caps.contains(&"manager-provenance") && caps.contains(&"message-origin")) {
                    return reply(&writer,state,json!({"op":"error","error_code":"op_not_implemented","error":"requires manager provenance and message origin"}));
                }
                let body = &request["composer_send"];
                if caps.contains(&crate::discord::INBOX_V4) && !body["origin"].is_null() {
                    session.require_discord_inbox()?;
                }
                if session.is_discord_manager() && body["manager_admission"].is_null() {
                    let id = field(&request,"session_id");
                    let instance = field(body,"session_instance");
                    let text = field(body,"text");
                    if request["body_version"] == 1 && body["session"] == id
                        && !instance.is_empty() && !text.is_empty() && text.len() <= 4096 {
                        let digest = Sha256::digest(operation);
                        let _operation = state.operation_locks
                            [usize::from(digest[0]) % state.operation_locks.len()]
                            .lock().unwrap();
                        let current = session.semantic_target()?;
                        match crate::providers::codex_receipt::reject_unadmitted(
                            &state.root, operation, id, &current, body,
                        ) {
                            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                                return reply(&writer,state,json!({"op":"error","error_code":"stale_instance","error":error.to_string()}));
                            }
                            result => result?,
                        }

                        return reply(&writer,state,json!({"op":"error","error_code":"structured_unsupported","error":format!("composer_send: {DISPATCHER_INPUT_ROUTE}")}));
                    }
                }
                let receipt = match session.semantic_send(&request,field(&request,"session_id"),state) {
                    Ok(receipt) => receipt,
                    Err(err) if err.to_string() == manager_terminal::UNRESOLVED => {
                        return reply(&writer,state,json!({"op":"error","error_code":manager_terminal::CODE,"error":format!("composer_send: {}", manager_terminal::UNRESOLVED)}));
                    }
                    Err(err) if session.requires_worker_origin_cap() && err.kind() == io::ErrorKind::Interrupted => {
                        return reply(&writer,state,json!({"op":"error","operation_id":operation,"error_code":"outcome_unknown","error":"Current connector authorization is unconfirmed; inspect --status"}));
                    }
                    Err(err) => return Err(err),
                };
                let response = match field(&receipt,"state") {
                    "native_accepted" | "submitted" | "completed" | "failed" | "cancelled" | "declined" => json!({"op":"ok","operation_id":operation}),
                    "rejected" => json!({"op":"error","operation_id":operation,"error_code":"structured_unsupported","error":"Native provider rejected semantic input"}),
                    _ => json!({"op":"error","operation_id":operation,"error_code":"outcome_unknown","error":"Native semantic submission outcome is unknown; inspect --status"}),
                };
                reply(&writer,state,response)
            }),
            "terminal_subscribe" => (|| {
                peek_offer = None;
                let terminal = if let Some(owner) = state.live_go(&request) {
                    owner.snapshot()?
                } else {
                    let session = state.session(&request)?;
                    let route = field(&request,"permission_route");
                    let context = (session.is_scheduled_agy() && caps.contains(&"agy-permission-cli-v1")).then(|| runtime::terminal_peer(&stream,route,true).ok()).flatten();
                    let mut terminal = session.status_exchange(&json!({
                        "type":"snapshot_req","permission_snapshot":context.is_some(),
                    }))?;
                    terminal["session"] = json!(session.id);
                    if let Some(context) = context
                        && let Some(offer) = terminal["agy_permission"]["request"].as_str() {
                        peek_offer = Some((field(&request,"session_id").to_owned(),offer.to_owned(),context,route.to_owned()));
                    }
                    terminal
                };
                reply(&writer, state, json!({"op": "ok"}))?;
                reply(&writer,state,json!({"op":"terminal_snapshot","terminal":terminal}))
            })(),
            "agy_permission_peeked" if caps.contains(&"agy-permission-cli-v1") => (|| {
                let (session, offered, context, route) = peek_offer.take().ok_or_else(|| io::Error::other("no pending Antigravity peek proof"))?;
                if request["session_id"] != session || request["request"] != offered
                    || runtime::terminal_peer(&stream,&route,true)? != context
                {
                    return Err(io::Error::other("Antigravity peek proof does not match this foreground client"));
                }
                let result = state.session(&request)?.status_exchange(&json!({
                    "type":"agy_permission_peeked","request":offered,"context":context,
                }))?;
                if result["type"] != "ok" { return Err(io::Error::other("Antigravity permission display changed")); }
                // A subsequent foreground or pipe child must have a strictly newer birth stamp.
                let cutoff = runtime::birth_clock()?;
                let deadline = Instant::now() + Duration::from_millis(50);
                while runtime::birth_clock()? <= cutoff && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                reply(&writer,state,json!({"op":"ok"}))
            })(),
            "send_input" => state.session(&request).and_then(|session| {
                let data = &request["send_input"];
                if !data.is_object()
                    || !["key", "text"]
                        .into_iter()
                        .all(|key| data[key].is_null() || data[key].is_string())
                    || !(data["submit"].is_null() || data["submit"].is_boolean())
                {
                    return Err(io::Error::other("invalid send_input field type"));
                }
                let key = field(data, "key");
                let text = field(data, "text");
                let submit = key.is_empty() && data["submit"] == true;
                let (bytes, paste) = if key.is_empty() && !text.is_empty() && text.len() <= 4096 {
                    (text, true)
                } else if !key.is_empty() && text.is_empty() {
                    let bytes = match key {
                        "enter" => "\r",
                        "esc" => "\x1b",
                        "ctrl-c" => "\x03",
                        "tab" => "\t",
                        "up" => "\x1b[A",
                        "down" => "\x1b[B",
                        _ => return Err(io::Error::other("unknown key")),
                    };
                    (bytes, false)
                } else {
                    return Err(io::Error::other("need exactly one of text or key"));
                };
                if !session.is_live() {
                    return Err(io::Error::other(format!("session {:?} is not running", session.id)));
                }
                if paste && session.is_discord_manager() {
                    return Err(io::Error::other(DISPATCHER_INPUT_ROUTE));
                }
                let mut command = json!({"type":"input","data":bytes,"submit":submit,"paste":paste});
                if submit && session.is_scheduled_agy() && caps.contains(&"agy-permission-cli-v1") {
                    command["permission_contexts"] = json!(["tty","pipe"].iter().filter_map(|route| runtime::terminal_peer(&stream,route,false).ok()).collect::<Vec<_>>());
                }
                let result = session.status_exchange(&command)?;
                if field(&result, "type") != "ok" {
                    return Err(io::Error::other(field(&result, "error").to_owned()));
                }
                reply(
                    &writer,
                    state,
                    json!({"op": "ok", "session_id": request["session_id"]}),
                )
            }),
            "attach" => (|| {
                let owner = state.live_go(&request);
                let shim = if let Some(owner) = &owner {
                    owner.dial()?
                } else {
                    state.session(&request)?.dial_started()?
                };
                attachment(&mut stream, &writer, state, &request, shim, owner.as_deref(), owner.is_none() && caps.contains(&"agy-permission-v1"))
            })(),
            "resize" => Ok(()),
            _ => Err(io::Error::other(format!("unknown op {op:?}"))),
        };
        if let Err(err) = result {
            let message = if err.to_string() == "invalid session id" || op.is_empty() {
                err.to_string()
            } else {
                format!("{op}: {err}")
            };
            reply(&writer, state, json!({"op": "error", "error": message}))?;
        }
    }
}

struct Close(UnixStream);

impl Drop for Close {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

struct Subscriber {
    conn: UnixStream,
    events: SyncSender<Value>,
}

fn read_attach_snapshot(shim: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut reader = DeadlineReader(shim, Instant::now() + IO_TIMEOUT);
    let info = runtime::read_control(&mut reader)?;
    let length = info["snapshot_len"]
        .as_u64()
        .filter(|n| *n <= 32 * 1024 * 1024)
        .ok_or_else(|| io::Error::other("invalid shim snapshot length"))? as usize;
    if field(&info, "type") != "snapshot_info" {
        return Err(io::Error::other("expected shim snapshot envelope"));
    }
    let mut snapshot = Vec::with_capacity(length);
    while snapshot.len() < length {
        let (tag, bytes) = wire::read_frame(&mut reader)?;
        if tag != SNAPSHOT || bytes.is_empty() || bytes.len() > length - snapshot.len() {
            return Err(io::Error::other("invalid shim snapshot chunk"));
        }
        snapshot.extend(bytes);
    }
    Ok(snapshot)
}

fn with_live_lease<T>(
    lease: Option<&stopped_go::live::Lease<'_>>,
    send: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    match lease {
        Some(lease) => lease.current(send),
        None => send(),
    }
}

fn attachment(
    client: &mut UnixStream,
    writer: &Writer,
    state: &State,
    request: &Value,
    mut shim: UnixStream,
    owner: Option<&stopped_go::live::Owner>,
    agy_permission: bool,
) -> io::Result<()> {
    let generation = state.generation.fetch_add(1, Ordering::Relaxed);
    let lease = owner
        .map(|owner| owner.begin(generation, &shim, client))
        .transpose()?;
    let snapshot = with_live_lease(lease.as_ref(), || {
        let mut request = json!({"type":"attach"});
        if agy_permission {
            request["agy_permission"] = json!(true);
        }
        runtime::write_control(&mut shim, &request)?;
        read_attach_snapshot(&mut shim)
    })?;
    let id = field(request, "session_id");
    {
        let mut destination = writer.lock().unwrap();
        runtime::write_control(
            &mut *destination,
            &json!({
                "op": "lease", "endpoint_id": state.endpoint, "session_id": id,
                "generation": generation, "snapshot_len": snapshot.len(),
            }),
        )?;
        for chunk in snapshot.chunks(64 * 1024) {
            wire::write_frame(&mut *destination, SNAPSHOT, chunk)?;
        }
    }
    shim.set_read_timeout(None)?;
    let mut source = shim.try_clone()?;
    let pump_writer = writer.clone();
    let closing = Arc::new(AtomicBool::new(false));
    let pump_closing = closing.clone();
    let endpoint = state.endpoint.clone();
    let session = id.to_owned();
    let pump = thread::spawn(move || {
        while let Ok((tag, bytes)) = wire::read_frame(&mut source) {
            let result = if tag == DATA_OUT {
                wire::write_frame(&mut *pump_writer.lock().unwrap(), DATA_OUT, &bytes)
            } else if agy_permission
                && tag == wire::CONTROL
                && let Ok(mut message) = serde_json::from_slice::<Value>(&bytes)
                && message["op"] == "agy_permission"
            {
                message["endpoint_id"] = json!(endpoint);
                message["session_id"] = json!(session);
                message["generation"] = json!(generation);
                runtime::write_control(&mut *pump_writer.lock().unwrap(), &message)
            } else {
                break;
            };
            if result.is_err() {
                break;
            }
        }
        if !pump_closing.load(Ordering::Acquire) {
            let _ = pump_writer.lock().unwrap().shutdown(Shutdown::Read);
        }
    });
    let read_only = owner.is_some_and(stopped_go::live::Owner::read_only);
    let handoff = (|| {
        loop {
            let (tag, bytes) = wire::read_frame(client)?;
            if tag == DATA_IN {
                if read_only {
                    continue;
                }
                with_live_lease(lease.as_ref(), || {
                    wire::write_frame(&mut shim, DATA_IN, &bytes)
                })?;
            } else if tag == wire::CONTROL {
                let control: Value = serde_json::from_slice(&bytes)?;
                if control["endpoint_id"] != state.endpoint
                    || control["session_id"] != id
                    || control["generation"] != generation
                {
                    continue;
                }
                match field(&control, "op") {
                    "resize" if !read_only => with_live_lease(lease.as_ref(), || {
                        runtime::write_control(
                            &mut shim,
                            &json!({
                                "type": "resize", "cols": control["cols"], "rows": control["rows"]
                            }),
                        )
                    })?,
                    op @ ("agy_permission_displayed" | "agy_permission_reply")
                        if agy_permission =>
                    {
                        runtime::write_control(
                            &mut shim,
                            &json!({
                                "type":op,"request":control["request"],
                                "display":control["display"],"choice":control["choice"],
                            }),
                        )?;
                    }
                    "detach" => break,
                    _ => {}
                }
            }
        }
        Ok::<(), io::Error>(())
    })();
    closing.store(true, Ordering::Release);
    let _ = shim.shutdown(Shutdown::Both);
    let _ = pump.join();
    reply(
        writer,
        state,
        json!({"op": "detach", "session_id": id, "generation": generation}),
    )?;
    match handoff {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
        outcome => outcome,
    }
}

fn handle_live_switch(
    stream: &UnixStream,
    state: &Arc<State>,
    request: &Value,
    held_prepare: &mut Option<PrepareGuard>,
) -> io::Result<Value> {
    if state.stopped_go.is_some() {
        return Err(io::Error::other(
            "live switch is unavailable during Go cutover",
        ));
    }
    let install = crate::upgrade::verified_install()
        .ok_or_else(|| io::Error::other("live switch requires a verified managed installation"))?;
    let phase = field(request, "phase");
    let tx_id = field(request, "tx_id");
    let requested = std::path::Path::new(field(request, "state_dir"));
    let route = field(request, "route");
    let target = field(request, "target");
    if !runtime::valid_id(tx_id) || Some(requested) != state.root.parent() {
        return Err(io::Error::other(
            "live switch requires valid tx_id and bound state directory",
        ));
    }
    if request["lock_identity"] != json!(state.lock_identity)
        || request["socket_identity"] != json!(state.socket_identity)
    {
        return Err(io::Error::other(
            "live switch lock or socket identity does not match running supervisor",
        ));
    }
    let peer_pid = runtime::peer_pid(stream)?;
    let peer_birth = runtime::birth(peer_pid)?;
    if request["controller_pid"].as_u64() != Some(u64::from(peer_pid))
        || request["controller_birth"].as_u64() != Some(peer_birth)
    {
        return Err(io::Error::other("live switch peer identity mismatch"));
    }
    if field(request, "source") != install.slot {
        return Err(io::Error::other("live switch source slot mismatch"));
    }
    let current_route = fs::read_link(install.root.join("current"))?;
    if current_route != std::path::Path::new(route) {
        return Err(io::Error::other("live switch route changed"));
    }
    let journal = crate::upgrade::live_journal::load(&install.root)?
        .ok_or_else(|| io::Error::other("missing corroborating live-switch journal"))?;
    let own_pid = std::process::id();
    let own_birth = runtime::birth(own_pid)?;
    let expected_journal_phase = match phase {
        "prepare" => "prepared",
        "commit" => "quiesced",
        _ => return Err(io::Error::other("unknown live switch phase")),
    };
    if journal.tx_id != tx_id
        || journal.phase != expected_journal_phase
        || journal.source != install.slot
        || journal.target != target
        || journal.old_route != route
        || journal.endpoint != state.endpoint
        || std::path::Path::new(&journal.state_root) != requested
        || journal.daemon_pid != own_pid
        || journal.daemon_birth != own_birth
    {
        return Err(io::Error::other(
            "corroborating live-switch journal does not match request",
        ));
    }
    let _drained = state.transactions.write().unwrap();
    let _delete = state.deletion_gate.lock().unwrap();
    let _launch = state.launch_gate.lock().unwrap();
    let maint = state.maintenance_gate.lock().unwrap();
    let defer = |reason: String| {
        Ok(json!({
            "op": "owner_live_switch",
            "result": "deferred",
            "tx_id": tx_id,
            "reason": reason,
        }))
    };
    if state.attachments.load(Ordering::Acquire) > 0 {
        return defer("an attached client is open".into());
    }
    if !maint.is_empty() {
        return defer("provider maintenance is in progress".into());
    }
    let snapshot =
        || -> io::Result<Result<Vec<crate::upgrade::live_journal::ExpectedSession>, String>> {
            let mut live = Vec::new();
            for session in state.sessions.read().unwrap().values() {
                match session.live_switch_snapshot()? {
                    session::LiveSessionState::Inactive => {}
                    session::LiveSessionState::Starting => {
                        return Ok(Err(format!("session {} is still starting", session.id)));
                    }
                    session::LiveSessionState::Blocked(reason) => return Ok(Err(reason)),
                    session::LiveSessionState::Live(entry) => live.push(entry),
                }
            }
            Ok(Ok(live))
        };
    if phase == "prepare" {
        let mut active = state.live_switch.lock().unwrap();
        if active.is_some() || held_prepare.is_some() {
            return defer("another live switch prepare is already active".into());
        }
        let sessions = match snapshot()? {
            Ok(sessions) => sessions,
            Err(reason) => return defer(reason),
        };
        *active = Some(LiveSwitchLock {
            tx_id: tx_id.to_owned(),
            controller_pid: peer_pid,
            controller_birth: peer_birth,
            route: route.to_owned(),
            target: target.to_owned(),
        });
        *held_prepare = Some(PrepareGuard {
            state: Arc::clone(state),
            tx_id: tx_id.to_owned(),
        });
        return Ok(json!({
            "op": "owner_live_switch",
            "result": "prepared",
            "tx_id": tx_id,
            "sessions": sessions,
        }));
    }
    // Commit phase: must belong to this exact connection and prepared transaction.
    let active = state.live_switch.lock().unwrap();
    let matches_prepare = held_prepare
        .as_ref()
        .is_some_and(|guard| guard.tx_id == tx_id)
        && active.as_ref().is_some_and(|lock| {
            lock.tx_id == tx_id
                && lock.controller_pid == peer_pid
                && lock.controller_birth == peer_birth
                && lock.route == route
                && lock.target == target
        });
    if !matches_prepare {
        return Err(io::Error::other(
            "commit requires the same prepared controller connection",
        ));
    }
    let sessions = match snapshot()? {
        Ok(sessions) => sessions,
        Err(reason) => return defer(reason),
    };
    let live_ids: std::collections::BTreeSet<&str> =
        sessions.iter().map(|entry| entry.id.as_str()).collect();
    let expected_ids: std::collections::BTreeSet<&str> = journal
        .sessions
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    if live_ids.iter().any(|id| !expected_ids.contains(id)) {
        return defer("membership changed between prepare and commit".into());
    }
    let mut exited = Vec::new();
    let all = state.sessions.read().unwrap();
    for expected in &journal.sessions {
        if !live_ids.contains(expected.id.as_str()) {
            let verified = all
                .get(&expected.id)
                .is_some_and(|session| session.has_verified_exit());
            if !verified {
                return defer(format!(
                    "session {} disappeared without a verified exit receipt",
                    expected.id
                ));
            }
            exited.push(expected.id.clone());
        }
    }
    Ok(json!({
        "op": "owner_live_switch",
        "result": "retiring",
        "tx_id": tx_id,
        "sessions": sessions,
        "exited": exited,
    }))
}

fn handle_live_switch_ready(state: &State, request: &Value) -> io::Result<Value> {
    let install = crate::upgrade::verified_install().ok_or_else(|| {
        io::Error::other("live-switch readiness requires a verified managed installation")
    })?;
    let ready = state
        .adopted_ready
        .as_ref()
        .ok_or_else(|| io::Error::other("supervisor did not start in live-switch adoption mode"))?;
    let tx_id = field(request, "tx_id");
    let target = field(request, "target");
    let requested = std::path::Path::new(field(request, "state_dir"));
    if tx_id != ready.tx_id
        || target != ready.slot
        || ready.slot != install.slot
        || Some(requested) != state.root.parent()
    {
        return Err(io::Error::other("live-switch readiness identity mismatch"));
    }
    if !ready.receipt_listener_ready {
        return Err(io::Error::other(
            "adopted supervisor schedule receipt listener is unavailable",
        ));
    }
    Ok(json!({
        "op": "owner_live_switch_ready",
        "result": "ready",
        "tx_id": ready.tx_id,
        "slot": ready.slot,
        "lock_identity": state.lock_identity,
        "socket_identity": state.socket_identity,
        "adopted": ready.adopted,
        "exited": ready.exited,
    }))
}

#[cfg(test)]
mod manager_reservation_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn resume_events_include_only_validated_identifiers_and_safe_reasons() {
        let id = "123456789abcdef012345678";
        let op = ipc::spawn::new_id().unwrap();
        let source = format!("ep-abcd1234/{id}");
        let line = resume_event(&source, &op, id, "applied", "native_ready");
        assert!(line.contains(&source) && line.contains(&op) && line.contains("boot="));
        assert!(
            time::OffsetDateTime::parse(
                line.split_whitespace().next().unwrap(),
                &time::format_description::well_known::Rfc3339
            )
            .is_ok()
        );
        let secret = "credential\ndaemon: forged";
        let error = ipc::resume::repair("history_unavailable", secret);
        let line = resume_event(
            secret,
            secret,
            secret,
            "refused",
            ipc::resume::reason(&error),
        );
        assert!(
            line.contains("history_unavailable")
                && !line.contains("credential")
                && !line.contains('\n')
        );
    }

    pub(super) fn fixture(root: &std::path::Path, rows: BTreeMap<String, Arc<Session>>) -> State {
        State {
            late_route: Value::Null,
            lock_identity: [0, 0],
            socket_identity: [0, 0],
            context_guard: context_guard::Store::open(root),
            stopped_go: None,
            go_hermes: None,
            handoff_wake: mpsc::sync_channel(1).0,
            schedule_socket: None,
            pilot_journal: Some(pilot_journal::Journal::load(
                root,
                rows.values().map(|session| session.view("fixture")),
            )),
            root: root.to_owned(),
            endpoint: "fixture".into(),
            socket: root.join("socket"),
            sessions: RwLock::new(rows),
            subscribers: Mutex::new(Vec::new()),
            launch_gate: Mutex::new(None),
            maintenance_gate: Mutex::new(String::new()),
            operation_locks: std::array::from_fn(|_| Mutex::new(())),
            pending_resumes: Mutex::new(Vec::new()),
            transactions: RwLock::new(()),
            deletion_gate: Mutex::new(()),
            generation: AtomicU64::new(1),
            attachments: AtomicUsize::new(0),
            live_switch: Mutex::new(None),
            adopted_ready: None,
        }
    }

    #[test]
    fn same_manager_operation_recovers_pre_start_without_replaying_a_claimed_session() {
        let root = crate::test_temp::root().join(format!("mgr-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let home = root.join("home");
        let codex_home = home.join(".codex");
        runtime::private_dir(&codex_home).unwrap();
        runtime::write_json(
            &codex_home.join("auth.json"),
            &json!({"auth_mode":"chatgpt","tokens":{"account_id":"synthetic"}}),
        )
        .unwrap();
        let provider = root.join("codex");
        fs::write(&provider, b"#!/bin/sh\necho codex-cli 0.167.0\n").unwrap();
        fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
        let request = json!({"launch":{"agent":"codex","cwd":root,
            "env":[format!("PATH={}", root.display()),format!("HOME={}",home.display())]}});
        let scope = json!({"launch":{"manager":{"conversation_id":"conversation"}},
            "launch_operation":"launch-original","request_hash":"original-hash"});
        let isolated = fixture(&root, BTreeMap::new());
        let mut wrong_account = request.clone();
        wrong_account["launch"]["env"]
            .as_array_mut()
            .unwrap()
            .push(json!("OPENAI_API_KEY=fixture-secret"));
        let err = isolated
            .reserve(&wrong_account, &[], Some(scope.clone()), None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("API-key account substitution"));
        assert!(!err.to_string().contains("fixture-secret"));
        let reserved = isolated
            .reserve(&request, &[], Some(scope.clone()), None)
            .unwrap();
        let id = reserved.id.clone();
        drop(isolated);
        drop(reserved);

        let recovered = || {
            fixture(
                &root,
                BTreeMap::from([(id.clone(), Arc::new(Session::load(root.join(&id)).unwrap()))]),
            )
        };
        let mut distinct = scope.clone();
        distinct["launch_operation"] = json!("another-operation");
        assert!(
            recovered()
                .reserve(&request, &[], Some(distinct), None)
                .is_err()
        );
        assert_eq!(
            recovered()
                .reserve(&request, &[], Some(scope.clone()), None)
                .unwrap()
                .id,
            id
        );

        let marker = root
            .join("manager-launches")
            .join(format!("{:x}.json", Sha256::digest(b"conversation")));
        fs::remove_file(marker).unwrap();
        assert_eq!(
            recovered()
                .reserve(&request, &[], Some(scope.clone()), None)
                .unwrap()
                .id,
            id
        );

        fs::write(root.join(&id).join("claimed"), b"").unwrap();
        assert!(
            recovered()
                .reserve(&request, &[], Some(scope), None)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }
}
