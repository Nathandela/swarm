mod context_guard;
use super::pty;
use crate::ipc::field;
use crate::providers::{codex_proof, codex_receipt};
use crate::schedule::worker;
use crate::supervisor::runtime;
use serde_json::{Value, json};
use std::io;
use std::net::Shutdown;
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{
    Error, Message, WebSocket, client::client_with_config, protocol::WebSocketConfig,
};

/// How long the shim waits for `thread/resume` to prove the exact idle source thread. Large
/// threads took 17-40 s to resume (beads swarm-kce).
const RESUME_PROOF: Duration = Duration::from_secs(60);

pub(super) struct Backend {
    child: Option<Child>,
}

#[derive(Debug)]
pub(super) struct ContainmentUnknown(std::io::Error);

impl std::fmt::Display for ContainmentUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Codex App Server stop is unconfirmed: {}", self.0)
    }
}
impl std::error::Error for ContainmentUnknown {}

impl Backend {
    pub(super) fn shutdown(&mut self) -> io::Result<()> {
        if let Some(child) = self.child.as_ref() {
            pty::signal_group(child, libc::SIGKILL)
                .map_err(|e| io::Error::other(ContainmentUnknown(e)))?;
            self.child
                .take()
                .expect("owned app-server")
                .wait()
                .map_err(|e| io::Error::other(ContainmentUnknown(e)))?;
        }
        Ok(())
    }
}

impl Backend {
    /// The app-server's PID, recorded so a crashed shim's thread stays held while it runs.
    pub(super) fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

pub(super) struct Channel {
    pub endpoint: String,
    connection: WebSocket<UnixStream>,
    pid: u32,
    birth: u64,
    user_agent: String,
    restored: Option<Observation>,
    clean_start: bool,
}

#[derive(Debug)]
pub(super) struct MissingRollout {
    pub(super) pid: u32,
    pub(super) birth: u64,
}

impl std::fmt::Display for MissingRollout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Codex refused to resume the missing rollout")
    }
}
impl std::error::Error for MissingRollout {}

fn missing_rollout(frame: &Value, thread: &str) -> bool {
    frame["id"] == 2
        && frame["error"]
            == json!({"code":-32600,"message":format!("no rollout found for thread id {thread}")})
        && frame.as_object().is_some_and(|fields| {
            fields.len() == 2 || fields.len() == 3 && frame["jsonrpc"] == "2.0"
        })
}

impl Channel {
    pub(super) fn prove_saved_thread(&mut self, thread: &str, cwd: &Path) -> io::Result<()> {
        send(
            &mut self.connection,
            json!({"id":2,"method":"thread/read","params":{
                "threadId":thread,"includeTurns":false,
            }}),
        )?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let Some(reply) = read(&mut self.connection)? else {
                continue;
            };
            if reply["id"] == 2 && reply["method"].is_null() {
                let saved = &reply["result"]["thread"];
                if reply.get("error").is_none()
                    && saved["id"] == thread
                    && Path::new(field(saved, "cwd"))
                        .canonicalize()
                        .is_ok_and(|path| path == cwd)
                {
                    return Ok(());
                }
                return Err(io::Error::other(
                    "current Codex login cannot read the exact original thread",
                ));
            }
        }
        Err(io::Error::other("Codex external identity proof timed out"))
    }

    fn viewer_version<'a>(&self, viewer: Option<&'a str>) -> Option<&'a str> {
        viewer.filter(|version| {
            self.user_agent
                .split(['/', ' ', '(', ')', ';', '\t'])
                .any(|part| part == *version)
        })
    }

    pub(super) fn bind_resume(
        &mut self,
        thread: &str,
        cwd: &Path,
        relocated_path: Option<&Path>,
        viewer: Option<&str>,
    ) -> io::Result<()> {
        let mut params = json!({"threadId":thread,"excludeTurns":true});
        if relocated_path.is_some() {
            params["cwd"] = json!(cwd);
        }
        send(
            &mut self.connection,
            json!({"id":2,"method":"thread/resume","params":params}),
        )?;
        let mut observation = Observation {
            thread: thread.to_owned(),
            idle: true,
            joined: true,
            ..Observation::default()
        };
        observation.viewer_version = self.viewer_version(viewer).map(str::to_owned);
        let deadline = Instant::now() + RESUME_PROOF;
        while Instant::now() < deadline {
            let Some(frame) = read(&mut self.connection)? else {
                continue;
            };
            if frame["id"] != 2 || !frame["method"].is_null() {
                self.clean_start = false;
                observation.apply(&frame, cwd);
                continue;
            }
            if self.clean_start && missing_rollout(&frame, thread) {
                return Err(io::Error::other(MissingRollout {
                    pid: self.pid,
                    birth: self.birth,
                }));
            }
            let restored = &frame["result"]["thread"];
            let live = field(restored, "cwd");
            if !frame["error"].is_null()
                || restored["id"] != thread
                || relocated_path
                    .is_some_and(|path| restored["path"].as_str().map(Path::new) != Some(path))
                || live.is_empty()
                || Path::new(live).canonicalize()?.as_path() != cwd
                || restored["status"]["type"] != "idle"
                || !observation.schedule_ready()
            {
                return Err(io::Error::other(
                    crate::supervisor::manager::IDLE_RESUME_UNPROVEN,
                ));
            }
            self.restored = Some(observation);
            return Ok(());
        }
        Err(io::Error::other("Codex native resume proof timed out"))
    }
}

pub(super) fn start(
    executable: &Path,
    cwd: &Path,
    dir: &Path,
    env: &[(String, String)],
    policy: &[String],
) -> io::Result<(Backend, Channel)> {
    start_bounded(executable, cwd, dir, env, policy, Duration::from_secs(60))
}

pub(super) fn start_bounded(
    executable: &Path,
    cwd: &Path,
    dir: &Path,
    env: &[(String, String)],
    policy: &[String],
    timeout: Duration,
) -> io::Result<(Backend, Channel)> {
    let socket = dir.join("b");
    let endpoint = format!("unix://{}", socket.display());
    let child = Command::new(executable)
        .args(["app-server", "--listen", &endpoint])
        .args(policy)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let mut backend = Backend { child: Some(child) };
    let channel = connect(
        backend.child.as_ref().expect("owned app-server"),
        &socket,
        endpoint,
        timeout,
    );
    match channel {
        Ok(channel) => Ok((backend, channel)),
        Err(e) => {
            backend.shutdown()?;
            Err(e)
        }
    }
}

fn connect(
    child: &Child,
    socket: &Path,
    endpoint: String,
    timeout: Duration,
) -> io::Result<Channel> {
    // The reference allows cold native startup to take a full minute under host I/O pressure.
    let deadline = Instant::now() + timeout;
    let stream = loop {
        match UnixStream::connect(socket) {
            Ok(stream) => {
                if runtime::peer_pid(&stream)? != child.id() {
                    return Err(io::Error::other(
                        "Codex app-server peer does not match owned child",
                    ));
                }
                break stream;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) => {}
            Err(error) => return Err(error),
        }
        if pty::child_exited(child)? {
            return Err(io::Error::other(
                "Codex app-server exited before binding its private socket",
            ));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "Codex app-server private socket startup timed out",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    };
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let bounded = WebSocketConfig::default()
        .max_message_size(Some(1024 * 1024))
        .max_frame_size(Some(1024 * 1024));
    let (mut connection, _) = client_with_config("ws://localhost/rpc", stream, Some(bounded))
        .map_err(|_| io::Error::other("Codex app-server WebSocket upgrade failed"))?;
    send(
        &mut connection,
        json!({
            "id":1,"method":"initialize","params":{"clientInfo":{"name":"swarm","title":"swarm","version":"1"},
            "capabilities":{"experimentalApi":true,"requestAttestation":false}}
        }),
    )?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut clean_start = true;
    let user_agent = loop {
        if let Some(message) = read(&mut connection)? {
            if message["id"] != 1 {
                clean_start = false;
            } else {
                if !message["result"].is_object()
                    || !message["error"].is_null()
                    || !message["method"].is_null()
                {
                    return Err(io::Error::other("Codex app-server refused to initialize"));
                }
                break field(&message["result"], "userAgent").to_owned();
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "Codex app-server initialization timed out",
            ));
        }
    };
    send(&mut connection, json!({"method":"initialized","params":{}}))?;
    connection
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(400)))?;
    connection
        .get_mut()
        .set_write_timeout(Some(Duration::from_millis(400)))?;
    let pid = child.id();
    let birth = runtime::birth(pid)?;
    Ok(Channel {
        endpoint,
        connection,
        pid,
        birth,
        user_agent,
        restored: None,
        clean_start,
    })
}

fn send(ws: &mut WebSocket<UnixStream>, message: Value) -> io::Result<()> {
    ws.send(Message::Text(message.to_string().into()))
        .map_err(|_| io::Error::other("Codex app-server write outcome is unknown"))
}

