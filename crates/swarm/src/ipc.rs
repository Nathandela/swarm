pub(crate) mod pilot;
use crate::flags::options;
use crate::providers::claude_input::ManagerHold;
mod actions;
pub(crate) mod duration;
pub(crate) mod guarded;
mod handoff;
mod message;
mod reattach;
pub(crate) mod resume;
pub(crate) mod spawn;
pub(crate) mod wire;

use crate::socket::DeadlineReader;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::env;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const VERSION: u64 = 1;
pub(crate) fn launch_timeout(agent: &str) -> Duration {
    match agent {
        "hermes" | "codex" => Duration::from_secs(100),
        "opencode" => Duration::from_secs(75),
        _ => REQUEST_TIMEOUT,
    }
}

pub(crate) fn resume_timeout(agent: &str) -> Duration {
    if agent == "claude" || agent == "claude-code" {
        Duration::from_secs(100)
    } else {
        launch_timeout(agent)
    }
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const WATCH_TIMEOUT: Duration = Duration::from_secs(600);
const EVENT_LIMIT: usize = 256;
const OBSERVATION: &str = "opencode-observation";

pub fn run(args: &[String]) -> i32 {
    let verb = args[0].as_str();
    if args == ["spawn", "--new-operation-id"] {
        return spawn::print_id().map_or_else(
            |(code, err)| {
                eprintln!("{err}");
                code
            },
            |()| 0,
        );
    }
    let caps = match verb {
        "spawn" => spawn::CAPS,
        "message" => message::CAPS,
        "reattach" => &[
            "external-resume",
            "claude-external-resume-v1",
            "claude-batch-takeover-v1",
            "context-guard-settings",
        ],
        "requests" | "decide" => &["native-requests-v1"],
        "ls" => &[OBSERVATION][..],
        "watch" => &["subscribe", OBSERVATION],
        "peek" if peek_route().is_some() => &["agy-permission-cli-v1"],
        "send" => &["agy-permission-cli-v1"],
        "handoff" | "kill" | "peek" => &[],
        _ => unreachable!(),
    };
    let path = match socket_path() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("swarm: {err}");
            return 1;
        }
    };
    let mut client = match Client::dial(&path, caps) {
        Ok(client) => client,
        Err(err) => {
            let hint = if err.kind() == io::ErrorKind::PermissionDenied {
                "the daemon socket refused this process; a Codex sandbox without network access blocks it (enable sandbox_workspace_write.network_access), or check the socket's permissions"
            } else {
                "no daemon running? start swarm first"
            };
            eprintln!("swarm: {err} ({hint})");
            return 1;
        }
    };
    let result = match verb {
        "handoff" => handoff::run(&mut client, &args[1..]),
        "spawn" => spawn::run(&mut client, &args[1..]),
        "message" => message::run(&mut client, &args[1..]),
        "requests" => message::requests(&mut client, &args[1..]),
        "reattach" => reattach::run(&mut client, &args[1..]),
        "decide" => message::decide(&mut client, &args[1..]),
        "send" => actions::send(&mut client, &args[1..]),
        "kill" => actions::kill(&mut client, &args[1..]),
        "ls" => list(&mut client, &args[1..]),
        "peek" => peek(&mut client, &args[1..]),
        "watch" => watch(&mut client, &args[1..]),
        _ => unreachable!(),
    };
    match result {
        Ok(()) => 0,
        Err((status, message)) => {
            if !message.is_empty() {
                eprintln!("{verb}: {message}");
            }
            status
        }
    }
}

pub(crate) fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn user_config_dir() -> io::Result<PathBuf> {
    let home = || env_path("HOME").ok_or_else(|| io::Error::other("HOME is undefined"));
    if cfg!(target_os = "macos") {
        Ok(home()?.join("Library/Application Support"))
    } else if let Some(xdg) = env_path("XDG_CONFIG_HOME").filter(|path| path.is_absolute()) {
        Ok(xdg)
    } else {
        Ok(home()?.join(".config"))
    }
}

pub(crate) fn state_path() -> io::Result<PathBuf> {
    if let Some(bound) = crate::upgrade::bound_go_state()? {
        return Ok(bound);
    }
    let state = if let Some(path) = env_path("SWARM_DAEMON_STATE") {
        path
    } else if let Some(path) = env_path("XDG_STATE_HOME").filter(|path| path.is_absolute()) {
        path.join("swarm/sessions")
    } else {
        env_path("HOME")
            .ok_or_else(|| io::Error::other("$HOME is not defined"))?
            .join(".local/state/swarm/sessions")
    };
    Ok(state)
}

