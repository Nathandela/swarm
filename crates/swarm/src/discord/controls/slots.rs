//! Two retained personal discussions. Only the parent consumes DM history.
use super::registration;
use crate::discord::{
    Config, Place,
    call_runtime::{self, VoiceControl, VoiceStart},
    config::{invalid, snowflake},
    dispatcher::Dispatcher,
    receipt::{Inbox, queue::Tickets},
    rest::Discord,
    team_thread,
};
use crate::{
    ipc::{
        field,
        guarded::{Guard, Outcome},
    },
    supervisor::runtime,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::SocketAddr,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const PROVIDERS: [&str; 2] = ["codex", "claude"];
const LEDGER: &str = "rust-text-v1.json";

pub(in crate::discord) fn slot(cfg: &Config) -> &str {
    cfg.0["discussion_slot"].as_str().unwrap_or("primary")
}

fn label(agent: &str) -> io::Result<&'static str> {
    match agent {
        "codex" => Ok("Discord voice · Codex"),
        "claude" => Ok("Discord voice · Claude"),
        _ => Err(invalid("unknown personal discussion")),
    }
}

pub(in crate::discord) fn directory(parent: &Path, agent: &str) -> io::Result<PathBuf> {
    let dir = parent.join(match agent {
        "codex" => "v-c",
        "claude" => "v-a",
        _ => return Err(invalid("unknown personal discussion")),
    });
    SocketAddr::from_pathname(dir.join("manager-v1/bridge.sock"))
        .map_err(|_| invalid("personal discussion socket path is too long"))?;
    Ok(dir)
}

pub(in crate::discord) fn provider(dir: &Path) -> Option<&'static str> {
    match dir.file_name()?.to_str()? {
        "v-c" => Some("codex"),
        "v-a" => Some("claude"),
        _ => None,
    }
}

// The internal selector is deliberately absent from Config::validate's on-disk allowlist.
pub(in crate::discord) fn select(cfg: &Config, agent: &str) -> io::Result<Config> {
    if !cfg.enabled()
        || cfg.text("mode") != "personal"
        || cfg.text("project_access") != "vm"
        || cfg.0["calls"]["mode"] != "personal-command"
        || !cfg.0["discussion_slot"].is_null()
        || !cfg.0["team_discussion"].is_null()
        || !cfg.0["team_discussions"].is_null()
            && cfg.0["team_discussions"]
                .as_array()
                .is_none_or(|routes| !routes.is_empty())
        || !cfg.0["supervisor"]["state_dir"].is_string()
        || !matches!(cfg.text("manager_cli"), "codex" | "claude")
    {
        return Err(invalid(
            "personal command voice requires an enrolled VM project",
        ));
    }
    let mut selected = cfg.clone();
    selected.0["name"] = json!(label(agent)?);
    selected.0["discussion_slot"] = json!(agent);
    selected.0["manager_cli"] = json!(agent);
    selected.0["manager_fallback"] = json!("");
    Ok(selected)
}

fn identity(cfg: &Config) -> Value {
    let mut identity = json!([
        cfg.text("installation_id"),
        cfg.text("application_id"),
        cfg.text("owner_id"),
        cfg.text("dm_channel_id"),
        cfg.text("daemon_socket")
    ]);
    if let Some(agent) = cfg.0["discussion_slot"].as_str() {
        identity
            .as_array_mut()
            .unwrap()
            .extend([json!("personal-command"), json!(agent)]);
    }
    identity
}

pub(in crate::discord) fn discussion(cfg: &Config) -> io::Result<String> {
    let coordinate = if let Some(agent) = cfg.0["discussion_slot"].as_str() {
        if agent != cfg.text("manager_cli")
            || !cfg.text("manager_fallback").is_empty()
            || cfg.text("mode") != "personal"
            || cfg.text("project_access") != "vm"
            || cfg.0["calls"]["mode"] != "personal-command"
            || cfg.text("name") != label(agent)?
        {
            return Err(invalid("personal discussion lost its pinned manager"));
        }
        identity(cfg)
    } else {
        let route = team_thread::Route::configured(cfg)?;
        json!([
            cfg.text("installation_id"),
            route.as_ref().map_or("", |route| &route.guild),
            route
                .as_ref()
                .map_or(cfg.text("dm_channel_id"), |route| &route.thread)
        ])
    };
    discussion_id(&coordinate)
}