fn read(ws: &mut WebSocket<UnixStream>) -> io::Result<Option<Value>> {
    match ws.read() {
        Ok(Message::Text(message)) => {
            let mut frame: Value = serde_json::from_str(message.as_str())?;
            if frame["id"] == 2
                && frame.get("error").is_some()
                && !crate::providers::codex_context_guard::unique_keys(message.as_str())
            {
                return Err(io::Error::other("ambiguous Codex resume refusal"));
            }
            if frame["method"] == "turn/completed"
                && frame["params"]["turn"]["error"]["codexErrorInfo"] == "usageLimitExceeded"
                && !crate::providers::codex_context_guard::unique_keys(message.as_str())
            {
                return Err(io::Error::other(
                    "ambiguous Codex terminal exhaustion evidence",
                ));
            }
            let guard_evidence = matches!(
                field(&frame, "method"),
                "thread/tokenUsage/updated" | "thread/compacted"
            ) || frame["params"]["item"]["type"] == "contextCompaction";
            if guard_evidence {
                if message.len() > 64 << 10
                    || !crate::providers::codex_context_guard::unique_keys(message.as_str())
                {
                    return Ok(Some(json!({
                        "method":"swarm/guard_evidence_gap","params":{
                            "threadId":frame["params"]["threadId"],"item":frame["params"]["item"]
                        }
                    })));
                }
                if frame["jsonrpc"] == "2.0" {
                    frame.as_object_mut().unwrap().shift_remove("jsonrpc");
                }
            }
            Ok(Some(frame))
        }
        Ok(Message::Close(_)) => Err(io::Error::other("Codex app-server closed the stream")),
        Ok(_) => Ok(None),
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(None)
        }
        Err(_) => Err(io::Error::other("Codex app-server stream closed")),
    }
}

#[derive(Default)]
struct Observation {
    guard: Option<context_guard::Guard>,
    viewer_version: Option<String>,
    side_chat: Option<String>,
    first_change: Value,
    recap_seen: bool,
    proof: Option<codex_proof::Ledger>,
    thread: String,
    rollout: Value,
    turn: Option<String>,
    requests: std::collections::BTreeSet<String>,
    joined: bool,
    missing_rollout: bool,
    saw_turn: bool,
    scheduled_turn: Option<ScheduledTurn>,
    requests_unverified: bool,
    /// Server requests the observer cannot classify, held until Codex reports them resolved.
    unverified: std::collections::BTreeSet<String>,
    pilot_final: Option<Value>,
    pilot_user: Option<Value>,
    idle: bool,
    ambiguous: bool,
    opened: Value,
}

/// Holds a server request id until resolved; refuses a full set or an id that is not a number or
/// string, which the caller must then treat as permanently unverified.
fn hold(requests: &mut std::collections::BTreeSet<String>, id: &Value) -> bool {
    if requests.len() >= 128 || !(id.is_number() || id.is_string()) {
        return false;
    }
    requests.insert(id.to_string());
    true
}

impl Observation {
    // In 0.151.0 the TUI can announce a thread just before the observer can join it.
    fn retry_initial_join(&self, frame: &Value, retries: u8) -> bool {
        retries < 3
            && self.viewer_version.as_deref() == Some("0.151.0")
            && frame.get("result").is_none()
            && frame["error"] == json!({"code":-32601,"message":"list_turns is not supported yet"})
    }

    fn input_blocked(&self) -> bool {
        self.ambiguous || self.side_chat.is_some()
    }

    fn change(&mut self, id: &str, event: &str, thread: &Value) {
        if !self.ambiguous {
            let fork = field(thread, "forkedFromId");
            self.first_change = json!({
                "schema":1, "at":runtime::timestamp_now(), "viewer":self.viewer_version,
                "original":self.thread, "candidate":id, "event":event,
                "ephemeral":thread["ephemeral"].as_bool(),
                "forked_from":codex_receipt::canonical_thread(fork).then_some(fork),
                "reason":match event {
                    "thread/started" if id.is_empty() => "unknown_thread",
                    "thread/started" if fork == self.thread => "primary_fork",
                    "thread/started" => "different_thread",
                    _ => "opened_history",
                }
            });
        }
        self.ambiguous = true;
        self.idle = false;
    }

    // The primary can still be reopened after a temporary split. Without a
    // positive focus event, never send a turn or approval on its behalf.
    fn project_binding(&self, view: &mut Value) {
        if self.missing_rollout && !self.saw_turn && self.rollout.is_null() {
            view["no_rollout_before_turn"] = json!(true);
        }
        if self.recap_seen {
            view["ephemeral_system_helper"] = json!(true);
        }
        if let Some(id) = &self.side_chat {
            view["side_chat"] = json!(id);
        }
        if self.ambiguous {
            view["primary_changed"] = json!(true);
            view["opened"] = self.opened.clone();
            view["first_change"] = self.first_change.clone();
        }
    }

    fn schedule_ready(&self) -> bool {
        (self.joined || self.missing_rollout)
            && !self.input_blocked()
            && !self.unverified()
            && self.idle
            && self.turn.is_none()
            && self.requests.is_empty()
            && self.scheduled_turn.is_none()
    }

    fn quota_retirement_turn(&self) -> Option<Value> {
        if !self.joined
            || self.input_blocked()
            || self.unverified()
            || self.turn.is_some()
            || !self.requests.is_empty()
        {
            return None;
        }
        self.proof.as_ref()?.quota_retirement_turn()
    }

    fn initial_manager_name<'a>(&self, manager: &'a Value) -> Option<&'a str> {
        if manager.is_null()
            || crate::supervisor::manager::native_resume(manager).is_some()
            || self.joined
            || !self.missing_rollout
            || !self.schedule_ready()
            || !self.proof.as_ref().is_some_and(|proof| {
                proof.binding()["native_session_id"] == self.thread && proof.is_virgin()
            })
        {
            return None;
        }
        let name = field(&manager["launch"], "name").trim();
        Some(if name.is_empty() {
            "Swarm manager"
        } else {
            name
        })
    }

    fn hold_unverified(&mut self, message: &Value) {
        if !hold(&mut self.unverified, &message["id"]) {
            self.requests_unverified = true;
        }
    }

    fn unverified(&self) -> bool {
        self.requests_unverified || !self.unverified.is_empty()
    }

    fn manager_ingress_ready(&self) -> bool {
        self.joined
            && self.idle
            && !self.input_blocked()
            && !self.unverified()
            && self.requests.is_empty()
    }

    fn apply(&mut self, message: &Value, cwd: &Path) -> bool {
        let payload = &message["params"];
        let method = field(message, "method");
        if method == "thread/closed"
            && self
                .side_chat
                .as_deref()
                .is_some_and(|id| payload["threadId"] == id)
        {
            self.side_chat = None;
            return true;
        }
        if method == "thread/started" {
            let thread = &payload["thread"];
            let id = field(thread, "id");
            // Child and guardian threads share the app-server but never own the viewer.
            if !thread["source"]["subAgent"].is_null()
                || codex_receipt::canonical_thread(field(thread, "parentThreadId"))
            {
                return false;
            }
            // These two helper signatures are qualified against the native viewer.
            if self.viewer_version.as_deref() == Some("0.179.0")
                && thread["ephemeral"] == true
                && thread["source"] == "vscode"
                && codex_receipt::canonical_thread(id)
                && ["path", "parentThreadId", "attachedToThreadId"]
                    .iter()
                    .all(|key| thread.get(*key) == Some(&Value::Null))
            {
                if thread["threadSource"] == "system"
                    && thread.get("forkedFromId") == Some(&Value::Null)
                {
                    self.recap_seen = true;
                    return true;
                }
                if thread["threadSource"] == "tui_side_chat"
                    && !self.thread.is_empty()
                    && id != self.thread
                    && thread["forkedFromId"] == self.thread
                {
                    if self.side_chat.as_deref().is_some_and(|prior| prior != id) {
                        self.change(id, method, thread);
                    }
                    self.side_chat = Some(id.to_owned());
                    return true;
                }
            }
            if thread["ephemeral"] == true
                && thread["source"] == "vscode"
                && (thread["threadSource"] == "thread_title"
                    || self.viewer_version.as_deref() == Some("0.151.0")
                        && thread["threadSource"] == "system"
                        && thread["path"].is_null()
                        && thread["parentThreadId"].is_null())
            {
                return false;
            }
            if !self.thread.is_empty() && self.thread != id {
                self.change(
                    if codex_receipt::canonical_thread(id) {
                        id
                    } else {
                        ""
                    },
                    method,
                    thread,
                );
                return true;
            }
            let root = field(thread, "cwd");
            if self.thread.is_empty()
                && thread["ephemeral"] != true
                && codex_receipt::canonical_thread(id)
                && !root.is_empty()
                && std::fs::canonicalize(root).ok().as_deref() == Some(cwd)
            {
                self.thread = id.to_owned();
                self.idle = field(&thread["status"], "type") == "idle";
                return true;
            }
            return false;
        }
        // Codex may resolve an unclassified request under another thread or none.
        if method == "serverRequest/resolved"
            && self.unverified.remove(&payload["requestId"].to_string())
        {
            return true;
        }
        if self.thread.is_empty() || field(payload, "threadId") != self.thread {
            return false;
        }
        self.saw_turn |= matches!(method, "turn/started" | "turn/completed");
        let turn = field(&payload["turn"], "id");
        let parent = field(&payload["turn"], "rootTurnId");
        match method {
            "turn/started" => {
                let id = field(&payload["turn"], "id");
                if id.is_empty() || (!parent.is_empty() && parent != id) {
                    return false;
                }
                self.turn = Some(id.to_owned());
                self.idle = false;
            }
            "turn/completed" => {
                if self.turn.as_deref() != Some(turn) {
                    return false;
                }
                self.turn = None;
                self.idle = true;
            }
            "thread/status/changed" => {
                self.idle = self.turn.is_none() && field(&payload["status"], "type") == "idle";
            }
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/tool/requestUserInput" => {
                if !hold(&mut self.requests, &message["id"]) {
                    self.requests_unverified = true;
                }
            }
            "serverRequest/resolved" => {
                self.requests.remove(&payload["requestId"].to_string());
            }
            _ if !method.is_empty() && !message["id"].is_null() => self.hold_unverified(message),
            _ => return false,
        }
        true
    }

    fn status(&self) -> Value {
        let (turn, interaction) = if !self.requests.is_empty() {
            (
                if self.turn.is_some() {
                    "active"
                } else {
                    "idle"
                },
                "permission",
            )
        } else if self.turn.is_some() {
            ("active", "none")
        } else if self.idle {
            ("idle", "none")
        } else {
            ("unknown", "none")
        };
        let mut status = json!({"Process":"running","Turn":turn,"Interaction":interaction});
        if turn == "active" && interaction == "permission" {
            status["Attention"] = json!(true);
        }
        status
    }
}