pub(crate) fn socket_path() -> io::Result<PathBuf> {
    let state = state_path()?;
    Ok(env_path("SWARM_DAEMON_SOCK").unwrap_or_else(|| state.join("daemon.sock")))
}

#[derive(Debug)]
struct Refusal(String, bool);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Refusal {}

pub(crate) fn refused_with(err: &io::Error, detail: &str) -> bool {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<Refusal>())
        .is_some_and(|err| err.0 == detail)
}

/// The supervisor refused a launch before it took effect.
pub(crate) fn launch_refused(err: &io::Error) -> bool {
    err.get_ref()
        .and_then(|err| err.downcast_ref::<Refusal>())
        .is_some_and(|err| err.1)
}

pub(crate) struct Client {
    stream: UnixStream,
    endpoint: String,
    build_version: String,
    pushes: VecDeque<Value>,
    capabilities: Vec<String>,
    late_route: Value,
}

impl Client {
    pub(crate) fn dial(path: &Path, caps: &[&str]) -> io::Result<Self> {
        Self::dial_before(path, caps, Instant::now() + REQUEST_TIMEOUT)
    }

    pub(crate) fn dial_before(path: &Path, caps: &[&str], deadline: Instant) -> io::Result<Self> {
        let mut client = Self {
            stream: UnixStream::connect(path).map_err(|err| {
                let reason = match err.kind() {
                    io::ErrorKind::NotFound => "no such file or directory",
                    io::ErrorKind::ConnectionRefused => "connection refused",
                    io::ErrorKind::PermissionDenied => "permission denied",
                    _ => return err,
                };
                io::Error::new(
                    err.kind(),
                    format!("dial unix {}: connect: {reason}", path.display()),
                )
            })?,
            endpoint: String::new(),
            build_version: String::new(),
            pushes: VecDeque::new(),
            capabilities: Vec::new(),
            late_route: Value::Null,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        client
            .stream
            .set_write_timeout(Some(remaining.min(REQUEST_TIMEOUT)))?;
        let mut hello = json!({
            "op": "hello", "endpoint_id": "", "protocol_version": VERSION, "build_version": "dev"
        });
        if !caps.is_empty() {
            hello["capabilities"] = json!(caps);
        }
        client.send(&hello)?;
        let reply = client.receive(deadline)?;
        let op = field(&reply, "op");
        let daemon_version = reply["protocol_version"].as_i64().unwrap_or_default();
        let incompatibility = if op == "error" {
            Some(format!(
                "daemon rejected the protocol handshake (client speaks v{VERSION})"
            ))
        } else if op != "hello" || reply["protocol_version"].as_u64() != Some(VERSION) {
            Some(format!(
                "daemon speaks protocol v{daemon_version}, client v{VERSION}"
            ))
        } else {
            None
        };
        if let Some(reason) = incompatibility {
            return Err(io::Error::other(format!(
                "protocol: incompatible daemon version: {reason}; run `swarm daemon restart` (safe: your running sessions keep running and are reconnected — no live sessions are lost)"
            )));
        }
        client.endpoint = reply["endpoint_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| io::Error::other("protocol: handshake reply has no endpoint id"))?
            .to_owned();
        client.build_version = field(&reply, "build_version").to_owned();
        client.late_route = reply["late_mail_route"].clone();
        client.capabilities = reply["capabilities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| caps.contains(s))
            .map(str::to_owned)
            .collect();
        Ok(client)
    }

    pub(crate) fn send(&mut self, message: &Value) -> io::Result<()> {
        wire::write_frame(
            &mut self.stream,
            wire::CONTROL,
            &serde_json::to_vec(message)?,
        )
    }

    pub(crate) fn receive(&mut self, deadline: Instant) -> io::Result<Value> {
        let (tag, payload) = wire::read_frame(&mut DeadlineReader(&self.stream, deadline))?;
        if tag != wire::CONTROL {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol: expected a control frame",
            ));
        }
        Ok(serde_json::from_slice(&payload)?)
    }

    pub(crate) fn request(
        &mut self,
        op: &str,
        session: Option<&str>,
        expected: &str,
    ) -> io::Result<Value> {
        self.request_body(
            json!({"op": op, "session_id": session.unwrap_or_default()}),
            expected,
        )
    }

    pub(crate) fn supports(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|s| s == cap)
    }
    pub(crate) fn request_body(&mut self, message: Value, expected: &str) -> io::Result<Value> {
        let timeout = if message["op"] == "launch" {
            let launch = &message["launch"];
            let agent = field(launch, "agent");
            if launch["options"]["resume_from"].is_string()
                || launch["options"]["resume_conversation_id"].is_string()
            {
                resume_timeout(agent)
            } else {
                launch_timeout(agent)
            }
        } else {
            REQUEST_TIMEOUT
        };
        self.exchange(message, expected, timeout)
    }
    pub(crate) fn exchange(
        &mut self,
        mut message: Value,
        expected: &str,
        timeout: Duration,
    ) -> io::Result<Value> {
        if !message["launch"]["profile"].is_null() && !self.supports(crate::launch_profiles::CAP) {
            return Err(io::Error::other(
                "launch profiles require an updated daemon",
            ));
        }
        message["endpoint_id"] = json!(self.endpoint);
        if field(&message, "session_id").is_empty() {
            message
                .as_object_mut()
                .expect("owner control envelope")
                .shift_remove("session_id");
        }
        let deadline = Instant::now() + timeout;
        self.send(&message)?;
        loop {
            let reply = self.receive(deadline).map_err(|err| {
                if is_timeout(&err) {
                    io::Error::other("protocol: request timed out")
                } else if err.kind() == io::ErrorKind::UnexpectedEof {
                    io::Error::other("protocol: connection closed")
                } else {
                    err
                }
            })?;
            match field(&reply, "op") {
                "error" => {
                    let error = field(&reply, "error");
                    if message["op"] == "owner_launch"
                        && (reply["operation_id"] != message["operation_id"]
                            || reply["endpoint_id"] != self.endpoint)
                    {
                        return Err(io::Error::other("uncorrelated launch refusal"));
                    }
                    if message["op"] == "owner_launch"
                        && self.supports(crate::supervisor::session::recovery::CAP)
                        && reply["error_code"] == "existing_resume"
                        && reply["resume_from"] == message["launch"]["options"]["resume_from"]
                        && !field(&reply, "resume_from").is_empty()
                    {
                        let prior: resume::Existing =
                            serde_json::from_value(reply["existing"].clone())?;
                        if spawn::issued_at(&prior.operation_id).is_none()
                            || !prior.successor.split_once('/').is_some_and(|(ep, id)| {
                                ep == self.endpoint && crate::supervisor::runtime::valid_id(id)
                            })
                        {
                            return Err(io::Error::other("invalid prior resume receipt"));
                        }
                        return Err(io::Error::other(prior));
                    }
                    if matches!(field(&message, "op"), "launch" | "owner_launch")
                        && self.supports(resume::CAP)
                        && reply["error_code"] == resume::CAP
                        && reply["endpoint_id"] == self.endpoint
                        && reply["resume_from"] == message["launch"]["options"]["resume_from"]
                    {
                        return Err(io::Error::other(resume::Choice::decode(&reply["choice"])?));
                    }
                    if message["op"] == "manager_runtime"
                        && reply["error_code"] == ManagerHold::CODE
                    {
                        if reply["session_id"] != message["session_id"]
                            || reply["endpoint_id"] != self.endpoint
                        {
                            return Err(io::Error::other("uncorrelated Claude runtime diagnostic"));
                        }
                        return Err(io::Error::other(ManagerHold::decode(&reply)));
                    }
                    if message["op"] == "manager_runtime"
                        && reply["error_code"] == crate::shim::manager_terminal::CODE
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            Refusal(error.to_owned(), false),
                        ));
                    }
                    if message["op"] == "manager_runtime"
                        && reply["error_code"] == "temporarily_unavailable"
                    {
                        return Err(io::Error::new(io::ErrorKind::WouldBlock, error.to_owned()));
                    }
                    if message["op"] == "semantic_send"
                        && reply["error_code"] == "structured_unsupported"
                        && error.starts_with("composer_send: ")
                    {
                        return Err(io::Error::other(Refusal(
                            format!(
                                "semantic message rejected without a new effect: {error} (structured_unsupported)"
                            ),
                            false,
                        )));
                    }
                    let prefix = match field(&message, "op") {
                        "owner_launch" => Some("owner launch"),
                        "owner_launch_status" => Some("launch status"),
                        _ => None,
                    };
                    return Err(io::Error::other(Refusal(
                        match prefix {
                            Some(p) => {
                                format!("protocol: {p}: {error} ({})", field(&reply, "error_code"))
                            }
                            None => error.to_owned(),
                        },
                        field(&reply, "error_code") == "invalid_field",
                    )));
                }
                "event" | "terminal_snapshot" if self.pushes.len() < EVENT_LIMIT => {
                    self.pushes.push_back(reply);
                }
                op if op == expected => return Ok(reply),
                _ => return Err(io::Error::other("protocol: unexpected reply")),
            }
        }
    }

    pub(crate) fn push(&mut self, deadline: Instant) -> io::Result<Value> {
        match self.pushes.pop_front() {
            Some(message) => Ok(message),
            None => self.receive(deadline),
        }
    }

    pub(crate) fn build_version(&self) -> &str {
        &self.build_version
    }

    pub(crate) fn late_route(&self) -> &Value {
        &self.late_route
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn stream(&self) -> &UnixStream {
        &self.stream
    }

    pub(crate) fn has_push(&self) -> bool {
        !self.pushes.is_empty()
    }

    pub(crate) fn take_snapshot(&mut self, length: usize) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut data = Vec::new();
        while data.len() < length {
            let (tag, chunk) = wire::read_frame(&mut DeadlineReader(&self.stream, deadline))?;
            if tag != 4 || chunk.is_empty() || chunk.len() > length - data.len() {
                return Err(io::Error::other(
                    "protocol: invalid attach snapshot framing",
                ));
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    pub(crate) fn into_attach_parts(self) -> (UnixStream, String) {
        (self.stream, self.endpoint)
    }

    pub(crate) fn sessions(&mut self) -> io::Result<Vec<Value>> {
        match self.request("list", None, "list")?.get_mut("sessions") {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(rows)) => Ok(std::mem::take(rows)),
            _ => Err(io::Error::other("protocol: invalid session roster")),
        }
    }
}

#[test]
fn claude_runtime_diagnostics_only_accept_matching_safe_codes() -> io::Result<()> {
    let (stream, mut peer) = UnixStream::pair()?;
    let mut client = Client {
        stream,
        endpoint: "owner".into(),
        build_version: String::new(),
        pushes: VecDeque::new(),
        capabilities: Vec::new(),
        late_route: Value::Null,
    };
    for (session, code, reason) in [
        (
            "manager",
            "heartbeat_expired",
            Some(ManagerHold::HeartbeatExpired),
        ),
        (
            "manager",
            "private diagnostic",
            Some(ManagerHold::LedgerUnverified),
        ),
        ("other", "revoked", None),
    ] {
        let reply = json!({"op":"error","endpoint_id":"owner","session_id":session,
            "error_code":ManagerHold::CODE,"claude_hold":code,"error":"private payload"});
        wire::write_frame(&mut peer, wire::CONTROL, &serde_json::to_vec(&reply)?)?;
        let error = client
            .request("manager_runtime", Some("manager"), "manager_runtime")
            .unwrap_err();
        assert_eq!(ManagerHold::from_error(&error), reason);
        assert!(!error.to_string().contains("private"));
    }
    Ok(())
}

type CliResult = Result<(), (i32, String)>;

fn report(err: io::Error) -> (i32, String) {
    (1, err.to_string())
}

pub(crate) fn field<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn json_out(value: &Value) -> io::Result<()> {
    // Go encoding/json escapes these characters even for terminal output.
    let output = escape_json(serde_json::to_string_pretty(value)?);
    writeln!(io::stdout().lock(), "{output}")
}

pub(crate) fn escape_json(value: String) -> String {
    value
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn list(client: &mut Client, args: &[String]) -> CliResult {
    let mut as_json = false;
    options(args, &["json"], &["json"], |name, value| {
        as_json = match value {
            "1" | "t" | "T" | "true" | "TRUE" | "True" => true,
            "0" | "f" | "F" | "false" | "FALSE" | "False" => false,
            _ => {
                return Err(format!(
                    "invalid boolean value {value:?} for -{name}: parse error"
                ));
            }
        };
        Ok(())
    })
    .map_err(|error| flag_error("ls", 2, error))?;
    let mut rows = client.sessions().map_err(report)?;
    rows.retain(|row| row["roster_hidden"] != true && field(row, "superseded_by").is_empty());
    if as_json {
        return json_out(&Value::Array(rows)).map_err(report);
    }

    let mut table = vec![["ID", "AGENT", "GROUP", "NAME", "NOTE"].map(str::to_owned)];
    table.extend(rows.iter().map(|row| {
        let note = field(row, "backend_plan_error");
        [
            field(row, "id").to_owned(),
            field(row, "agent").to_owned(),
            field(row, "group").to_owned(),
            field(row, "name").to_owned(),
            if note.is_empty() {
                String::new()
            } else {
                format!("no backend: {}", note.replace(['\t', '\n'], " "))
            },
        ]
    }));
    let mut widths = [4; 4];
    for row in &table {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count() + 2);
        }
    }
    let mut output = io::stdout().lock();
    for row in table {
        for (width, cell) in widths.iter().zip(&row) {
            write!(output, "{cell:<width$}").map_err(report)?;
        }
        writeln!(output, "{}", row[4]).map_err(report)?;
    }
    Ok(())
}