fn discussion_id(coordinate: &Value) -> io::Result<String> {
    let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(coordinate)?));
    Ok(format!("dt_{}", &digest[..32]))
}

fn private(dir: &Path) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir()
        || meta.uid() != runtime::uid()
        || meta.mode() & 0o077 != 0
        || dir.canonicalize()? != dir
    {
        return Err(invalid("personal discussion has no private directory"));
    }
    Ok((meta.dev(), meta.ino()))
}

fn marker(dir: &Path, identity: &Value) -> io::Result<Value> {
    let parent = dir
        .parent()
        .ok_or_else(|| invalid("missing personal discussion parent"))?;
    Ok(json!({"version":1,"identity":identity,"parent":private(parent)?,"directory":private(dir)?}))
}

fn check_marker(dir: &Path, identity: &Value) -> io::Result<()> {
    if runtime::read_json(&dir.with_extension("id"))? != marker(dir, identity)? {
        return Err(invalid("personal discussion storage changed"));
    }
    Ok(())
}

pub(in crate::discord) fn retained(parent: &Path, agent: &str) -> io::Result<Option<PathBuf>> {
    let dir = directory(parent, agent)?;
    if matches!(fs::symlink_metadata(&dir), Err(e) if e.kind()==io::ErrorKind::NotFound)
        && matches!(fs::symlink_metadata(dir.with_extension("id")), Err(e) if e.kind()==io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    private(&dir)?;
    let data = runtime::read_json(&dir.join(LEDGER))?;
    let identity = &data["identity"];
    if data["version"] != 4
        || identity[5] != "personal-command"
        || identity[6] != agent
        || identity.as_array().is_none_or(|parts| parts.len() != 7)
    {
        return Err(invalid("unverified personal discussion inbox"));
    }
    check_marker(&dir, identity)?;
    Ok(Some(dir))
}

fn enrolled(parent: &Path, cfg: &Config) -> io::Result<(Place, String)> {
    let supervisor = Path::new(field(&cfg.0["supervisor"], "state_dir")).canonicalize()?;
    let (place, current) = Place::registered(&supervisor, cfg.text("installation_id"))?;
    if place.dir != parent
        || current.0 != cfg.0
        || runtime::held_lock_identity(&parent.join("bridge.lock"))?.is_none()
    {
        return Err(invalid("personal discussion enrollment changed"));
    }
    let registration = registration::current(&place, &current)?
        .filter(|grant| grant.command_voice && !grant.generation.is_empty())
        .ok_or_else(|| invalid("command voice is not currently authorized"))?;
    Ok((place, registration.generation))
}

pub(in crate::discord) fn scope(place: &Place, cfg: &Config, agent: &str) -> io::Result<Value> {
    let selected = select(cfg, agent)?;
    let root = place.dir.canonicalize()?;
    let (registered, generation) = enrolled(&root, cfg)?;
    if registered.supervisor_root() != place.supervisor_root().canonicalize()? {
        return Err(invalid("personal discussion supervisor changed"));
    }
    let dir = directory(&root, agent)?;
    check_marker(&dir, &identity(&selected))?;
    let mut scope = crate::discord::manager_scope(&dir, &selected, agent)?;
    scope["call_place"] = json!(root);
    scope["discussion_slot"] = json!(agent);
    scope["control_generation"] = json!(generation);
    Ok(scope)
}

pub(in crate::discord) fn matches_intent(scope: &Value, dir: &Path, data: &Value) -> bool {
    let identity = &data["identity"];
    if scope["discussion_slot"].is_null() {
        return identity.as_array().is_some_and(|parts| parts.len() == 5);
    }
    let agent = field(scope, "discussion_slot");
    let manager = &data["manager"];
    data["version"] == 4
        && provider(dir) == Some(agent)
        && dir
            .parent()
            .is_some_and(|parent| scope["call_place"] == json!(parent))
        && check_marker(dir, identity).is_ok()
        && identity.as_array().is_some_and(|parts| parts.len() == 7)
        && identity[5] == "personal-command"
        && identity[6] == agent
        && manager["launch"]["agent"] == agent
        && manager["launch"]["manager"]["native_cli"] == true
        && pinned(scope, manager)
        && scope["control_generation"].is_string()
        && discussion_id(identity).is_ok_and(|discussion| {
            manager["launch"]["manager"]["conversation_id"]
                == format!("discord-teammate-{discussion}")
        })
}

pub(in crate::discord) fn labeled(agent: &Value, mut body: String) -> io::Result<String> {
    if !agent.is_null() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(label(agent.as_str().unwrap_or_default())?);
        if body.encode_utf16().count() > 1900 {
            return Err(invalid(
                "shorten this reply to leave room for its discussion label",
            ));
        }
    }
    Ok(body)
}