pub(super) enum Action {
    Send(SemanticAction),
    ReapSchedule {
        request: Value,
        not_after: Instant,
        answer: SyncSender<io::Result<()>>,
    },
    ParkQuota {
        request: Value,
        not_after: Instant,
        answer: SyncSender<io::Result<()>>,
    },
}

pub(super) struct SemanticAction {
    pub operation: String,
    pub session: String,
    pub text: String,
    pub schedule_attempt: Option<String>,
    pub composer: Value,
    pub enrolled: Value,
    pub not_after: Instant,
    pub answer: SyncSender<io::Result<Value>>,
}

struct SemanticTarget<'a> {
    dir: &'a Path,
    schedule: Option<&'a worker::Binding>,
    token: &'a str,
    manager: &'a Value,
    state: Option<&'a super::State>,
    cwd: &'a Path,
}

fn persist_observation(observation: &mut Observation, target: &SemanticTarget<'_>) {
    let changed = target.dir.join("codex-thread-changed.json");
    if observation.ambiguous
        && !changed.exists()
        && let Err(err) = runtime::write_json(
            &changed,
            &json!({"token":target.token, "primary_changed":true}),
        )
    {
        eprintln!("shim: cannot record Codex conversation change: {err}");
    }
    if observation.rollout.is_null()
        && observation.joined
        && !observation.input_blocked()
        && target.schedule.is_none()
        && target.manager.is_null()
        && let Ok(profile) = runtime::read_json(&target.dir.join("codex-profile.json"))
        && profile["token"] == target.token
        && let Ok(meta) = runtime::read_json(&target.dir.join("session.json"))
        && meta["token"] == target.token
        && let Ok(rollout) = crate::providers::codex_continuity::retained_rollout(
            Path::new(field(&profile["profile"], "native_home")),
            target.cwd,
            &observation.thread,
            &meta["codex_resume"],
        )
    {
        observation.rollout = rollout;
    }
    let mut view = json!({
        "token":target.token, "conversation_id":observation.thread, "status":observation.status(),
        "rollout":observation.rollout,
        "backend_available":!observation.input_blocked(), "requests_available":observation.joined && !observation.input_blocked() && !observation.unverified(),
        "schedule_ready":target.schedule.is_some() && observation.schedule_ready(),
        "manager_quota_turn":observation.quota_retirement_turn(),
        "manager_ingress_ready": observation.manager_ingress_ready(),
    });
    observation.project_binding(&mut view);
    if let Some(guard) = &observation.guard {
        view["context_guard"] = guard.view();
    }
    if let Some(state) = target.state
        && let Err(error) = super::manager_terminal::observe(state, &view)
    {
        eprintln!("shim: cannot persist Codex observation: {error}");
    }
}

fn capture_history(observation: &mut Observation, message: &Value, target: &SemanticTarget<'_>) {
    if observation.ambiguous || !target.manager.is_null() || target.schedule.is_some() {
        return;
    }
    let params = &message["params"];
    if observation.thread.is_empty() || params["threadId"] != observation.thread {
        return;
    }
    let item = &params["item"];
    let text_item = |kind, text: &str| {
        (!text.is_empty() && text.len() <= 4096).then(|| {
            json!({
                "kind":kind,"status":"completed","text":text,"turn_id":observation.turn,
            })
        })
    };
    let turn = field(&params["turn"], "id");
    let root = field(&params["turn"], "rootTurnId");
    let active = |candidate: &Value| {
        observation
            .turn
            .as_deref()
            .is_some_and(|id| candidate == id)
    };
    match field(message, "method") {
        "turn/started"
            if !turn.is_empty()
                && observation.turn.as_deref() != Some(turn)
                && (root.is_empty() || root == turn) =>
        {
            observation.pilot_final = None;
            observation.pilot_user = None;
        }
        "item/completed" if active(&params["turnId"]) => match field(item, "type") {
            "userMessage" => {
                let Some(parts) = item["content"].as_array() else {
                    return;
                };
                if parts.len() == 1 && parts[0]["type"] == "text" {
                    observation.pilot_user = text_item("user_message", field(&parts[0], "text"));
                }
            }
            "agentMessage" if item["phase"].is_null() || item["phase"] == "final_answer" => {
                observation.pilot_final = text_item("agent_message", field(item, "text"));
            }
            _ => {}
        },
        "turn/completed" if active(&params["turn"]["id"]) => {
            let user = observation.pilot_user.take();
            let reply = observation
                .pilot_final
                .take()
                .filter(|_| params["turn"]["status"] == "completed");
            for item in user.into_iter().chain(reply) {
                let _ = super::capture_pilot_item(target.dir, target.token, item);
            }
        }
        _ => {}
    }
}

fn backfill_initial_history(observation: &Observation, target: &SemanticTarget<'_>) {
    if observation.ambiguous
        || !target.manager.is_null()
        || target.schedule.is_some()
        || observation.rollout.is_null()
        || target
            .dir
            .join("pilot-replies.json")
            .symlink_metadata()
            .is_ok()
    {
        return;
    }
    if let Ok(items) = crate::providers::codex_continuity::initial_history(
        &observation.rollout,
        &observation.thread,
    ) {
        for item in items {
            if super::capture_pilot_item(target.dir, target.token, item).is_err() {
                break;
            }
        }
    }
}

fn observe_frame(observation: &mut Observation, message: &Value, target: &SemanticTarget<'_>) {
    capture_history(observation, message, target);
    // A server request without thread coordinates cannot prove this manager is quiescent.
    let unscoped_request = !target.manager.is_null()
        && !field(message, "method").is_empty()
        && !message["id"].is_null()
        && field(&message["params"], "threadId").is_empty();
    if unscoped_request {
        observation.hold_unverified(message);
    }
    let mut changed = observation.apply(message, target.cwd);
    // /resume can load a thread without thread/started. Only offer a durable user root
    // from this app-server and checkout, never route live input based on a status event.
    let method = field(message, "method");
    let id = if method == "thread/started" {
        field(&message["params"]["thread"], "id")
    } else {
        field(&message["params"], "threadId")
    };
    if (method == "thread/started" && changed && observation.ambiguous
        || matches!(method, "thread/status/changed" | "thread/readState/changed"))
        && observation.side_chat.as_deref() != Some(id)
        && target.manager.is_null()
        && target.schedule.is_none()
        && !observation.thread.is_empty()
        && id != observation.thread
        && observation.opened.get(id).is_none()
        && codex_receipt::canonical_thread(id)
        && let Ok(meta) = runtime::read_json(&target.dir.join("session.json"))
        && meta["token"] == target.token
        && crate::supervisor::session::ordinary_viewer(&meta)
        && let Ok(profile) = runtime::read_json(&target.dir.join("codex-profile.json"))
        && profile["token"] == target.token
        && let Ok(rollout) = crate::providers::codex_continuity::viewer_rollout(
            Path::new(field(&profile["profile"], "native_home")),
            target.cwd,
            id,
        )
    {
        observation.change(id, method, &message["params"]["thread"]);
        observation.opened[id] = rollout;
        changed = true;
    }
    let blocked = observation.input_blocked();
    let updated = observation.guard.as_mut().is_some_and(|guard| {
        let before = guard.view();
        guard.frame(message);
        if blocked {
            guard.disconnected();
        }
        before != guard.view()
    });
    if changed || updated || unscoped_request {
        persist_observation(observation, target);
    }
}