fn foreground_tty(fd: std::os::fd::RawFd) -> bool {
    unsafe { libc::tcgetpgrp(fd) == libc::getpid() }
}

fn peek_route() -> Option<&'static str> {
    let fd = libc::STDOUT_FILENO;
    if foreground_tty(fd) {
        return Some("tty");
    }
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    (stat.st_mode & libc::S_IFMT == libc::S_IFIFO).then_some("pipe")
}

fn peek(client: &mut Client, args: &[String]) -> CliResult {
    let Some((id, args)) = args.split_first().filter(|(id, _)| !id.starts_with('-')) else {
        return Err((
            2,
            "need a session id first: swarm peek <session> [--lines N]".into(),
        ));
    };
    let mut count = None;
    let rest = options(args, &["lines"], &[], |name, value| {
        count = Some(
            duration::go_int(value)
                .map_err(|err| format!("invalid value {value:?} for flag -{name}: {err}"))?,
        );
        Ok(())
    })
    .map_err(|error| flag_error("peek", 2, error))?;
    if let Some(arg) = rest.first() {
        return Err((2, format!("unexpected argument {arg:?}")));
    }
    if let Some(count) = count.filter(|count| *count <= 0) {
        return Err((2, format!("--lines must be a positive count, got {count}")));
    }

    let local = id.split_once('/').map_or(id.as_str(), |(_, local)| local);
    if client.supports("agy-permission-cli-v1") {
        client.request_body(
            json!({"op":"terminal_subscribe","session_id":id,"permission_route":peek_route()}),
            "ok",
        )
    } else {
        client.request("terminal_subscribe", Some(id), "ok")
    }
    .map_err(report)?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    loop {
        let push = client.push(deadline).map_err(|err| {
            if is_timeout(&err) {
                (1, "protocol: no terminal snapshot from the daemon".into())
            } else if err.kind() == io::ErrorKind::UnexpectedEof {
                (1, "protocol: connection closed during peek".into())
            } else {
                report(err)
            }
        })?;
        let snapshot = &push["terminal"];
        if field(&push, "op") != "terminal_snapshot" || field(snapshot, "session") != local {
            continue;
        }
        let lines = match snapshot["lines"].as_array() {
            Some(lines) => lines.as_slice(),
            None if snapshot["lines"].is_null() => &[],
            None => return Err((1, "protocol: invalid terminal snapshot".into())),
        };
        let start = count.map_or(0, |count| lines.len().saturating_sub(count as usize));
        let mut output = io::stdout().lock();
        for line in &lines[start..] {
            let line = line
                .as_str()
                .ok_or_else(|| (1, "protocol: invalid terminal line".into()))?;
            writeln!(output, "{line}").map_err(report)?;
        }
        output.flush().map_err(report)?;
        let permission = &snapshot["agy_permission"];
        if client.supports("agy-permission-cli-v1")
            && let Some(menu) = permission["lines"].as_array()
            && !menu.is_empty()
            && lines[start..].windows(menu.len()).any(|lines| {
                lines
                    .iter()
                    .map(|line| line.as_str().map(str::trim_end))
                    .eq(menu.iter().map(Value::as_str))
            })
            && peek_route().is_some()
        {
            client.request_body(json!({
                "op":"agy_permission_peeked","session_id":id,"request":permission["request"],
            }),"ok").map_err(report)?;
        }
        return Ok(());
    }
}