pub(in crate::discord) fn open_scope(cfg: &Config, dir: &Path) -> io::Result<Option<Value>> {
    if cfg.0["discussion_slot"].is_null() {
        return Ok(None);
    }
    let agent = slot(cfg);
    let supervisor = Path::new(field(&cfg.0["supervisor"], "state_dir")).canonicalize()?;
    let (place, parent) = Place::registered(&supervisor, cfg.text("installation_id"))?;
    if select(&parent, agent)?.0 != cfg.0 || directory(&place.dir, agent)? != dir {
        return Err(invalid(
            "personal discussion is outside its enrolled directory",
        ));
    }
    scope(&place, &parent, agent).map(Some)
}

pub(in crate::discord) fn pinned(scope: &Value, state: &Value) -> bool {
    let agent = &scope["discussion_slot"];
    let conversation = &scope["launch"]["manager"]["conversation_id"];
    let predecessor = &state["resume_request"];
    let valid_predecessor = |request: &Value| {
        request["binding"]["provider"] == *agent
            && request["binding"]["conversation_id"] == *conversation
            && request["replacement"] != crate::supervisor::manager::QUOTA_REPLACEMENT
    };
    state["launch"] == scope["launch"]
        && state["manager_cli"] == *agent
        && state["handoff"].is_null()
        && state["control_generation"] == scope["control_generation"]
        && (state["voice_launch"].is_null()
            || serde_json::from_value::<Guard>(state["voice_launch"].clone()).is_ok_and(|guard| {
                validate(&guard, scope).is_ok() && state["launch_operation"] == guard.operation
            }))
        && (state["binding"].is_null()
            || state["binding"]["provider"] == *agent
                && state["binding"]["conversation_id"] == *conversation)
        && (state["retirement"].is_null() || valid_predecessor(&state["retirement"]["request"]))
        && match state["generation"].as_u64() {
            Some(1) => predecessor.is_null() && state["voice_launch"].is_object(),
            Some(n) if n > 1 => {
                valid_predecessor(predecessor)
                    && predecessor["generation"] == n - 1
                    && state["history"].as_array().is_some_and(|history| {
                        history
                            .last()
                            .is_some_and(|prior| prior["binding"] == predecessor["binding"])
                            && history.iter().all(valid_predecessor)
                    })
            }
            _ => false,
        }
}

fn validate(guard: &Guard, scope: &Value) -> io::Result<()> {
    guard.validate()?;
    if guard
        .voice
        .as_ref()
        .is_none_or(|voice| voice.slot != guard.agent)
        || scope["discussion_slot"] != guard.agent
        || scope["installation_id"] != guard.installation_id
        || scope["control_generation"] != guard.generation
        || guard.operation.is_empty()
    {
        return Err(invalid("voice launch is outside this discussion"));
    }
    Ok(())
}

fn outcome(inbox: &mut Inbox, mut state: Value, result: Outcome, expired: bool) -> io::Result<()> {
    match result {
        Outcome::Applied(id) => state["session"] = json!(id),
        Outcome::Refused(_) => state["voice_refused"] = json!(true),
        Outcome::Absent if expired => state["voice_refused"] = json!(true),
        Outcome::Absent | Outcome::Unknown => {
            return Err(invalid("voice launch confirmation pending"));
        }
    }
    inbox.set_manager(state)
}