fn finish_scheduled_turn(
    observation: &mut Observation,
    history: &Value,
    target: &SemanticTarget<'_>,
) {
    if let Some(turn) = &observation.scheduled_turn
        && let Some(result) = turn.proof(&history["result"]["thread"], &observation.thread, target)
        && runtime::write_json(&target.dir.join("schedule-finish.json"), &result).is_ok()
    {
        // A follow-up can start before this reply arrives, and only its own events may end it.
        if result["outcome"] == "completed" && observation.turn.as_deref() == Some(&turn.turn) {
            observation.turn = None;
            observation.idle = true;
        }
        observation.scheduled_turn = None;
        persist_observation(observation, target);
    }
}

fn bind_manager_proof(
    observation: &mut Observation,
    target: &SemanticTarget<'_>,
    channel: &Channel,
) -> io::Result<()> {
    let manager = target.manager;
    if manager.is_null() || observation.thread.is_empty() {
        return Ok(());
    }
    if crate::supervisor::manager::native_resume(manager)
        .and_then(|resume| resume["binding"]["native_session_id"].as_str())
        .is_some_and(|expected| expected != observation.thread)
    {
        return Err(io::Error::other("manager joined a different native thread"));
    }
    if observation.proof.is_some() {
        return Ok(());
    }
    let mut binding = json!({
        "session":format!("{}/{}", field(manager,"endpoint_id"),field(manager,"session_id")),
        "session_instance":codex_receipt::instance(target.token),
        "conversation_id":manager["launch"]["manager"]["conversation_id"],
        "provider":"codex","native_session_id":observation.thread,
        "native_generation":format!("{}:{}",channel.pid,channel.birth),
        "observation_generation":codex_receipt::hash(&format!("{}:{}:{}",target.token,channel.pid,channel.birth)),
        "login_epoch":manager["account"]
    });
    if manager["late_mail"] == crate::supervisor::late_mail_peer::CAP {
        binding["late_mail"] = manager["late_mail"].clone();
    }
    let mut proof = codex_proof::Ledger::open(target.dir, &binding)?;
    if observation.manager_ingress_ready() {
        proof.observe_joined_idle()?;
    }
    runtime::write_json(
        &target.dir.join("manager-binding.json"),
        &json!({
            "binding":binding,"pid":channel.pid,"birth":channel.birth,"token":target.token
        }),
    )?;
    observation.proof = Some(proof);
    Ok(())
}

fn submit(
    ws: &mut WebSocket<UnixStream>,
    observation: &mut Observation,
    rpc: u64,
    action: &SemanticAction,
    target: &SemanticTarget<'_>,
) -> io::Result<Value> {
    let hash = if action.enrolled.is_null() {
        codex_receipt::hash(&action.text)
    } else {
        crate::discord::enrolled_worker::send_intent(&action.enrolled["action"])?
    };
    let root = target
        .dir
        .parent()
        .ok_or_else(|| io::Error::other("missing runtime root"))?;
    codex_receipt::verify_binding(
        root,
        &action.operation,
        &action.session,
        &codex_receipt::instance(target.token),
        &hash,
    )?;
    let admission = &action.composer["manager_admission"];
    let manager_nonce = (!admission.is_null()).then(|| field(admission, "nonce"));
    if let Some(record) = codex_receipt::load(
        target.dir,
        &action.operation,
        &action.session,
        target.token,
        &observation.thread,
    )? {
        if record["intent"] != hash {
            return Err(io::Error::other(
                "semantic operation is already bound to different text",
            ));
        }
        return Ok(record["receipt"].clone());
    }
    let launch = target
        .schedule
        .filter(|binding| action.schedule_attempt.as_deref() == Some(&binding.attempt_id));
    if action.schedule_attempt.is_some() && (launch.is_none() || !observation.schedule_ready()) {
        return Err(io::Error::other(
            "scheduled Codex has no exact opening authority",
        ));
    }
    if observation.thread.is_empty()
        || observation.input_blocked()
        || !(observation.joined
            || launch.is_some() && observation.missing_rollout && manager_nonce.is_none())
        || observation.unverified()
        || !observation.idle
        || observation.turn.is_some()
        || !observation.requests.is_empty()
    {
        return Err(io::Error::other(
            "Codex has no confirmed idle native thread",
        ));
    }
    if Instant::now() >= action.not_after {
        return Err(io::Error::other(
            "semantic authority expired before dispatch",
        ));
    }
    let _manager_effect = manager_nonce
        .map(|_| crate::discord::lock_manager_mail_effect(target.manager))
        .transpose()?;
    let mut late_intent = None;
    if let Some(nonce) = manager_nonce {
        let proof = observation
            .proof
            .as_mut()
            .ok_or_else(|| io::Error::other("manager observer custody is unavailable"))?;
        if admission["binding"] != *proof.binding() {
            return Err(io::Error::other(
                "manager admission has the wrong observation generation",
            ));
        }
        let external = admission["expected_external_input"]
            .as_u64()
            .ok_or_else(|| io::Error::other("manager admission lacks external input evidence"))?;
        if let Err(error) = crate::discord::verify_bound_connector_input(
            target.manager,
            &action.operation,
            &action.composer,
            root.parent(),
        ) {
            return codex_receipt::reject_voice(
                error,
                target.dir,
                proof,
                &action.operation,
                &action.composer,
                None,
            );
        }
        if let Some(wake) = crate::discord::late_mail::wake_intent(
            target.manager,
            &action.operation,
            &action.composer,
        )? {
            let supervisor = root
                .parent()
                .ok_or_else(|| io::Error::other("missing late supervisor root"))?;
            let intent = crate::discord::late_mail::native_intent(
                &action.operation,
                &action.composer,
                &wake,
            );
            if crate::discord::late_mail::read_native_intent(target.dir, &action.operation)?
                .is_some()
            {
                return Err(io::Error::other("late semantic operation already prepared"));
            }
            crate::discord::late_mail::save_native_intent(target.dir, &action.operation, &intent)?;
            crate::supervisor::mail_store::late::hold(
                supervisor,
                &wake["binding"],
                field(&wake, "id"),
                &action.operation,
            )?;
            late_intent = Some(intent);
        }
        if !proof.prepare(&action.operation, nonce, &action.text, external)?
            && action.composer["origin"]["voice"].is_object()
        {
            return Err(io::Error::other("voice input was already prepared"));
        }
    }
    let _enrolled = if action.enrolled.is_null() {
        None
    } else {
        if manager_nonce.is_some() || launch.is_some() {
            return Err(io::Error::other(
                "unrelated native scopes cannot be combined",
            ));
        }
        let lock = crate::discord::enrolled_worker::authority::guard(
            target.dir,
            target.cwd,
            target.token,
            &action.operation,
            &action.composer,
            &action.enrolled,
        )?;
        if Instant::now() >= action.not_after
            || action.composer["text"] != action.text
            || action.composer["session"] != action.session
        {
            return Err(io::Error::other(
                "enrolled worker send expired before dispatch",
            ));
        }
        Some(lock)
    };
    let enrolled_input = _enrolled
        .as_ref()
        .map(|_| codex_receipt::hash(&action.operation));
    let mut receipt = json!({
        "session":action.session,"session_instance":codex_receipt::instance(target.token),
        "operation_id":action.operation,"native_session_id":observation.thread,
        "agent":"codex","state":"outcome_unknown",
    });
    if enrolled_input.is_some() {
        receipt["origin"] =
            action.enrolled["action"]["source_anchor"]["composer"]["origin"].clone();
    }
    codex_receipt::fence(
        target.dir,
        &action.operation,
        &action.session,
        target.token,
        &observation.thread,
    )?;
    codex_receipt::save(target.dir, &action.operation, &hash, &receipt)?;
    if Instant::now() >= action.not_after {
        return Ok(receipt);
    }
    if manager_nonce.is_some() {
        if let Err(error) = crate::discord::verify_prepared_connector_input(
            target.manager,
            &action.operation,
            &action.composer,
            root.parent(),
            target.dir,
        ) {
            return codex_receipt::reject_voice(
                error,
                target.dir,
                observation
                    .proof
                    .as_mut()
                    .ok_or_else(|| io::Error::other("missing manager proof"))?,
                &action.operation,
                &action.composer,
                Some(&receipt),
            );
        }
        if action.composer["text"] != action.text || action.composer["session"] != action.session {
            return Err(io::Error::other(
                "manager shim input differs from the authorized composer",
            ));
        }
    }
    let mut params = json!({"threadId":observation.thread,
        "input":[{"type":"text","text":action.text,"text_elements":[]}]});
    if let Some(binding) = launch {
        worker::codex_turn(&binding.authority, target.cwd, &mut params);
    }
    if let Some(nonce) = manager_nonce.or(enrolled_input.as_deref()) {
        params["clientUserMessageId"] = json!(nonce);
    }
    if let Some(mut intent) = late_intent {
        let _writer = crate::discord::late_mail::handoff_lock(target.manager)?;
        let supervisor = root
            .parent()
            .ok_or_else(|| io::Error::other("missing late supervisor root"))?;
        if Instant::now() >= action.not_after
            || crate::discord::late_mail::invalidation_pending(
                target.manager,
                supervisor,
                &intent["wake"],
            )?
        {
            return Ok(receipt);
        }
        crate::discord::verify_prepared_connector_input(
            target.manager,
            &action.operation,
            &action.composer,
            Some(supervisor),
            target.dir,
        )?;
        intent["effect"] = json!(true);
        crate::discord::late_mail::save_native_intent(target.dir, &action.operation, &intent)?;
    }
    if let Some(guard) = observation.guard.as_mut() {
        guard.owner_input();
    }
    observation.idle = false;
    if send(ws, json!({"id":rpc,"method":"turn/start","params":params})).is_err() {
        // Prevent a prepared frame from flushing on a later read after the caller's authority ends.
        let _ = ws.get_ref().shutdown(Shutdown::Both);
        return Ok(receipt);
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        let Ok(message) = read(ws) else { break };
        let Some(message) = message else { continue };
        if message["id"] != rpc || !message["method"].is_null() {
            if let Some(proof) = observation.proof.as_mut() {
                proof.observe(&message)?;
            }
            observe_frame(observation, &message, target);
            continue;
        }
        if message["result"].is_null() && message["error"]["code"].is_i64() {
            receipt["state"] = json!("rejected");
            observation.idle = false;
        } else if message["error"].is_null() {
            let turn = field(&message["result"]["turn"], "id");
            if !turn.is_empty() && turn.len() <= 128 && !turn.chars().any(char::is_control) {
                receipt["state"] = json!("native_accepted");
                receipt["native_turn_id"] = json!(turn);
                if let Some(input) = enrolled_input.as_deref() {
                    receipt["native_input_id"] = json!(input);
                }
                observation.turn = Some(turn.into());
                if let Some(binding) = launch {
                    observation.scheduled_turn = Some(ScheduledTurn {
                        attempt: binding.attempt_id.clone(),
                        operation: action.operation.clone(),
                        turn: turn.into(),
                    });
                }
            }
        }
        codex_receipt::save(target.dir, &action.operation, &hash, &receipt)?;
        return Ok(receipt);
    }
    Ok(receipt)
}