fn watch(client: &mut Client, args: &[String]) -> CliResult {
    let (leading, args) = match args.split_first() {
        Some((id, args)) if !id.is_empty() && !id.starts_with('-') => (Some(id), args),
        _ => (None, args),
    };
    let mut until = "needs_input";
    let mut timeout_ns = WATCH_TIMEOUT.as_nanos() as i64;
    let rest = options(args, &["until", "timeout"], &[], |name, value| {
        if name == "until" {
            until = value;
        } else {
            timeout_ns = duration::parse(value)
                .ok_or_else(|| format!("invalid value {value:?} for flag -{name}: parse error"))?;
        }
        Ok(())
    })
    .map_err(|error| flag_error("watch", 1, error))?;
    let id = match (leading, rest) {
        (Some(id), []) | (None, [id]) => id,
        _ => {
            return Err((
                1,
                "need exactly one session id: swarm watch <session>".into(),
            ));
        }
    };
    let groups: Vec<_> = until.split(',').map(str::trim).collect();
    let change = groups == ["change"];
    if !change {
        for group in &groups {
            match *group {
                "needs_input" | "ready_for_review" | "completed" => {}
                "" => {
                    return Err((
                        1,
                        format!(
                            "invalid --until value {until:?}: empty state in comma-separated list"
                        ),
                    ));
                }
                "change" => {
                    return Err((
                        1,
                        format!(
                            "invalid --until value {until:?}: change cannot be combined with status states"
                        ),
                    ));
                }
                _ => {
                    return Err((
                        1,
                        format!(
                            "unknown --until state {group:?} in {until:?}: want needs_input, ready_for_review, completed, or change"
                        ),
                    ));
                }
            }
        }
    }
    let matches = |row: &Value| groups.contains(&field(row, "group"));
    client.request("subscribe", None, "ok").map_err(report)?;
    let rows = client.sessions().map_err(report)?;
    let row = rows
        .iter()
        .find(|row| field(row, "id") == id)
        .ok_or_else(|| (1, format!("no such session {id:?}")))?;
    if matches(row) {
        return json_out(row).map_err(report);
    }
    let deadline = Instant::now() + Duration::from_nanos(timeout_ns.max(0) as u64);
    loop {
        match client.push(deadline) {
            Ok(event) => {
                let row = &event["session"];
                if field(&event, "op") == "event"
                    && field(row, "id") == id
                    && (change || matches(row))
                {
                    return json_out(row).map_err(report);
                }
            }
            Err(err) if is_timeout(&err) => {
                return Err((
                    2,
                    format!(
                        "timeout after {} waiting for {id} to reach {until:?}",
                        duration::format(timeout_ns)
                    ),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => {
                return Err((1, "the daemon closed the event stream".into()));
            }
            Err(err) => return Err(report(err)),
        }
    }
}

fn is_timeout(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

fn flag_error(verb: &str, status: i32, error: String) -> (i32, String) {
    if !error.is_empty() {
        eprintln!("{error}");
    }
    eprintln!("Usage of {verb}:");
    eprint!(
        "{}",
        match verb {
            "spawn" =>
                "  -cli string\n    \tagent CLI to launch (required)\n  -delegate string\n    \tdelegation document to hand the new session\n  -dir string\n    \tworking directory (default: the caller's cwd)\n  -handoff string\n    \thandoff document to hand the new session\n  -model string\n    \tmodel to launch the agent with\n  -name string\n    \tsession label (default: the daemon's)\n  -new-operation-id\n    \tprint a new durable operation ID for a later launch\n  -operation-id string\n    \tdurable operation ID from swarm spawn --new-operation-id; reuse only for an exact retry\n  -prompt string\n    \tinline instructions for the new session\n  -status string\n    \tread the durable launch outcome for this operation ID as JSON\n  -worktree\n    \trun the session in an isolated git worktree (default for --handoff and --delegate in a git checkout)\n",
            "send" =>
                "  -key string\n    \tone named key: enter, esc, ctrl-c, tab, up, down\n  -no-submit\n    \tleave the text unsent instead of submitting it\n  -text string\n    \tmessage to type into the session\n",
            "ls" => "  -json\n    \tprint the full session roster as JSON\n",
            "peek" =>
                "  -lines int\n    \tprint only the last N lines (default: the whole screen)\n",
            "watch" => concat!(
                "  -timeout duration\n    \tgive up after this long (default 10m0s)\n",
                "  -until string\n    \twait for one or more comma-separated states: needs_input, ready_for_review, completed; or change (default \"needs_input\")\n",
            ),
            _ => unreachable!(),
        }
    );
    (status, String::new())
}