// A recovered command may query this exact operation, never submit it a second time.
pub(in crate::discord) fn recover(
    dispatcher: &Dispatcher,
    cfg: &Config,
    inbox: &mut Inbox,
    mut state: Value,
) -> io::Result<()> {
    let guard: Guard = serde_json::from_value(state["voice_launch"].clone())?;
    validate(&guard, &dispatcher.scope(cfg))?;
    if state["launch_operation"] != guard.operation {
        return Err(invalid("voice launch operation changed"));
    }
    if state["voice_refused"] == true {
        let binding = &state["resume_request"]["binding"];
        if binding.is_object() && dispatcher.pending_work(cfg, inbox, binding)? {
            state["launch_operation"] = json!(crate::discord::dispatcher::operation("launch")?);
            let fields = state.as_object_mut().unwrap();
            fields.shift_remove("voice_launch");
            fields.shift_remove("voice_refused");
            return inbox.set_manager(state);
        }
        return Err(invalid("voice launch was refused"));
    }
    let mut client = dispatcher.owner.dial()?;
    let expired = || {
        guard
            .deadline
            .remaining()
            .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut)
    };
    let elapsed = expired();
    let result = guard.status(&mut client, &guard.fingerprint("", "")?)?;
    outcome(inbox, state, result, elapsed && expired())
}

fn begin(
    dispatcher: &Dispatcher,
    cfg: &Config,
    inbox: &mut Inbox,
    guard: &Guard,
) -> io::Result<()> {
    let scope = dispatcher.scope(cfg);
    validate(guard, &scope)?;
    let mut state = inbox.manager().clone();
    if !state.is_null() && !dispatcher.adopt(&state) {
        return Err(invalid("voice manager custody changed"));
    }
    if !state["retirement"].is_null() {
        dispatcher.resume_parked(cfg, inbox, state, false, Some(guard))?;
        state = inbox.manager().clone();
        if !state["retirement"].is_null() {
            return Err(invalid("voice manager retirement is still pending"));
        }
    } else if state.is_null() || state["voice_refused"] == true {
        if state.is_null() {
            state = json!({"generation":1, "launch":dispatcher.launch(),
                "manager_cli":slot(cfg),"control_generation":guard.generation});
        }
        if state["launch_operation"] == guard.operation {
            return Err(invalid("voice launch was already refused"));
        }
        state.as_object_mut().unwrap().shift_remove("voice_refused");
        state["launch_operation"] = json!(guard.operation);
        state["voice_launch"] = json!(guard);
        inbox.set_manager(state.clone())?;
    } else if state["session"].is_null() {
        return Err(invalid("previous manager startup is unresolved"));
    }
    if !state["session"].is_null() {
        return Ok(());
    }
    if state["voice_launch"] != json!(guard) || !pinned(&scope, &state) {
        return Err(invalid("voice startup lacks its original operation"));
    }
    let mut client = dispatcher.owner.dial()?;
    if client.endpoint() != guard.endpoint {
        return Err(invalid("voice manager endpoint changed"));
    }
    guard.deadline.remaining()?;
    let result = guard.launch(&mut client, "", "")?;
    outcome(inbox, state, result, false)
}

type Snapshot = Arc<dyn Fn(&Config, &Inbox, Option<&Dispatcher>, &mut Tickets) + Send + Sync>;
type Apply =
    Box<dyn FnOnce(&Config, &mut Inbox, &Discord, &mut Tickets) -> io::Result<Value> + Send>;
type Reply = mpsc::SyncSender<io::Result<Value>>;

enum Job {
    Apply(Instant, Apply, Reply),
    Start(Box<Guard>, VoiceStart, Reply),
    Transcript(Value, String),
}

#[derive(Clone)]
pub(in crate::discord) struct Writer(mpsc::SyncSender<Job>);

impl Writer {
    fn submit(&self, job: Job) -> io::Result<()> {
        self.0
            .try_send(job)
            .map_err(|_| io::ErrorKind::WouldBlock.into())
    }