struct ScheduledTurn {
    attempt: String,
    operation: String,
    turn: String,
}

impl ScheduledTurn {
    fn proof(&self, thread: &Value, id: &str, target: &SemanticTarget<'_>) -> Option<Value> {
        if field(thread, "id") != id
            || !codex_receipt::canonical_thread(id)
            || std::fs::canonicalize(field(thread, "cwd")).ok().as_deref() != Some(target.cwd)
        {
            return None;
        }
        let turn = thread["turns"]
            .as_array()?
            .iter()
            .find(|turn| turn["id"] == self.turn)?;
        if !field(turn, "rootTurnId").is_empty() && turn["rootTurnId"] != self.turn {
            return None;
        }
        let mut proof = json!({"token":target.token,"thread":id,"turn":self.turn,
            "attempt":self.attempt,"operation":self.operation});
        match field(turn, "status") {
            "failed" if turn["error"]["codexErrorInfo"] == "usageLimitExceeded" => {
                proof["outcome"] = json!("usageLimitExceeded");
            }
            "completed" if turn["itemsView"].is_null() || turn["itemsView"] == "full" => {
                let mut messages = turn["items"]
                    .as_array()?
                    .iter()
                    .rev()
                    .filter(|item| item["type"] == "agentMessage");
                let latest = messages.next()?;
                let last = if latest["phase"].is_null() || latest["phase"] == "final_answer" {
                    latest
                } else {
                    messages.find(|item| item["phase"] == "final_answer")?
                };
                let text = field(last, "text");
                let id = field(last, "id");
                if id.is_empty() || id.len() > 128 || text.is_empty() || text.len() > 64 * 1024 {
                    return None;
                }
                proof["outcome"] = json!("completed");
                proof["item"] = json!(id);
                proof["text"] = json!(text);
            }
            _ => return None,
        }
        Some(proof)
    }
}

