//! Two retained personal discussions. Only the parent consumes DM history.
use super::registration;
use crate::discord::{
    Config, Place, call_origin,
    call_runtime::{self, VoiceControl, VoiceStart},
    config::{invalid, snowflake},
    dispatcher::Dispatcher,
    receipt::{Inbox, Observation, hash, queue::Tickets},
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
        atomic::{AtomicBool, AtomicU64, Ordering},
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

fn storage(parent: &Path, agent: &str) -> io::Result<PathBuf> {
    Ok(parent.join(match agent {
        "codex" => "v-c",
        "claude" => "v-a",
        _ => return Err(invalid("unknown personal discussion")),
    }))
}

pub(in crate::discord) fn directory(parent: &Path, agent: &str) -> io::Result<PathBuf> {
    let dir = storage(parent, agent)?;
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
    let dir = storage(parent, agent)?;
    if absent(&dir)? && absent(&dir.with_extension("id"))? && absent(&dir.with_extension("seed"))? {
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

fn authority(place: &Place, cfg: &Config) -> io::Result<String> {
    hash(&json!([
        identity(cfg),
        place.vm_grant(cfg)?,
        private(&place.dir)?,
        private(place.supervisor_root())?,
        cfg.0["projects"]
    ]))
}

fn absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn initial(identity: &Value, floor: &str) -> Value {
    json!({"version":4,"identity":identity,"messages":{},"outbox":{},
        "history_cursor":floor,"consent_floor":floor,"replies_enabled_after_message_id":floor})
}

// All transitions run under the parent grant lock. Only a creating marker can authorize
// a missing directory or ledger; an established marker is never a creation request.
fn initialize(dir: &Path, mut intent: Value, create: bool) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let path = dir.with_extension("id");
    let seed = dir.with_extension("seed");
    let hold = || invalid("personal discussion creation cannot be verified");
    let mut saved = if absent(&path)? {
        if !create || !absent(dir)? || !absent(&seed)? {
            return Err(hold());
        }
        runtime::write_json(&path, &intent)?;
        intent.clone()
    } else {
        runtime::read_json(&path)?
    };
    let ledger = dir.join(LEDGER);
    if saved == intent {
        if absent(dir)? {
            fs::DirBuilder::new().mode(0o700).create(dir)?;
        }
        saved["directory"] = json!(private(dir)?);
        if fs::read_dir(dir)?.next().is_some() {
            return Err(hold());
        }
        runtime::write_json(&path, &saved)?;
    }
    intent["directory"] = json!(private(dir)?);
    if saved != intent {
        return Err(hold());
    }
    for entry in fs::read_dir(dir)? {
        if entry?.path() != ledger {
            return Err(hold());
        }
    }
    let expected = initial(&intent["identity"], field(&intent, "creating"));
    if absent(&ledger)? {
        // Keep partial atomic-write scratch outside the new directory. Publish only
        // an exact initial inbox and never overwrite an entry placed there meanwhile.
        if absent(&seed)? {
            runtime::write_json(&seed, &expected)?;
        }
        if runtime::read_json(&seed)? != expected {
            return Err(hold());
        }
        renameat_with(CWD, &seed, CWD, &ledger, RenameFlags::NOREPLACE)?;
    }
    if !absent(&seed)?
        || runtime::read_json(&ledger)? != expected
        || intent["directory"] != json!(private(dir)?)
        || runtime::read_json(&path)? != intent
    {
        return Err(hold());
    }
    fs::File::open(dir)?.sync_all()?;
    runtime::write_json(&path, &marker(dir, &intent["identity"])?)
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
    scope["slot_authority"] = json!(authority(&registered, &selected)?);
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

// Rotation revokes media and action grants. The physical project and permanent
// discussion may still service work admitted under their original launch receipt.
pub(crate) fn same_enrollment(current: &Value, saved: &Value) -> bool {
    if current["discussion_slot"].is_null() || saved["slot_authority"].is_null() {
        return current["control_generation"] == saved["control_generation"];
    }
    current["slot_authority"] == saved["slot_authority"]
        && current["slot_authority"]
            .as_str()
            .is_some_and(crate::ipc::guarded::valid_hash)
        && runtime::valid_id(field(saved, "control_generation"))
        && runtime::valid_id(field(current, "control_generation"))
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
        && same_enrollment(scope, state)
        && (state["voice_launch"].is_null()
            || serde_json::from_value::<Guard>(state["voice_launch"].clone()).is_ok_and(|guard| {
                validate(&guard, scope, &state["control_generation"]).is_ok()
                    && state["launch_operation"] == guard.operation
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

fn validate(guard: &Guard, scope: &Value, generation: &Value) -> io::Result<()> {
    guard.validate()?;
    if guard
        .voice
        .as_ref()
        .is_none_or(|voice| voice.slot != guard.agent)
        || scope["discussion_slot"] != guard.agent
        || scope["installation_id"] != guard.installation_id
        || *generation != guard.generation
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
    let scope = dispatcher.scope(cfg);
    if !pinned(&scope, &state) {
        return Err(invalid("voice launch operation changed"));
    }
    if state["voice_refused"] == true {
        let binding = &state["resume_request"]["binding"];
        if binding.is_object() && dispatcher.pending_work(cfg, inbox, binding)? {
            state["launch_operation"] = json!(crate::discord::dispatcher::operation("launch")?);
            state["control_generation"] = scope["control_generation"].clone();
            state["slot_authority"] = scope["slot_authority"].clone();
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
    validate(guard, &scope, &scope["control_generation"])?;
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
            state = json!({"generation":1, "launch":dispatcher.launch(),"manager_cli":slot(cfg)});
        }
        if state["launch_operation"] == guard.operation {
            return Err(invalid("voice launch was already refused"));
        }
        state.as_object_mut().unwrap().shift_remove("voice_refused");
        state["launch_operation"] = json!(guard.operation);
        state["control_generation"] = json!(guard.generation);
        state["slot_authority"] = scope["slot_authority"].clone();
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

type Snapshot = Arc<dyn Fn(&Config, &Inbox, Option<&Dispatcher>, &mut Tickets, bool) + Send + Sync>;
type Apply =
    Box<dyn FnOnce(&Config, &mut Inbox, &Discord, &mut Tickets) -> io::Result<Value> + Send>;
type Reply = mpsc::SyncSender<io::Result<Value>>;

enum Job {
    Apply(Option<u64>, Instant, Apply, Reply),
    Start(Box<Guard>, VoiceStart, Reply),
    Transcript(u64, Value, String),
    Observe(Value, Observation),
    Recheck,
}

struct History {
    requested: AtomicU64,
    verified: AtomicU64,
    edits: AtomicU64,
}

impl History {
    fn new() -> Self {
        Self {
            requested: AtomicU64::new(1),
            verified: AtomicU64::new(0),
            edits: AtomicU64::new(0),
        }
    }
    fn invalidate(&self) {
        self.requested.fetch_add(1, Ordering::AcqRel);
    }
    fn current(&self) -> io::Result<u64> {
        if self.edits.load(Ordering::Acquire) != 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.epoch()
    }
    fn epoch(&self) -> io::Result<u64> {
        let verified = self.verified.load(Ordering::Acquire);
        if verified != self.requested.load(Ordering::Acquire) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(verified)
    }
}

#[derive(Clone)]
pub(in crate::discord) struct Writer {
    sender: mpsc::SyncSender<Job>,
    history: Arc<History>,
}

impl Writer {
    pub(in crate::discord) fn history_ready(&self, speech: bool) -> bool {
        if speech {
            self.history.epoch().is_ok()
        } else {
            self.history.current().is_ok()
        }
    }

    fn submit(&self, job: Job) -> io::Result<()> {
        self.sender
            .try_send(job)
            .map_err(|_| io::ErrorKind::WouldBlock.into())
    }

    pub(in crate::discord) fn apply(
        &self,
        work: impl FnOnce(&Config, &mut Inbox, &Discord, &mut Tickets) -> io::Result<Value>
        + Send
        + 'static,
    ) -> io::Result<Value> {
        self.with_inbox(Some(self.history.current()?), Box::new(work))
    }

    /// Only for replay of primary-pinned intake, including edits and deletions.
    pub(in crate::discord) fn repair(
        &self,
        work: impl FnOnce(&Config, &mut Inbox, &Discord, &mut Tickets) -> io::Result<Value>
        + Send
        + 'static,
    ) -> io::Result<Value> {
        self.with_inbox(None, Box::new(work))
    }

    fn with_inbox(&self, epoch: Option<u64>, work: Apply) -> io::Result<Value> {
        let (tx, rx) = mpsc::sync_channel(1);
        let wait = Duration::from_secs(3);
        self.submit(Job::Apply(epoch, Instant::now() + wait, work, tx))?;
        rx.recv_timeout(wait).map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub(in crate::discord) fn observe(&self, message: Value, via: Observation) -> io::Result<()> {
        self.submit(Job::Observe(message, via))
            .inspect_err(|_| self.history.invalidate())
    }

    pub(in crate::discord) fn request_repair(&self) -> io::Result<()> {
        // A routine bot edit needs a source recheck within the same live call.
        if self.history.edits.fetch_add(1, Ordering::AcqRel) != 0 {
            return Ok(());
        }
        match self.sender.try_send(Job::Recheck) {
            Ok(()) | Err(mpsc::TrySendError::Full(_)) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    pub(in crate::discord) fn start(&self, guard: &Guard, start: &VoiceStart) -> io::Result<Value> {
        let wait = guard.deadline.remaining()? + Duration::from_secs(60);
        let (tx, rx) = mpsc::sync_channel(1);
        self.submit(Job::Start(Box::new(guard.clone()), start.clone(), tx))?;
        rx.recv_timeout(wait).map_err(|_| io::ErrorKind::TimedOut)?
    }

    pub(in crate::discord) fn transcript(&self, origin: Value, text: String) -> io::Result<()> {
        self.submit(Job::Transcript(self.history.epoch()?, origin, text))
    }
}

struct Shared {
    root: PathBuf,
    parent: Config,
    generation: String,
    api: Discord,
    voice: VoiceControl,
    snapshot: Snapshot,
    gateway: Arc<super::Gateway>,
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
        self.gateway.ready() && !self.stop.load(Ordering::Acquire) && self.voice.current(start)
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
        gateway: Arc<super::Gateway>,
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
                gateway,
                stop: AtomicBool::new(false),
            }),
            threads: Vec::new(),
        };
        for agent in PROVIDERS {
            let cfg = select(cfg, agent)?;
            let dir = directory(&workers.shared.root, agent)?;
            let shared = workers.shared.clone();
            let (tx, rx) = mpsc::sync_channel(8);
            let history = Arc::new(History::new());
            let writer = Writer {
                sender: tx,
                history: history.clone(),
            };
            let handle = thread::Builder::new()
                .name(format!("discord-{agent}"))
                .spawn(move || run(shared, cfg, dir, rx, history))?;
            workers.threads.push((writer, handle));
        }
        Ok(workers)
    }

    pub(super) fn invalidate(&self) {
        for (writer, _) in &self.threads {
            writer.history.invalidate();
        }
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
        self.invalidate();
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
    next_repair: Instant,
    ticket_epoch: u64,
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
        let pin = authority(&place, cfg)?;
        let marker_path = dir.with_extension("id");
        if absent(&marker_path)? || !runtime::read_json(&marker_path)?["creating"].is_null() {
            let _grant = place.lock()?;
            shared.verify()?;
            let intent = json!({"version":1,"creating":floor,"identity":identity(cfg),
                "parent":private(&shared.root)?,"authority":pin});
            initialize(dir, intent, create)?;
        }
        let directory_id = private(dir)?;
        check_marker(dir, &identity(cfg))?;
        crate::discord::config::open_owner_file(&dir.join(LEDGER))?;
        let inbox = Inbox::open(dir, cfg)?;
        let manager = inbox.manager();
        if inbox.late_data()["replies_enabled_after_message_id"] != floor
            || inbox.late_data()["identity"] != identity(cfg)
            || !manager.is_null()
                && !same_enrollment(
                    &json!({"discussion_slot":slot(cfg),
                "control_generation":shared.generation,"slot_authority":pin}),
                    manager,
                )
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
            next_repair: Instant::now(),
            ticket_epoch: 0,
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

    fn repair(
        &mut self,
        shared: &Shared,
        cfg: &Config,
        dir: &Path,
        history: &History,
    ) -> io::Result<()> {
        let epoch = history.requested.load(Ordering::Acquire);
        if self.ticket_epoch != epoch {
            self.tickets = Tickets::default();
            self.ticket_epoch = epoch;
            self.release(shared);
            self.next_repair = Instant::now();
        }
        let authorized = || {
            shared.gateway.ready()
                && !shared.stop.load(Ordering::Acquire)
                && history.requested.load(Ordering::Acquire) == epoch
        };
        if !authorized() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let edits = history.edits.load(Ordering::Acquire);
        if edits == 0 && history.epoch().is_ok() {
            return Ok(());
        }
        if Instant::now() < self.next_repair {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.next_repair = Instant::now() + Duration::from_secs(5);
        self.inbox
            .repair_selected(|id| {
                if !authorized() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                shared.api.owner_message(cfg, id)
            })
            .and_then(|_| self.verify(shared, dir))
            .inspect_err(|_| {
                history.verified.store(0, Ordering::Release);
            })?;
        if !authorized() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.next_repair = Instant::now();
        if history.epoch().is_err() {
            self.tickets = Tickets::default();
        }
        // Leave edits received while the exact GETs were in flight pending.
        history.edits.fetch_sub(edits, Ordering::AcqRel);
        history.verified.store(epoch, Ordering::Release);
        history.epoch().map(drop)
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

#[derive(Debug, PartialEq, Eq)]
enum VoiceReadiness {
    Idle,
    OwnTurn,
    Pending,
}

fn readiness(
    status: &Value,
    state: &Value,
    row: &Value,
    message: &Value,
    observe: impl FnOnce(&Value) -> io::Result<(Value, Value)>,
) -> io::Result<VoiceReadiness> {
    let turn = &status["turn"];
    if status["binding"] != state["binding"]
        || status["native_cli"] != true
        || status["provider_exhausted"] == true
        || turn["externally_steered"] == true
        || row["status"]["Interaction"] == "permission"
    {
        return Err(invalid("voice manager has lost its native authority"));
    }
    let idle =
        status["ready_for_input"] == true && matches!(field(turn, "state"), "idle" | "completed");
    let input = &state["input"];
    if input.is_null() {
        if idle {
            return Ok(VoiceReadiness::Idle);
        }
    } else {
        let composer = &input["composer"];
        let admission = &composer["manager_admission"];
        let origin = &composer["origin"];
        let nonce = &admission["nonce"];
        let binding = &status["binding"];
        let exact = admission["binding"] == *binding
            && turn["external_input"] == admission["expected_external_input"]
            && !field(admission, "nonce").is_empty();
        if exact
            && matches!(field(turn, "state"), "running" | "completed")
            && turn["native_input_id"] == *nonce
            && (input["turn_id"].is_null() || input["turn_id"] == turn["native_turn_id"])
        {
            // A closed turn may precede its idle signal. Keep the existing lease only.
            if turn["state"] == "completed"
                && (status["completion_pending"] == true || status["ready_for_input"] != true)
            {
                return Ok(VoiceReadiness::Pending);
            }
            return Ok(VoiceReadiness::OwnTurn);
        }
        // A submitted voice input can precede its first native turn event.
        // A previous idle snapshot cannot renew the lease or admit another input.
        let codex_start = binding["provider"] == "codex"
            && status["ready_for_input"] == false
            && matches!(field(turn, "state"), "idle" | "completed");
        if exact
            && (idle || codex_start)
            && status["claude_hold"].is_null()
            && turn["external_input"].is_u64()
            && turn["native_input_id"] != *nonce
            && input["turn_id"].is_null()
            && input["worker_wake"].is_null()
            && input["final_nonce"].is_null()
            && input["publication_nonces"].is_null()
            && composer["session"] == binding["session"]
            && composer["session_instance"] == binding["session_instance"]
            && call_origin::key(field(input, "source_id"))
            && origin["request_id"] == input["source_id"]
            && call_origin::matches_binding(origin, binding)
            && message["state"] == "sending"
            && message["operation_id"] == input["source_id"]
            && message["revision"] == origin["revision"]
            && message["voice_origin"] == *origin
            && message["native_binding"] == *binding
            && message["native_input_id"] == *nonce
            && message["native_turn_id"].is_null()
        {
            let (proof, receipt) = observe(composer)?;
            // Codex marks ingress busy before turn/started. Only its exact turn/start
            // acknowledgement can explain that gap while the runtime still shows idle.
            let accepted = receipt["state"] == "native_accepted"
                && receipt["agent"] == "codex"
                && input["operation"].is_string()
                && receipt["operation_id"] == input["operation"]
                && receipt["session"] == binding["session"]
                && receipt["session_instance"] == binding["session_instance"]
                && receipt["native_session_id"] == binding["native_session_id"]
                && !field(&receipt, "native_turn_id").is_empty()
                && receipt["native_turn_id"] != turn["native_turn_id"]
                && (proof["state"] == "prepared"
                    || proof["native_turn_id"] == receipt["native_turn_id"]);
            if (!codex_start || accepted)
                && proof["native_input_id"] == *nonce
                && proof["external_input"] == turn["external_input"]
                && proof["externally_steered"] != true
                && match field(&proof, "state") {
                    "prepared" => proof["native_turn_id"] == "",
                    "running" | "completed" => !field(&proof, "native_turn_id").is_empty(),
                    _ => false,
                }
            {
                return Ok(VoiceReadiness::Pending);
            }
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
        if self.inbox.manager_exit_held()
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
        // Claude can publish its binding before its input guard reports initial idle.
        if require_idle
            && dispatcher.claude_hold()
                == Some(crate::providers::claude_input::ManagerHold::GuardLoading.as_str())
        {
            return Ok(None);
        }
        if dispatcher.blocked() {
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
        let ready = readiness(
            &status,
            state,
            &row,
            self.inbox.message(field(&state["input"], "source_id")),
            |composer| {
                let proof = dispatcher.owner.input_status(composer)?;
                let receipt = if status["ready_for_input"] == false {
                    dispatcher
                        .owner
                        .semantic_receipt(field(&state["input"], "operation"), session)?
                } else {
                    Value::Null
                };
                Ok((proof, receipt))
            },
        )?;
        if checked.elapsed() > Duration::from_secs(5) {
            return Err(unavailable());
        }
        if ready == VoiceReadiness::Pending {
            return Ok(None);
        }
        if require_idle
            && (ready != VoiceReadiness::Idle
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
        // Arming needs an idle manager. Follow-ups may queue behind its own verified turn.
        let scope = self
            .fresh(cfg, false)?
            .ok_or_else(|| invalid("missing voice manager binding"))?;
        self.verify(shared, dir)?;
        if !shared.active(&target.start) || !shared.voice.refresh(&target.start, &scope) {
            return Err(invalid("voice target is no longer active"));
        }
        call_runtime::verify_live(&shared.root, &origin)?;
        self.inbox.admit_voice(&scope, origin, &text)?;
        Ok(())
    }

    fn tick(&mut self, shared: &Shared, cfg: &Config, dir: &Path) -> io::Result<()> {
        if !shared.gateway.ready() {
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
        result.and(self.inbox.tick_views(cfg, &shared.api))
    }
}

fn start(
    shared: &Shared,
    cfg: &Config,
    dir: &Path,
    discussion: &mut Option<Discussion>,
    history: &History,
    (guard, start): (&Guard, &VoiceStart),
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
    d.repair(shared, cfg, dir, history)?;
    d.connect(cfg, dir)?;
    d.verify(shared, dir)?;
    history.current()?;
    current()?;
    begin(d.dispatcher.as_ref().unwrap(), cfg, &mut d.inbox, guard)?;
    d.target = Some(Target {
        start: start.clone(),
        pending: Some(reply),
    });
    Ok(())
}

fn run(
    shared: Arc<Shared>,
    cfg: Config,
    dir: PathBuf,
    rx: mpsc::Receiver<Job>,
    history: Arc<History>,
) {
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
        if discussion.is_none() && fs::symlink_metadata(dir.with_extension("id")).is_ok() {
            discussion = Discussion::open(&shared, &cfg, &dir, false).ok();
        }
        match job {
            Some(Job::Start(guard, request, tx)) => {
                if start(
                    &shared,
                    &cfg,
                    &dir,
                    &mut discussion,
                    &history,
                    (&guard, &request),
                    tx.clone(),
                )
                .is_err()
                {
                    shared.voice.release(&request);
                    let _ = tx.try_send(Err(invalid("voice manager setup or startup failed")));
                }
                next = Instant::now();
            }
            Some(Job::Apply(epoch, until, work, tx)) => {
                let result = discussion
                    .as_mut()
                    .ok_or_else(|| invalid("personal discussion unavailable"))
                    .and_then(|d| {
                        d.verify(&shared, &dir)?;
                        if epoch.is_some_and(|e| {
                            !shared.gateway.ready() || history.current().ok() != Some(e)
                        }) {
                            return Err(io::ErrorKind::WouldBlock.into());
                        }
                        if Instant::now() >= until {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        let result = work(&cfg, &mut d.inbox, &shared.api, &mut d.tickets);
                        d.inbox.ensure_healthy()?;
                        result
                    });
                let _ = tx.try_send(result);
            }
            Some(Job::Transcript(epoch, origin, text)) => {
                if let Some(d) = &mut discussion
                    && (history.epoch().ok() != Some(epoch)
                        || d.verify(&shared, &dir).is_err()
                        || d.repair(&shared, &cfg, &dir, &history).is_err()
                        || d.transcript(&shared, &cfg, &dir, origin, text).is_err())
                {
                    d.release(&shared);
                }
                next = Instant::now();
            }
            Some(Job::Observe(message, via)) => {
                if discussion.as_mut().is_none_or(|d| {
                    d.verify(&shared, &dir)
                        .and_then(|_| d.inbox.observe(&message, via))
                        .is_err()
                }) {
                    history.invalidate();
                }
                next = Instant::now();
            }
            Some(Job::Recheck) => next = Instant::now(),
            None => {}
        }
        if Instant::now() >= next {
            if let Some(d) = &mut discussion {
                match d.verify(&shared, &dir) {
                    Ok(_) => {
                        let healthy = d
                            .repair(&shared, &cfg, &dir, &history)
                            .and_then(|_| {
                                if history.edits.load(Ordering::Acquire) != 0 {
                                    return Ok(());
                                }
                                d.tick(&shared, &cfg, &dir)
                            })
                            .is_ok();
                        if !healthy {
                            d.release(&shared);
                        }
                        let dispatcher = d.dispatcher.as_ref().filter(|_| healthy);
                        let ready = shared.gateway.ready() && history.current().is_ok();
                        (shared.snapshot)(&cfg, &d.inbox, dispatcher, &mut d.tickets, ready);
                    }
                    Err(_) => {
                        history.invalidate();
                        d.release(&shared);
                    }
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