    pub(in crate::discord) fn apply(
        &self,
        work: impl FnOnce(&Config, &mut Inbox, &Discord, &mut Tickets) -> io::Result<Value>
        + Send
        + 'static,
    ) -> io::Result<Value> {
        let (tx, rx) = mpsc::sync_channel(1);
        let wait = Duration::from_secs(3);
        self.submit(Job::Apply(Instant::now() + wait, Box::new(work), tx))?;
        rx.recv_timeout(wait).map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub(in crate::discord) fn start(&self, guard: &Guard, start: &VoiceStart) -> io::Result<Value> {
        let wait = guard.deadline.remaining()? + Duration::from_secs(60);
        let (tx, rx) = mpsc::sync_channel(1);
        self.submit(Job::Start(Box::new(guard.clone()), start.clone(), tx))?;
        rx.recv_timeout(wait).map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub(in crate::discord) fn transcript(&self, origin: Value, text: String) -> io::Result<()> {
        self.submit(Job::Transcript(origin, text))
    }
}

struct Shared {
    root: PathBuf,
    parent: Config,
    generation: String,
    api: Discord,
    voice: VoiceControl,
    snapshot: Snapshot,
    ready: AtomicBool,
    stop: AtomicBool,
}

impl Shared {
    fn verify(&self) -> io::Result<Place> {
        let (place, generation) = enrolled(&self.root, &self.parent)?;
        self.api.verify_credential(&self.parent)?;
        if generation != self.generation || self.stop.load(Ordering::Acquire) {
            return Err(invalid("personal discussion authority changed"));
        }
        Ok(place)
    }

    fn active(&self, start: &VoiceStart) -> bool {
        self.ready.load(Ordering::Acquire)
            && !self.stop.load(Ordering::Acquire)
            && self.voice.current(start)
    }
}

pub(in crate::discord) struct Workers {
    shared: Arc<Shared>,
    threads: Vec<(Writer, thread::JoinHandle<()>)>,
}

impl Workers {
    pub(in crate::discord) fn start(
        root: &Path,
        cfg: &Config,
        api: &Discord,
        voice: VoiceControl,
        snapshot: Snapshot,
    ) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let (_, generation) = enrolled(&root, cfg)?;
        let mut workers = Self {
            shared: Arc::new(Shared {
                root,
                parent: cfg.clone(),
                generation,
                api: api.clone(),
                voice,
                snapshot,
                ready: AtomicBool::new(false),
                stop: AtomicBool::new(false),
            }),
            threads: Vec::new(),
        };
        for agent in PROVIDERS {
            let cfg = select(cfg, agent)?;
            let dir = directory(&workers.shared.root, agent)?;
            let shared = workers.shared.clone();
            let (tx, rx) = mpsc::sync_channel(8);
            let handle = thread::Builder::new()
                .name(format!("discord-{agent}"))
                .spawn(move || run(shared, cfg, dir, rx))?;
            workers.threads.push((Writer(tx), handle));
        }
        Ok(workers)
    }

    pub(in crate::discord) fn set_ready(&self, ready: bool) {
        self.shared.ready.store(ready, Ordering::Release);
    }

    pub(in crate::discord) fn writer(&self, agent: &str) -> io::Result<Writer> {
        let i = PROVIDERS
            .iter()
            .position(|name| *name == agent)
            .ok_or_else(|| invalid("unknown personal discussion"))?;
        Ok(self.threads[i].0.clone())
    }

    pub(in crate::discord) fn retained(&self, agent: &str) -> io::Result<Option<Writer>> {
        retained(&self.shared.root, agent)?
            .map(|_| self.writer(agent))
            .transpose()
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.set_ready(false);
        for (writer, handle) in self.threads.drain(..) {
            drop(writer);
            let _ = handle.join();
        }
    }
}

struct Target {
    start: VoiceStart,
    pending: Option<Reply>,
}

struct Discussion {
    identity: (u64, u64),
    inbox: Inbox,
    tickets: Tickets,
    dispatcher: Option<Dispatcher>,
    target: Option<Target>,
    next_probe: Instant,
}

impl Discussion {
    fn open(shared: &Shared, cfg: &Config, dir: &Path, create: bool) -> io::Result<Self> {
        let place = shared.verify()?;
        let parent = runtime::read_json(&shared.root.join(LEDGER))?;
        let floor = field(&parent, "replies_enabled_after_message_id");
        if parent["version"] != 4
            || parent["identity"] != identity(&shared.parent)
            || !snowflake(floor)
        {
            return Err(invalid("primary reply history is not ready"));
        }
        if retained(&shared.root, slot(cfg))?.is_none() {
            if !create {
                return Err(invalid("missing personal discussion"));
            }
            let _grant = place.lock()?;
            shared.verify()?;
            fs::DirBuilder::new().mode(0o700).create(dir)?;
            runtime::write_json(&dir.with_extension("id"), &marker(dir, &identity(cfg))?)?;
        }
        let directory_id = private(dir)?;
        check_marker(dir, &identity(cfg))?;
        let mut inbox = Inbox::open(dir, cfg)?;
        inbox.enable_replies(floor)?;
        if inbox.late_data()["replies_enabled_after_message_id"] != floor
            || inbox.late_data()["identity"] != identity(cfg)
        {
            return Err(invalid(
                "personal discussion has a different reply boundary",
            ));
        }
        Ok(Self {
            identity: directory_id,
            inbox,
            tickets: Tickets::default(),
            dispatcher: None,
            target: None,
            next_probe: Instant::now(),
        })
    }