pub(super) fn observe(
    mut channel: Channel,
    state: std::sync::Arc<super::State>,
    actions: Receiver<Action>,
    manager: Value,
    guard_version: Option<String>,
) {
    let dir = &state.dir;
    let token = &state.token;
    let cwd = &state.working_dir;
    let resumed = channel.restored.is_some();
    let mut observation = channel.restored.take().unwrap_or_default();
    let target = SemanticTarget {
        cwd,
        dir,
        token,
        schedule: state.schedule.as_ref(),
        manager: &manager,
        state: Some(&state),
    };
    if resumed {
        if bind_manager_proof(&mut observation, &target, &channel).is_err() {
            return;
        }
        persist_observation(&mut observation, &target);
    }
    let mut serial = 10;
    enum JoinRequest {
        Resume,
        SetName,
    }
    let mut join = None;
    let mut tried_manager_name = false;
    let mut history = None;
    let mut next_history = Instant::now();
    let mut next_join = Some(Instant::now());
    let mut join_retries = 0;
    let mut quiet = false;
    let viewer = channel.viewer_version(guard_version.as_deref());
    observation.viewer_version = viewer.map(str::to_owned);
    let guard_version = viewer.filter(|version| {
        crate::providers::codex_context_guard::support(version)
            != crate::providers::codex_context_guard::Support::Unsupported
    });
    loop {
        if observation.guard.is_none()
            && let Some(version) = &guard_version
            && !observation.thread.is_empty()
        {
            observation.guard =
                context_guard::Guard::bind(state.clone(), &observation.thread, version, &channel);
            persist_observation(&mut observation, &target);
        }

        if !observation.thread.is_empty()
            && !observation.input_blocked()
            && !observation.joined
            && join.is_none()
            && next_join.is_some_and(|at| Instant::now() >= at)
        {
            serial += 1;
            if send(&mut channel.connection,json!({
                "id":serial,"method":"thread/resume","params":{"threadId":observation.thread,"excludeTurns":true}
            })).is_err() { break; }
            join = Some((
                serial,
                Instant::now() + Duration::from_secs(3),
                JoinRequest::Resume,
            ));
        }
        if join
            .as_ref()
            .is_some_and(|(_, deadline, _)| Instant::now() >= *deadline)
        {
            join = None;
            next_join = None;
        }
        if history.is_some_and(|(_, deadline)| Instant::now() >= deadline) {
            history = None;
        }
        if observation.scheduled_turn.is_some()
            && !observation.input_blocked()
            && history.is_none()
            && Instant::now() >= next_history
        {
            serial += 1;
            if send(&mut channel.connection, json!({
                "id":serial,"method":"thread/read","params":{"threadId":observation.thread,"includeTurns":true},
            })).is_err() { break; }
            history = Some((serial, Instant::now() + Duration::from_secs(3)));
            next_history = Instant::now() + Duration::from_secs(1);
        }
        if quiet && let Ok(action) = actions.try_recv() {
            match action {
                Action::Send(action) => {
                    serial += 1;
                    let result = super::schedule_reap::require_open(&state).and_then(|()| {
                        submit(
                            &mut channel.connection,
                            &mut observation,
                            serial,
                            &action,
                            &target,
                        )
                    });
                    let _ = action.answer.send(result);
                }
                Action::ReapSchedule {
                    request,
                    not_after,
                    answer,
                } => {
                    let idle = Instant::now() < not_after && observation.schedule_ready();
                    let _ = answer.send(super::schedule_reap::claim(&state, &request, idle));
                }
                Action::ParkQuota {
                    request,
                    not_after,
                    answer,
                } => {
                    let result = (|| {
                        let control = state
                            .control
                            .try_lock()
                            .map_err(|_| io::Error::other("manager terminal is busy"))?;
                        let _effect = crate::discord::lock_manager_mail_effect(&manager)?;
                        super::manager_park_authority(&state, *control != 0, &request)?;
                        if Instant::now() >= not_after
                            || state.terminal_input.load(super::Ordering::Acquire)
                            || state.context_guard_busy.load(super::Ordering::Acquire)
                            || observation
                                .proof
                                .as_ref()
                                .is_none_or(|proof| proof.binding() != &request["binding"])
                            || observation.quota_retirement_turn().as_ref()
                                != Some(&request["expected_turn"])
                        {
                            return Err(io::Error::other(
                                "Codex quota retirement lost native custody",
                            ));
                        }
                        crate::supervisor::manager::ambient_codex_account(&manager)?;
                        super::claim_manager_park(&state, &request)
                    })();
                    let claimed = result.is_ok();
                    let _ = answer.send(result);
                    if claimed {
                        break;
                    }
                }
            }
        }
        if quiet && let Some(mut guard) = observation.guard.take() {
            let before = guard.view();
            let result = guard.tick(&mut channel, &observation, &mut serial);
            let changed = before != guard.view();
            observation.guard = Some(guard);
            if changed {
                persist_observation(&mut observation, &target);
            }
            if result.is_err() {
                break;
            }
        }
        let reading = Instant::now();
        match read(&mut channel.connection) {
            Ok(Some(message)) => {
                quiet = false;
                if history.is_some_and(|(id, _)| message["id"] == id) && message["method"].is_null()
                {
                    history = None;
                    finish_scheduled_turn(&mut observation, &message, &target);
                } else if join.as_ref().is_some_and(|(id, _, _)| message["id"] == *id)
                    && message["method"].is_null()
                {
                    let (_, _, request) = join.take().expect("matched native join request");
                    if matches!(request, JoinRequest::SetName) {
                        next_join = (message["error"].is_null()
                            && message["result"]
                                .as_object()
                                .is_some_and(|result| result.is_empty())
                            && !observation.input_blocked())
                        .then(Instant::now);
                    } else if message["error"].is_null()
                        && field(&message["result"]["thread"], "id") == observation.thread
                    {
                        observation.joined = true;
                        observation.missing_rollout = false;
                        observation.idle = observation.turn.is_none()
                            && field(&message["result"]["thread"]["status"], "type") == "idle";
                        persist_observation(&mut observation, &target);
                        backfill_initial_history(&observation, &target);
                    } else if message["result"].is_null()
                        && message["error"]["code"] == -32600
                        && field(&message["error"], "message")
                            == format!("no rollout found for thread id {}", observation.thread)
                    {
                        observation.missing_rollout = true;
                        next_join = Some(Instant::now() + Duration::from_secs(1));
                        if !tried_manager_name
                            && let Some(name) = observation.initial_manager_name(&manager)
                        {
                            // Naming persists the virgin TUI thread so this client can subscribe.
                            tried_manager_name = true;
                            serial += 1;
                            if send(
                                &mut channel.connection,
                                json!({
                                    "id":serial,"method":"thread/name/set",
                                    "params":{"threadId":observation.thread,"name":name}
                                }),
                            )
                            .is_err()
                            {
                                break;
                            }
                            join = Some((
                                serial,
                                Instant::now() + Duration::from_secs(3),
                                JoinRequest::SetName,
                            ));
                        }
                        persist_observation(&mut observation, &target);
                    } else if observation.retry_initial_join(&message, join_retries) {
                        join_retries += 1;
                        next_join = Some(Instant::now() + Duration::from_secs(1));
                    } else {
                        next_join = None;
                    }
                } else {
                    let quota_before = observation.quota_retirement_turn();
                    observe_frame(&mut observation, &message, &target);
                    if bind_manager_proof(&mut observation, &target, &channel).is_err()
                        || observation
                            .proof
                            .as_mut()
                            .is_some_and(|proof| proof.observe(&message).is_err())
                    {
                        break;
                    }
                    if observation.quota_retirement_turn() != quota_before {
                        persist_observation(&mut observation, &target);
                    }
                }
            }
            Ok(None) => {
                quiet = reading.elapsed() >= Duration::from_millis(350);
            }
            Err(_) => break,
        }
    }
    let mut terminal = json!({
        "token":token,"conversation_id":observation.thread,"rollout":observation.rollout,
        "status":{"Process":"running","Turn":"unknown","Interaction":"none"},
        "last_status":observation.status(),
        "last_requests_verified":observation.joined && !observation.input_blocked() && !observation.unverified(),
        "backend_available":false,
    });
    observation.project_binding(&mut terminal);
    if let Some(guard) = observation.guard.as_mut() {
        guard.disconnected();
        terminal["context_guard"] = guard.view();
    }
    let _ = runtime::write_json(&dir.join("observation.json"), &terminal);
    let _ = channel.connection.get_ref().shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_withdrawal_before_or_after_prepare_never_sends_turn_start() -> io::Result<()> {
        use std::io::{Read, Write};
        for prepared in [false, true] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            let dir = root.join("session");
            let (manager, composer, operation) = codex_receipt::voice_fixture(&root, "codex")?;
            let admission = &composer["manager_admission"];
            let binding = &admission["binding"];
            let native = field(binding, "native_session_id");
            let nonce = field(admission, "nonce");
            let session = field(&composer, "session");
            let mut observation = Observation {
                joined: true,
                idle: true,
                thread: native.into(),
                proof: Some(codex_proof::Ledger::open(&dir, binding)?),
                ..Default::default()
            };
            let target = SemanticTarget {
                dir: &dir,
                manager: &manager,
                token: "fixture",
                schedule: None,
                state: None,
                cwd: &root,
            };
            let (a, b) = UnixStream::pair()?;
            let peer = thread::spawn(move || tungstenite::accept(b).unwrap());
            let (mut ws, _) = tungstenite::client("ws://fixture.invalid", a).unwrap();
            let peer = peer.join().unwrap();
            let action = SemanticAction {
                operation: operation.clone(),
                session: session.into(),
                text: "hello".into(),
                schedule_attempt: None,
                composer: composer.clone(),
                enrolled: Value::Null,
                answer: std::sync::mpsc::sync_channel(1).0,
                not_after: Instant::now() + Duration::from_secs(5),
            };
            if prepared {
                let listener = runtime::bind(&root.join("call-auth.sock"))?;
                // The first exact check succeeds. The call ends before the second.
                thread::spawn(move || {
                    let (mut peer, _) = listener.accept().unwrap();
                    let mut body = Vec::new();
                    peer.read_to_end(&mut body).unwrap();
                    drop(listener);
                    peer.write_all(b"y").unwrap();
                });
            }
            let _lost_reply = submit(&mut ws, &mut observation, 7, &action, &target)?;
            assert!(observation.idle);
            assert_eq!(dir.join("semantic/pending.json").try_exists()?, prepared);
            let stored =
                codex_receipt::load(&dir, &operation, session, "fixture", native)?.unwrap();
            let status =
                codex_proof::input_status(&codex_proof::Ledger::snapshot(&dir, binding)?, nonce);
            assert!(codex_receipt::exact_voice_rejection(
                &operation,
                &composer,
                &stored["receipt"],
                &status
            )?);
            assert_eq!(
                submit(&mut ws, &mut observation, 8, &action, &target)?,
                stored["receipt"]
            );
            peer.get_ref().set_nonblocking(true)?;
            assert_eq!(
                peer.get_ref().read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            codex_receipt::fence(
                &dir,
                &codex_receipt::operation()?,
                session,
                "fixture",
                native,
            )?;
            std::fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn initial_observer_join_retries_only_the_transient_151_reply() {
        let mut observation = Observation::default();
        let mut frame =
            json!({"id":11,"error":{"code":-32601,"message":"list_turns is not supported yet"}});
        for version in [None, Some("0.179.0"), Some("0.151.0-dev")] {
            observation.viewer_version = version.map(str::to_owned);
            assert!(!observation.retry_initial_join(&frame, 0));
        }
        observation.viewer_version = Some("0.151.0".into());
        assert!(observation.retry_initial_join(&frame, 2));
        assert!(!observation.retry_initial_join(&frame, 3));
        assert!(!observation.joined && !observation.missing_rollout);
        frame["error"]["code"] = json!(-32600);
        assert!(!observation.retry_initial_join(&frame, 0));
        frame["error"]["code"] = json!(-32601);
        frame["result"] = json!({});
        assert!(!observation.retry_initial_join(&frame, 0));
    }

    #[test]
    fn only_an_exact_uncontested_missing_rollout_is_a_resume_refusal() {
        let id = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let exact = json!({"id":2,"error":{"code":-32600,"message":format!("no rollout found for thread id {id}")}});
        for (extra, reply, expected) in [
            (None, exact.to_string(), true),
            (
                Some(json!({"method":"turn/started","params":{"threadId":id,"turn":{"id":"t"}}})),
                exact.to_string(),
                false,
            ),
            (None, exact.to_string().replace(id, "other"), false),
            (None, exact.to_string().replace("-32600", "-32603"), false),
            (
                None,
                exact.to_string().replace("\"id\":2", "\"id\":1,\"id\":2"),
                false,
            ),
            (
                None,
                json!({"id":2,"result":{"thread":{"id":"wrong"}}}).to_string(),
                false,
            ),
            (
                None,
                json!({"id":2,"error":exact["error"],"result":null}).to_string(),
                false,
            ),
            (None, String::new(), false),
        ] {
            let (a, b) = UnixStream::pair().unwrap();
            let peer = thread::spawn(move || {
                let mut socket = tungstenite::accept(b).unwrap();
                let _ = socket.read().unwrap();
                if let Some(event) = extra {
                    send(&mut socket, event).unwrap();
                }
                if !reply.is_empty() {
                    socket.send(Message::Text(reply.into())).unwrap();
                }
            });
            let (connection, _) = tungstenite::client("ws://fixture.invalid", a).unwrap();
            let mut channel = Channel {
                connection,
                pid: 123,
                birth: 1,
                endpoint: String::new(),
                user_agent: String::new(),
                restored: None,
                clean_start: true,
            };
            let error = channel
                .bind_resume(id, Path::new("/"), None, None)
                .unwrap_err();
            assert_eq!(
                error.get_ref().is_some_and(|e| e.is::<MissingRollout>()),
                expected,
                "{error}"
            );
            peer.join().unwrap();
        }
    }

    /// A caller must never give up while a successor may still start: the shim's resume proof
    /// fits inside the daemon's readiness wait, which fits inside the client launch timeout.
    #[test]
    fn native_resume_deadlines_nest_and_cover_large_threads() {
        use crate::supervisor::session::NATIVE_READY;
        assert!(RESUME_PROOF > Duration::from_secs(40), "{RESUME_PROOF:?}");
        assert!(RESUME_PROOF < NATIVE_READY);
        for agent in ["codex", "claude"] {
            assert!(NATIVE_READY < crate::ipc::resume_timeout(agent));
        }
    }

    #[test]
    fn scheduled_finish_is_bound_to_native_root_turn_and_last_assistant_item() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let id = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let target = SemanticTarget {
            cwd: &cwd,
            dir: &cwd,
            token: "fixture",
            schedule: None,
            manager: &Value::Null,
            state: None,
        };
        let turn = ScheduledTurn {
            attempt: "attempt".into(),
            operation: "operation".into(),
            turn: "owned".into(),
        };
        let mut thread = json!({"id":id,"cwd":cwd,"turns":[{
            "id":"owned","rootTurnId":"different","status":"completed","itemsView":"full",
            "items":[{"type":"agentMessage","id":"earlier","text":"First result"},
                {"type":"agentMessage","id":"latest","text":"Corrected result"},
                {"type":"mcpToolCall","id":"receipt","text":"First result"}],
        }]});
        assert!(turn.proof(&thread, id, &target).is_none());
        thread["turns"][0]["rootTurnId"] = json!("owned");
        assert_eq!(
            turn.proof(&thread, id, &target).unwrap()["text"],
            "Corrected result"
        );
        thread["turns"][0]["items"][1]["phase"] = json!("commentary");
        assert!(turn.proof(&thread, id, &target).is_none());
        thread["turns"][0]["items"][0]["phase"] = json!("partial_answer");
        assert!(turn.proof(&thread, id, &target).is_none());
        thread["turns"][0]["items"][1]["phase"] = json!("final_answer");
        assert_eq!(
            turn.proof(&thread, id, &target).unwrap()["text"],
            "Corrected result"
        );
        thread["turns"][0]["itemsView"] = json!("summary");
        assert!(turn.proof(&thread, id, &target).is_none());
        thread["turns"][0]["status"] = json!("failed");
        thread["turns"][0]["error"] = json!({"codexErrorInfo":"usageLimitExceeded"});
        assert_eq!(
            turn.proof(&thread, id, &target).unwrap()["outcome"],
            "usageLimitExceeded"
        );
        thread["id"] = json!("019dc0a0-6bd5-71e1-9bd7-629de956bfe5");
        assert!(turn.proof(&thread, id, &target).is_none());
    }

    #[test]
    fn late_opening_history_never_hides_a_newer_turn() -> io::Result<()> {
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let started = json!({"method":"turn/started","params":{"threadId":thread,
            "turn":{"id":"newer"}}});
        let active = json!({"method":"thread/status/changed","params":{"threadId":thread,
            "status":{"type":"active"}}});
        // The newer turn comes from a follow-up send, the terminal, or only a status change.
        // Without one, history still settles an opening turn whose completion was never seen.
        for (case, frame, newer, expected) in [
            ("send", None, Some("newer"), "active"),
            ("terminal", Some(started), Some("newer"), "active"),
            ("status", Some(active), None, "unknown"),
            ("none", None, None, "idle"),
        ] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            runtime::private_dir(&root)?;
            let root = root.canonicalize()?;
            let dir = root.join("worker");
            runtime::private_dir(&dir)?;
            let binding = worker::Binding {
                run_id: "run".into(),
                attempt_id: "attempt".into(),
                operation_id: "schedule:operation".into(),
                authority: "agent-default".into(),
            };
            let target = SemanticTarget {
                dir: &dir,
                manager: &Value::Null,
                token: "fixture",
                schedule: Some(&binding),
                state: None,
                cwd: &root,
            };
            let mut observation = joined_idle_manager(thread);
            let (a, b) = UnixStream::pair()?;
            let peer = thread::spawn(move || {
                let mut socket = tungstenite::accept(b).unwrap();
                for turn in ["opening", "newer"] {
                    let Ok(Message::Text(request)) = socket.read() else {
                        return;
                    };
                    let request: Value = serde_json::from_str(&request).unwrap();
                    assert_eq!(request["method"], "turn/start");
                    send(
                        &mut socket,
                        json!({"id":request["id"],"result":{"turn":{"id":turn}}}),
                    )
                    .unwrap();
                }
            });
            let (mut ws, _) = tungstenite::client("ws://fixture.invalid", a).unwrap();
            let mut start = |observation: &mut Observation, attempt: Option<&str>| {
                let operation = codex_receipt::operation()?;
                let instance = codex_receipt::instance("fixture");
                codex_receipt::bind(&root, &operation, "ep/worker", &instance, "hello")?;
                let action = SemanticAction {
                    operation,
                    session: "ep/worker".into(),
                    text: "hello".into(),
                    schedule_attempt: attempt.map(str::to_owned),
                    composer: Value::Null,
                    enrolled: Value::Null,
                    answer: std::sync::mpsc::sync_channel(1).0,
                    not_after: Instant::now() + Duration::from_secs(5),
                };
                let receipt = submit(&mut ws, observation, 7, &action, &target)?;
                assert_eq!(receipt["state"], "native_accepted");
                io::Result::Ok(())
            };
            start(&mut observation, Some("attempt"))?;
            if case != "none" {
                observe_frame(
                    &mut observation,
                    &json!({"method":"turn/completed","params":{"threadId":thread,
                        "turn":{"id":"opening","status":"completed"}}}),
                    &target,
                );
                assert_eq!(observation.status()["Turn"], "idle");
                assert!(observation.scheduled_turn.is_some());
            }
            if case == "send" {
                start(&mut observation, None)?;
            } else if let Some(frame) = frame {
                observe_frame(&mut observation, &frame, &target);
            }

            finish_scheduled_turn(
                &mut observation,
                &json!({"id":9,"result":{"thread":{"id":thread,"cwd":root,"turns":[{
                    "id":"opening","status":"completed","itemsView":"full",
                    "items":[{"type":"agentMessage","id":"final","text":"Finished."}]}]}}}),
                &target,
            );
            assert_eq!(observation.turn.as_deref(), newer, "{case}");
            assert_eq!(observation.status()["Turn"], expected, "{case}");
            assert_eq!(observation.schedule_ready(), expected == "idle", "{case}");
            let finish = runtime::read_json(&dir.join("schedule-finish.json"))?;
            assert_eq!(finish["text"], "Finished.", "{case}");
            drop(ws);
            peer.join().unwrap();
            std::fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    fn joined_idle_manager(thread: &str) -> Observation {
        Observation {
            thread: thread.into(),
            joined: true,
            idle: true,
            ..Observation::default()
        }
    }

    // 2026-12-09 stall: one server request the observer cannot classify latched
    // requests_unverified for the life of the shim, so owner DMs queued for hours.
    #[test]
    fn a_resolved_unclassified_thread_request_restores_manager_ingress() {
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let cwd = Path::new("/");
        let mut observation = joined_idle_manager(thread);
        observation.apply(
            &json!({"id":7,"method":"item/permissions/requestApproval","params":{"threadId":thread}}),
            cwd,
        );
        assert!(!observation.manager_ingress_ready());
        observation.apply(
            &json!({"method":"serverRequest/resolved","params":{"threadId":thread,"requestId":7}}),
            cwd,
        );
        assert!(observation.manager_ingress_ready());
    }

    #[test]
    fn a_resolved_unscoped_request_restores_manager_ingress() {
        let root =
            crate::test_temp::root().join(format!("unscoped-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let manager = json!({"launch":{"name":"Personal dispatcher"}});
        let target = SemanticTarget {
            dir: &root,
            schedule: None,
            token: "token",
            manager: &manager,
            state: None,
            cwd: Path::new("/"),
        };
        let mut observation = joined_idle_manager(thread);
        observe_frame(
            &mut observation,
            &json!({"id":"a-1","method":"attestation/generate","params":{}}),
            &target,
        );
        assert!(!observation.manager_ingress_ready());
        // Codex resolves it against whichever thread it reports, possibly none of ours.
        observe_frame(
            &mut observation,
            &json!({"method":"serverRequest/resolved","params":{"threadId":"","requestId":"a-1"}}),
            &target,
        );
        assert!(observation.manager_ingress_ready());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unclassified_requests_overflowing_or_malformed_latch_unverified() {
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let cwd = Path::new("/");
        let request = |id: Value| json!({"id":id,"method":"item/permissions/requestApproval","params":{"threadId":thread}});
        let mut observation = joined_idle_manager(thread);
        observation.apply(&request(json!({"forged":1})), cwd);
        assert!(observation.requests_unverified);
        assert!(observation.unverified.is_empty());

        let mut observation = joined_idle_manager(thread);
        for id in 0..129 {
            observation.apply(&request(json!(id)), cwd);
        }
        assert_eq!(observation.unverified.len(), 128);
        assert!(observation.requests_unverified);
    }

    #[test]
    fn unscoped_requests_overflowing_or_malformed_latch_unverified() {
        let root = crate::test_temp::root()
            .join(format!("unscoped-cap-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let manager = json!({"launch":{"name":"Personal dispatcher"}});
        let target = SemanticTarget {
            dir: &root,
            schedule: None,
            token: "token",
            manager: &manager,
            state: None,
            cwd: Path::new("/"),
        };
        let request = |id: Value| json!({"id":id,"method":"attestation/generate","params":{}});
        let mut observation = joined_idle_manager(thread);
        observe_frame(&mut observation, &request(json!([1])), &target);
        assert!(observation.requests_unverified);
        assert!(observation.unverified.is_empty());

        let mut observation = joined_idle_manager(thread);
        for id in 0..129 {
            observe_frame(&mut observation, &request(json!(id)), &target);
        }
        assert_eq!(observation.unverified.len(), 128);
        assert!(observation.requests_unverified);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn virgin_manager_requires_native_join_before_ingress() {
        let root =
            crate::test_temp::root().join(format!("virgin-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let binding = json!({"native_session_id":thread});
        let manager = json!({"launch":{"name":"Personal dispatcher"}});
        let mut observation = Observation {
            thread: thread.into(),
            idle: true,
            proof: Some(codex_proof::Ledger::open(&root, &binding).unwrap()),
            ..Observation::default()
        };
        assert_eq!(observation.initial_manager_name(&manager), None);
        observation.missing_rollout = true;
        assert!(!observation.manager_ingress_ready());
        assert!(observation.schedule_ready());
        assert_eq!(
            observation.initial_manager_name(&manager),
            Some("Personal dispatcher")
        );
        assert_eq!(
            observation.initial_manager_name(&json!({"launch":{}})),
            Some("Swarm manager")
        );
        assert_eq!(observation.initial_manager_name(&Value::Null), None);
        assert_eq!(
            observation.initial_manager_name(&json!({"resume_request":{"binding":binding}})),
            None
        );
        observation.joined = true;
        assert!(observation.manager_ingress_ready());
        assert_eq!(observation.initial_manager_name(&manager), None);

        observation.joined = false;
        observation
            .proof
            .as_mut()
            .unwrap()
            .observe(&json!({
                "method":"turn/completed","params":{"threadId":thread,
                    "turn":{"id":"exact-turn","rootTurnId":"exact-turn","status":"completed"}}
            }))
            .unwrap();
        assert_eq!(observation.initial_manager_name(&manager), None);
        assert!(!observation.manager_ingress_ready());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_fresh_successor_of_another_provider_names_its_thread() {
        let root =
            crate::test_temp::root().join(format!("switch-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let thread = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let observation = Observation {
            thread: thread.into(),
            idle: true,
            missing_rollout: true,
            proof: Some(
                codex_proof::Ledger::open(&root, &json!({"native_session_id":thread})).unwrap(),
            ),
            ..Observation::default()
        };
        let successor = |provider: &str| {
            json!({"launch":{"agent":"codex","name":"Personal dispatcher"},
                "resume_request":{"binding":{"provider":provider,"native_session_id":"previous"}}})
        };
        assert_eq!(
            observation.initial_manager_name(&successor("claude")),
            Some("Personal dispatcher")
        );
        assert_eq!(observation.initial_manager_name(&successor("codex")), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_different_primary_thread_invalidates_the_viewer() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let root = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let other = "019dc0a0-6bd5-71e1-9bd7-629de956bfe5";
        let started = |id: &str, source: Value| {
            json!({"method":"thread/started","params":{"thread":{
                "id":id, "cwd":cwd, "source":source, "status":{"type":"idle"}
            }}})
        };
        let mut native = Observation::default();
        let helper = started(other, json!({"subAgent":{"other":"guardian"}}));
        assert!(!native.apply(&helper, &cwd));
        assert!(native.thread.is_empty());
        assert!(native.apply(&started(root, json!("vscode")), &cwd));
        native.joined = true;
        let child = started(
            other,
            json!({"subAgent":{"thread_spawn":{"parent_thread_id":root,"depth":1}}}),
        );
        let mut nested = started(other, json!("vscode"));
        nested["params"]["thread"]["parentThreadId"] = json!(root);
        for event in [helper, child, nested] {
            assert!(!native.apply(&event, &cwd));
            assert!(native.schedule_ready());
            assert_eq!(native.thread, root);
        }
        assert!(native.apply(&started(other, json!("vscode")), &cwd));
        assert!(native.ambiguous);
        assert!(!native.schedule_ready());
        assert_eq!(native.thread, root);
    }

    #[test]
    fn helper_shapes_preserve_only_the_proven_primary_and_require_positive_focus() {
        let cwd = Path::new("/");
        let root = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let other = "019dc0a0-6bd5-71e1-9bd7-629de956bfe5";
        let viewer = || {
            let mut o = Observation {
                thread: root.into(),
                joined: true,
                idle: true,
                ..Default::default()
            };
            o.viewer_version = Some("0.179.0".into());
            o
        };
        let recap = json!({"method":"thread/started","params":{"thread":{"id":other,"source":"vscode",
            "threadSource":"system","path":null,"ephemeral":true,"parentThreadId":null,"attachedToThreadId":null,"forkedFromId":null}}});
        let mut before_primary = Observation {
            viewer_version: Some("0.179.0".into()),
            ..Default::default()
        };
        assert!(before_primary.apply(&recap, cwd));
        assert!(before_primary.thread.is_empty() && !before_primary.schedule_ready());
        let mut title = recap.clone();
        title["params"]["thread"]["threadSource"] = json!("thread_title");
        let mut o = viewer();
        assert!(!o.apply(&title, cwd));
        assert!(o.schedule_ready());
        let mut legacy = viewer();
        legacy.viewer_version = Some("0.151.0".into());
        assert!(!legacy.apply(&recap, cwd));
        assert!(legacy.schedule_ready());
        assert!(o.apply(&recap, cwd));
        assert!(o.recap_seen);
        assert!(o.schedule_ready());
        let mut side = recap.clone();
        side["params"]["thread"]["threadSource"] = json!("tui_side_chat");
        side["params"]["thread"]["forkedFromId"] = json!(root);
        assert!(o.apply(&side, cwd));
        assert!(!o.schedule_ready() && o.input_blocked() && !o.ambiguous);
        let close = |id: &str| json!({"method":"thread/closed","params":{"threadId":id}});
        o.apply(&close(root), cwd);
        assert!(o.input_blocked());
        assert!(o.apply(&close(other), cwd));
        assert!(o.schedule_ready() && !o.input_blocked());
        for field in [
            "id",
            "path",
            "source",
            "threadSource",
            "ephemeral",
            "parentThreadId",
            "attachedToThreadId",
            "forkedFromId",
        ] {
            let mut event = recap.clone();
            event["params"]["thread"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            let mut invalid = viewer();
            invalid.apply(&event, cwd);
            assert!(invalid.ambiguous, "{field}");
        }
        let mut unknown = viewer();
        unknown.viewer_version = None;
        unknown.apply(&recap, cwd);
        assert!(unknown.ambiguous);
        o.apply(&side, cwd);
        let mut fork = side;
        fork["params"]["thread"]["ephemeral"] = json!(false);
        assert!(o.apply(&fork, cwd));
        assert!(o.apply(&close(other), cwd));
        assert!(o.input_blocked() && o.ambiguous);
        assert_eq!(o.first_change["candidate"], other);
        assert_eq!(o.first_change["forked_from"], root);
        assert_eq!(o.first_change["viewer"], "0.179.0");
        assert_eq!(o.first_change["ephemeral"], false);
        assert_eq!(o.first_change["reason"], "primary_fork");
        let first = o.first_change.clone();
        o.apply(&recap, cwd);
        o.apply(
            &json!({"method":"thread/started","params":{"thread":{}}}),
            cwd,
        );
        assert_eq!(o.first_change, first);
        assert!(o.input_blocked());
        assert_eq!(o.thread, root);
    }

    #[test]
    fn accepts_only_bound_thread_and_turn() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let id = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let mut native = Observation::default();
        assert!(!native.apply(
            &json!({"method":"thread/started","params":{"thread":{"id":id,"cwd":"/wrong"}}}),
            &cwd
        ));
        assert!(native.apply(
            &json!({"method":"thread/started","params":{"thread":{"id":id,"cwd":cwd}}}),
            &cwd
        ));
        assert!(native.apply(
            &json!({"method":"turn/started","params":{"threadId":id,"turn":{"id":"turn"}}}),
            &cwd
        ));
        assert!(!native.apply(
            &json!({"method":"turn/completed","params":{"threadId":id,"turn":{"id":"stale"}}}),
            &cwd
        ));
        assert_eq!(native.status()["Turn"], "active");
        assert!(native.apply(&json!({"id":20,"method":"item/commandExecution/requestApproval","params":{"threadId":id}}), &cwd));
        assert_eq!(native.status()["Attention"], true);
        assert!(native.apply(
            &json!({"method":"serverRequest/resolved","params":{"threadId":id,"requestId":20}}),
            &cwd
        ));
        assert!(native.apply(
            &json!({"method":"turn/completed","params":{"threadId":id,"turn":{"id":"turn"}}}),
            &cwd
        ));
        assert_eq!(native.status()["Turn"], "idle");
        assert!(native.apply(&json!({"method":"thread/status/changed","params":{"threadId":id,"status":{"type":"active"}}}), &cwd));
        assert!(!native.idle);
    }
}