    fn verify(&self, shared: &Shared, dir: &Path) -> io::Result<Place> {
        self.inbox.ensure_healthy()?;
        check_marker(dir, &self.inbox.late_data()["identity"])?;
        if self.identity != private(dir)? {
            return Err(invalid("personal discussion directory changed"));
        }
        shared.verify()
    }

    fn connect(&mut self, cfg: &Config, dir: &Path) -> io::Result<&Dispatcher> {
        if self.dispatcher.is_none() {
            self.next_probe = Instant::now() + Duration::from_secs(5);
            let found = Dispatcher::open(cfg, dir)?
                .map_err(|_| invalid("personal dispatcher unavailable"))?;
            if !self.inbox.manager().is_null() && !found.adopt(self.inbox.manager()) {
                return Err(invalid("personal manager has a different launch"));
            }
            self.dispatcher = Some(found);
        }
        Ok(self.dispatcher.as_ref().unwrap())
    }

    fn release(&mut self, shared: &Shared) {
        if let Some(target) = self.target.take() {
            shared.voice.release(&target.start);
            if let Some(tx) = target.pending {
                let _ = tx.try_send(Err(invalid("voice manager could not be verified")));
            }
        }
    }
}

fn idle(status: &Value, state: &Value, row: &Value) -> io::Result<bool> {
    let turn = &status["turn"];
    if status["binding"] != state["binding"]
        || status["native_cli"] != true
        || status["provider_exhausted"] == true
        || turn["externally_steered"] == true
        || row["status"]["Interaction"] == "permission"
    {
        return Err(invalid("voice manager has lost its native authority"));
    }
    if state["input"].is_null() {
        if status["ready_for_input"] == true && matches!(field(turn, "state"), "idle" | "completed")
        {
            return Ok(true);
        }
    } else {
        let input = &state["input"];
        let admission = &input["composer"]["manager_admission"];
        if matches!(field(turn, "state"), "running" | "completed")
            && admission["binding"] == status["binding"]
            && turn["external_input"] == admission["expected_external_input"]
            && admission["nonce"].is_string()
            && turn["native_input_id"] == admission["nonce"]
            && (input["turn_id"].is_null() || input["turn_id"] == turn["native_turn_id"])
        {
            return Ok(false);
        }
    }
    Err(invalid("voice manager has competing input"))
}

impl Discussion {
    fn fresh(&self, cfg: &Config, require_idle: bool) -> io::Result<Option<Value>> {
        let unavailable = || invalid("voice manager is not ready");
        let checked = Instant::now();
        let dispatcher = self.dispatcher.as_ref().ok_or_else(unavailable)?;
        let state = self.inbox.manager();
        if dispatcher.blocked()
            || self.inbox.manager_exit_held()
            || !state["activation_hold"].is_null()
            || !state["retirement"].is_null()
            || state["voice_refused"] == true
            || self.inbox.late_data()["outbox"]
                .as_object()
                .unwrap()
                .values()
                .any(|row| matches!(field(row, "state"), "sending" | "uncertain"))
        {
            return Err(unavailable());
        }
        let binding = &state["binding"];
        if binding.is_null() {
            return Ok(None);
        }
        let session = field(binding, "session");
        let instance = field(binding, "session_instance");
        let mut scope = dispatcher.scope(cfg);
        if !pinned(&scope, state) || state["session"] != session {
            return Err(unavailable());
        }
        let crate::discord::manager::ManagerSession::Running(row) =
            dispatcher.owner.session(session, binding, slot(cfg))?
        else {
            return Err(unavailable());
        };
        let status = dispatcher
            .owner
            .runtime(session, instance, &scope["launch"])?;
        if require_idle
            && state["input"].is_null()
            && status["ready_for_input"] != true
            && status["binding"] == *binding
            && status["native_cli"] == true
            && status["turn"]["external_input"] == 0
            && status["turn"]["externally_steered"] != true
            && status["provider_exhausted"] != true
            && row["status"]["Interaction"] != "permission"
        {
            return Ok(None);
        }
        let ready = idle(&status, state, &row)?;
        if checked.elapsed() > Duration::from_secs(5) {
            return Err(unavailable());
        }
        if require_idle
            && (!ready
                || self.inbox.next_prepared().is_some()
                || self.inbox.prepared_voice().is_some())
        {
            return Ok(None);
        }
        scope["session"] = json!(session);
        scope["instance"] = json!(instance);
        scope["binding"] = binding.clone();
        scope["endpoint_id"] = row["endpoint_id"].clone();
        Ok(Some(scope))
    }

    fn transcript(
        &mut self,
        shared: &Shared,
        cfg: &Config,
        dir: &Path,
        origin: Value,
        text: String,
    ) -> io::Result<()> {
        let Some(target) = &self.target else {
            return Ok(());
        };
        if target.pending.is_some() || !shared.active(&target.start) {
            return Ok(());
        }
        let Some(scope) = self.fresh(cfg, true)? else {
            return Ok(());
        };
        self.verify(shared, dir)?;
        if shared.active(&target.start)
            && shared.voice.refresh(&target.start, &scope)
            && call_runtime::verify_live(&shared.root, &origin).is_ok()
        {
            self.inbox.admit_voice(&scope, origin, &text)?;
        }
        Ok(())
    }

    fn tick(&mut self, shared: &Shared, cfg: &Config, dir: &Path, place: &Place) -> io::Result<()> {
        if !shared.ready.load(Ordering::Acquire) {
            self.release(shared);
            return Ok(());
        }
        if self
            .target
            .as_ref()
            .is_some_and(|target| !shared.active(&target.start))
        {
            self.release(shared);
        }
        if self.target.is_none()
            && let Some(voice) = self.inbox.prepared_voice()
        {
            self.inbox.withdraw(field(&voice, "operation_id"))?;
        }
        let result = if self.dispatcher.is_some() || Instant::now() >= self.next_probe {
            self.connect(cfg, dir)?;
            let readouts = shared.voice.readout();
            let calls = self
                .target
                .as_ref()
                .map(|_| (shared.root.as_path(), readouts.as_ref()));
            self.dispatcher.as_ref().unwrap().tick_readouts(
                cfg,
                &mut self.inbox,
                &shared.api,
                calls,
            )
        } else {
            Ok(())
        };
        self.inbox.ensure_healthy()?;
        if result.is_ok()
            && let Some(target) = &self.target
            && let Some(scope) = self.fresh(cfg, target.pending.is_some())?
        {
            self.verify(shared, dir)?;
            let target = self.target.as_mut().unwrap();
            if !shared.active(&target.start)
                || !shared.voice.refresh(&target.start, &scope)
                || target
                    .pending
                    .take()
                    .is_some_and(|reply| reply.try_send(Ok(scope)).is_err())
            {
                self.release(shared);
            }
        }
        result.and(self.inbox.tick_views(place, cfg, &shared.api))
    }
}

fn start(
    shared: &Shared,
    cfg: &Config,
    dir: &Path,
    discussion: &mut Option<Discussion>,
    guard: &Guard,
    start: &VoiceStart,
    reply: Reply,
) -> io::Result<()> {
    let place = shared.verify()?;
    let current = || -> io::Result<()> {
        guard.deadline.remaining()?;
        if !shared.active(start)
            || guard.agent != slot(cfg)
            || guard.installation_id != cfg.text("installation_id")
            || guard.generation != shared.generation
            || guard.voice.as_ref().is_none_or(|v| v.slot != slot(cfg))
        {
            return Err(invalid("voice request expired or was revoked"));
        }
        Ok(())
    };
    current()?;
    if let Some(d) = discussion {
        if d.target.as_ref().is_some_and(|t| shared.active(&t.start)) {
            return Err(invalid("voice discussion is already active"));
        }
        d.release(shared);
    }
    if !crate::providers::saved_manager_health(slot(cfg), place.supervisor_root())?.1 {
        return Err(invalid("selected voice provider login is unavailable"));
    }
    shared.api.verify_dm(cfg, None)?;
    current()?;
    if discussion.is_none() {
        *discussion = Some(Discussion::open(shared, cfg, dir, true)?);
    }
    let d = discussion.as_mut().unwrap();
    d.connect(cfg, dir)?;
    d.verify(shared, dir)?;
    current()?;
    begin(d.dispatcher.as_ref().unwrap(), cfg, &mut d.inbox, guard)?;
    d.target = Some(Target {
        start: start.clone(),
        pending: Some(reply),
    });
    Ok(())
}

fn run(shared: Arc<Shared>, cfg: Config, dir: PathBuf, rx: mpsc::Receiver<Job>) {
    let mut discussion = None;
    let mut next = Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        let job = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(job) => Some(job),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        if discussion.is_none() && fs::symlink_metadata(&dir).is_ok() {
            discussion = Discussion::open(&shared, &cfg, &dir, false).ok();
        }
        match job {
            Some(Job::Start(guard, request, tx)) => {
                if start(
                    &shared,
                    &cfg,
                    &dir,
                    &mut discussion,
                    &guard,
                    &request,
                    tx.clone(),
                )
                .is_err()
                {
                    shared.voice.release(&request);
                    let _ = tx.try_send(Err(invalid("voice manager setup or startup failed")));
                }
                next = Instant::now();
            }
            Some(Job::Apply(until, work, tx)) => {
                let result = discussion
                    .as_mut()
                    .ok_or_else(|| invalid("personal discussion unavailable"))
                    .and_then(|d| {
                        d.verify(&shared, &dir)?;
                        if Instant::now() >= until {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        let result = work(&cfg, &mut d.inbox, &shared.api, &mut d.tickets);
                        d.inbox.ensure_healthy()?;
                        result
                    });
                let _ = tx.try_send(result);
            }
            Some(Job::Transcript(origin, text)) => {
                if let Some(d) = &mut discussion
                    && d.transcript(&shared, &cfg, &dir, origin, text).is_err()
                {
                    d.release(&shared);
                }
                next = Instant::now();
            }
            None => {}
        }
        if Instant::now() >= next {
            if let Some(d) = &mut discussion {
                match d.verify(&shared, &dir) {
                    Ok(place) => {
                        let healthy = d.tick(&shared, &cfg, &dir, &place).is_ok();
                        if !healthy {
                            d.release(&shared);
                        }
                        let dispatcher = d.dispatcher.as_ref().filter(|_| healthy);
                        (shared.snapshot)(&cfg, &d.inbox, dispatcher, &mut d.tickets);
                    }
                    Err(_) => d.release(&shared),
                }
            }
            next = Instant::now() + Duration::from_millis(250);
        }
    }
    if let Some(d) = &mut discussion {
        d.release(&shared);
    }
}

#[cfg(test)]
mod tests;
