//! A guarded request can never fall back to an ordinary owner or manager launch.
mod record;
#[cfg(test)]
mod tests;

use super::{Session, State, late_mail_peer, manager, reliable, runtime, session};
use crate::discord;
use crate::ipc::{
    field,
    guarded::{CAP, Guard, LAUNCH, Outcome, STATUS, valid_hash},
    spawn,
};
use crate::socket::{DeadlineReader, DeadlineWriter};
pub(crate) use record::validate_guarded_operation;
use record::{Phase, Record};
pub(super) use record::{Reservation, recover};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

fn invalid() -> io::Error {
    io::Error::other("unproved guarded launch custody")
}

impl State {
    pub(super) fn claim_launch(&self) -> io::Result<MutexGuard<'_, Option<Reservation>>> {
        let mut gate = self.launch_gate.lock().unwrap();
        if let Some(pending) = gate.as_ref() {
            // A failed write may have renamed its file. Reacquire and verify before
            // touching this reservation or accepting another claim.
            let mut record =
                Record::read(self, &pending.record.guard.operation)?.ok_or_else(invalid)?;
            if record.guard != pending.record.guard
                || record.request_hash != pending.record.request_hash
                || record.session_id != pending.record.session_id
            {
                return Err(invalid());
            }
            match record.state {
                Phase::Prepared => {
                    record.refuse(&self.root, "interrupted")?;
                }
                Phase::OutcomeUnknown => {
                    record.verify_reserved(&self.root)?;
                    let session = Session::load(self.root.join(&record.session_id))?;
                    let mut rows = self.sessions.write().unwrap();
                    if rows.contains_key(&session.id) {
                        return Err(invalid());
                    }
                    rows.insert(session.id.clone(), Arc::new(session));
                }
                Phase::Refused => {}
                Phase::Applied => return Err(invalid()),
            }
            gate.take();
        }
        Ok(gate)
    }
}

fn authorize_voice(guard: &Guard, place: &Path) -> io::Result<()> {
    let end = Instant::now() + guard.deadline.remaining()?.min(Duration::from_millis(250));
    let path = place.join("call-auth.sock");
    let expected = guard.listener.ok_or_else(invalid)?;
    if guard.voice.is_none() || late_mail_peer::socket_identity(&path)? != expected {
        return Err(invalid());
    }
    let stream = discord::connect_available(&path)?;
    // LOCAL_PEERPID is only available while connected. Keep the verified peer's
    // birth and socket pinned across the exchange, including the final EOF.
    if late_mail_peer::peer(&stream)? != guard.connector_pid {
        return Err(invalid());
    }
    let current = || -> io::Result<()> {
        if runtime::birth(guard.connector_pid)? != guard.connector_birth
            || late_mail_peer::socket_identity(&path)? != expected
            || Instant::now() >= end
        {
            return Err(invalid());
        }
        Ok(())
    };
    current()?;
    let packet = serde_json::to_vec(&json!({"voice_launch":guard}))?;
    if packet.len() > 2048 {
        return Err(invalid());
    }
    DeadlineWriter(&stream, end).write_all(&packet)?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = Vec::new();
    DeadlineReader(&stream, end)
        .take(2)
        .read_to_end(&mut reply)?;
    if reply != b"y" {
        return Err(invalid());
    }
    current()
}

impl Record {
    fn authorize(&self, state: &State) -> io::Result<(discord::PlaceLock, Value)> {
        let guard = &self.guard;
        guard.deadline.remaining()?;
        let root = state.root.parent().ok_or_else(invalid)?;
        let (lock, grant) =
            discord::lock_control_grant(root, &guard.installation_id, &guard.generation)?;
        let daemon_lock =
            crate::ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or_else(|| root.join("daemon.lock"));
        let socket = state
            .socket
            .parent()
            .ok_or_else(invalid)?
            .canonicalize()?
            .join(state.socket.file_name().ok_or_else(invalid)?);
        if Guard::new(
            &grant,
            &state.endpoint,
            &guard.operation,
            guard.interaction,
            &guard.agent,
            guard.deadline.clone(),
            guard.voice.clone(),
        )? != *guard
            || Path::new(field(&grant, "supervisor_socket")) != state.socket
            || runtime::held_lock_identity(&daemon_lock)? != Some(state.lock_identity)
            || late_mail_peer::socket_identity(&socket)? != state.socket_identity
            || super::endpoint(root) != guard.endpoint
        {
            return Err(invalid());
        }
        if guard.voice.is_none() {
            discord::verify_control_intent(
                Path::new(field(&grant, "place")),
                guard,
                &self.request_hash,
            )?;
        }
        guard.deadline.remaining()?;
        Ok((lock, grant))
    }

    fn manager(&self, state: &State, grant: &Value) -> io::Result<Value> {
        let guard = &self.guard;
        let place = Path::new(field(grant, "place"));
        let launch = discord::voice_manager_launch(place, &guard.agent)?;
        let mut scope = manager::launch_scope(state, &launch)?;
        let intent = discord::connector_intent(&scope)?;
        let manager = &intent["manager"];
        if launch["agent"] != guard.agent
            || launch["cwd"] != grant["work_dir"]
            || launch["manager"]["native_cli"] != true
            || scope["discussion_slot"] != guard.agent
            || scope["call_place"] != grant["place"]
            || scope["control_generation"] != guard.generation
            || scope["bridge_issuer"]["pid"] != guard.connector_pid
            || scope["bridge_issuer"]["birth"] != guard.connector_birth
            || [
                "installation_id",
                "application_id",
                "owner_id",
                "channel_id",
            ]
            .iter()
            .any(|key| scope[*key] != grant[*key])
            || manager["voice_launch"] != json!(guard)
            || manager["launch_operation"] != guard.operation
            || manager["launch"] != launch
            || !manager["session"].is_null()
            || manager["voice_refused"] == true
            || !manager["resume_recovery"].is_null()
            || !reliable::carry_successor(&mut scope, manager)
        {
            return Err(invalid());
        }
        scope["launch_operation"] = json!(guard.operation);
        scope["request_hash"] = json!(self.request_hash);
        Ok(scope)
    }

    fn prepare(
        &self,
        state: &State,
        prompt: &str,
        name: &str,
    ) -> io::Result<(session::Prepared, Option<Value>)> {
        let (_, grant) = self.authorize(state)?;
        let managed = self
            .guard
            .voice
            .as_ref()
            .map(|_| self.manager(state, &grant))
            .transpose()?;
        let mut launch = match &managed {
            Some(scope) => {
                let mut launch = scope["launch"].clone();
                launch
                    .as_object_mut()
                    .ok_or_else(invalid)?
                    .shift_remove("manager");
                launch
            }
            None => {
                json!({"agent":self.guard.agent,"cwd":grant["work_dir"],"name":name,"initial_prompt":prompt})
            }
        };
        // A connector cannot provide credentials, even indirectly via the daemon.
        let mut env = crate::environment::reliable(
            &self.guard.agent,
            std::env::vars_os()
                .filter_map(|(k, v)| Some(format!("{}={}", k.to_str()?, v.to_str()?)))
                .collect(),
        );
        if managed.is_some()
            && env.iter().any(|item| {
                item.split_once('=')
                    .is_some_and(|(key, value)| key.ends_with("_API_KEY") && !value.is_empty())
            })
        {
            return Err(invalid());
        }
        env.retain(|entry| {
            entry.split_once('=').is_some_and(|(key, _)| {
                !key.ends_with("_API_KEY")
                    && (!key.starts_with("LC_")
                        || matches!(key, "LC_ALL" | "LC_MESSAGES" | "LC_CTYPE"))
            })
        });
        launch["env"] = json!(env);
        let mut prepared = Session::prepare(&json!({"launch":launch}))?;
        if prepared.cwd != Path::new(field(&grant, "work_dir"))
            || prepared.provider.agent != self.guard.agent
        {
            return Err(invalid());
        }
        if let Some(scope) = &managed {
            state.bind_manager(&mut prepared, scope)?;
        } else if matches!(prepared.provider.agent, "codex" | "claude") {
            // A one-word prompt such as "resume" must remain positional data.
            let argv = &mut prepared.provider.argv;
            if argv.last().is_none_or(|arg| arg != prompt) {
                return Err(invalid());
            }
            argv.insert(argv.len() - 1, "--".into());
        }
        Ok((prepared, managed))
    }

    fn cutover(
        &self,
        state: &State,
        session: &Session,
        session_hash: &str,
    ) -> io::Result<(discord::PlaceLock, File)> {
        let (lock, grant) = self.authorize(state)?;
        let data = self.verify_reserved(&state.root)?;
        crate::ipc::guarded::verify_reservation(&data, Some(session_hash))?;
        let cwd = Path::new(field(&grant, "work_dir"));
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(cwd)?;
        let meta = directory.metadata()?;
        let provider = &data["provider"];
        if data["cwd"] != grant["work_dir"]
            || data["cwd_identity"] != grant["cwd_identity"]
            || data["cwd_identity"] != json!([meta.dev(), meta.ino()])
            || session.verify_effective()? != cwd
            || crate::providers::identity(Path::new(field(provider, "executable")))?
                != provider["identity"]
            || json!(crate::refresh::auth_identity(
                &self.guard.agent,
                &data["maintenance_env"]
            )) != data["auth_stamp"]
        {
            return Err(invalid());
        }
        if self.guard.voice.is_some() {
            let scope = self.manager(state, &grant)?;
            let manager = &data["manager"];
            if scope
                .as_object()
                .ok_or_else(invalid)?
                .iter()
                .any(|(k, v)| manager[k] != *v)
            {
                return Err(invalid());
            }
            if self.guard.agent == "claude" {
                crate::providers::claude::verify_manager_origin(manager, cwd)?;
            } else if manager::account(Path::new(field(manager, "account_home")))?
                != manager["account"]
            {
                return Err(invalid());
            }
            authorize_voice(&self.guard, Path::new(field(&grant, "place")))?;
        } else {
            discord::authorize_control_start(
                Path::new(field(&grant, "place")),
                &self.guard,
                &self.request_hash,
            )?;
        }
        self.guard.deadline.remaining()?;
        Ok((lock, directory))
    }
}

fn refuse(state: &State, gate: &mut Option<Reservation>, reason: &str) -> io::Result<Outcome> {
    let reservation = gate.as_mut().ok_or_else(invalid)?;
    let outcome = reservation.record.refuse(&state.root, reason)?;
    gate.take();
    Ok(outcome)
}

fn launch(
    state: &State,
    guard: Guard,
    hash: String,
    prompt: &str,
    name: &str,
) -> io::Result<Outcome> {
    let attempt = Reservation::new(&state.root, guard, hash)?;
    let record = &attempt.record;
    let plan = record.prepare(state, prompt, name);
    reserve_and_start(state, attempt, plan)
}

fn reserve_and_start(
    state: &State,
    attempt: Reservation,
    plan: io::Result<(session::Prepared, Option<Value>)>,
) -> io::Result<Outcome> {
    let mut gate = state.claim_launch()?;
    *gate = Some(attempt);
    let record = &gate.as_ref().unwrap().record;
    if !spawn::replayable(&record.guard.operation, spawn::now_ms())
        || record.guard.deadline.remaining().is_err()
    {
        return refuse(state, &mut gate, "expired");
    }
    if record.authorize(state).is_err() {
        return refuse(state, &mut gate, "authority");
    }
    let Ok((prepared, managed)) = plan else {
        return refuse(state, &mut gate, "unavailable");
    };
    let session = match state.reserve_locked(prepared, false, None, managed, None, &mut gate) {
        Ok(session) => session,
        Err(_) if !gate.as_ref().unwrap().bound() => {
            return refuse(state, &mut gate, "unavailable");
        }
        Err(error) => return Err(error),
    };
    let pending = gate.as_ref().unwrap();
    let (mut shim, bootstrap) = match state.prepare_shim(&session, Some(&pending.session_hash)) {
        Ok(prepared) => prepared,
        Err(_) => return refuse(state, &mut gate, "unavailable"),
    };
    let mut sessions = state.sessions.write().unwrap();
    if sessions.contains_key(&session.id) {
        return Err(invalid());
    }
    let (grant, directory) = match pending
        .record
        .cutover(state, &session, &pending.session_hash)
    {
        Ok(permit) => permit,
        Err(_) => return refuse(state, &mut gate, "authority"),
    };
    // SAFETY: the command owns the descriptor through fork. fchdir is async-signal-safe.
    unsafe {
        shim.pre_exec(move || {
            if libc::fchdir(directory.as_raw_fd()) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let attempt = spawn_guarded(&state.root, &mut gate.as_mut().unwrap().record, &mut shim)?;
    drop(grant);
    let SpawnAttempt::Attempted(child) = attempt else {
        return refuse(state, &mut gate, "expired");
    };
    let mut record = gate.take().unwrap().record;
    sessions.insert(session.id.clone(), session.clone());
    drop(sessions);
    drop(gate);
    let started = child.and_then(|child| state.finish_start(&session, child, &bootstrap));
    if started.is_ok() {
        record.require_current(&state.root)?;
        record.state = Phase::Applied;
        record.save(&state.root)?;
    }
    record.outcome()
}

enum SpawnAttempt {
    Expired,
    Attempted(io::Result<Child>),
}

fn spawn_guarded(root: &Path, record: &mut Record, shim: &mut Command) -> io::Result<SpawnAttempt> {
    if record.state != Phase::Prepared {
        return Err(invalid());
    }
    record.require_current(root)?;
    if record.guard.deadline.remaining().is_err() {
        return Ok(SpawnAttempt::Expired);
    }
    record.state = Phase::OutcomeUnknown;
    record.save(root)?;
    #[cfg(test)]
    tests::after_sync(root, record);
    if record.guard.deadline.remaining().is_err() {
        // Only this writer, still holding both gates before the first spawn call,
        // can prove non-submission. Recovery never rolls back outcome_unknown.
        record.verify_reserved(root)?;
        record.state = Phase::Prepared;
        record.save(root)?;
        return Ok(SpawnAttempt::Expired);
    }
    Ok(SpawnAttempt::Attempted(shim.spawn()))
}

pub(super) fn handle(
    state: &State,
    stream: &UnixStream,
    request: &Value,
    caps: &[&str],
) -> io::Result<Value> {
    if state.stopped_go.is_some() {
        return Err(invalid());
    }
    let op = field(request, "op");
    let guard: Guard = serde_json::from_value(request["guard"].clone())?;
    guard.validate()?;
    let hash = field(request, "request_hash");
    if !caps.contains(&CAP)
        || !caps.contains(&"owner-launch")
        || !valid_hash(hash)
        || guard.endpoint != state.endpoint
        || request["endpoint_id"] != state.endpoint
        || request["guard"] != json!(guard)
        || !matches!(op, LAUNCH | STATUS)
    {
        return Err(invalid());
    }
    let mut expected =
        json!({"op":op,"endpoint_id":state.endpoint,"guard":guard,"request_hash":hash});
    let prompt = field(request, "prompt");
    let name = field(request, "name");
    if op == LAUNCH {
        if guard.fingerprint(prompt, name)? != hash
            || guard.voice.is_some()
                && (!caps.contains(&"manager-launch") || !caps.contains(&manager::NATIVE_CLI_CAP))
            || late_mail_peer::peer(stream)? != guard.connector_pid
            || runtime::birth(guard.connector_pid)? != guard.connector_birth
        {
            return Err(invalid());
        }
        expected["prompt"] = json!(prompt);
        expected["name"] = json!(name);
    }
    if expected != *request {
        return Err(invalid());
    }
    let key = Sha256::digest(&guard.operation);
    let _operation = state.operation_locks[usize::from(key[0]) % state.operation_locks.len()]
        .lock()
        .unwrap();
    let outcome = match Record::read(state, &guard.operation)? {
        Some(record) if record.request_hash != hash || record.guard != guard => {
            return Err(invalid());
        }
        Some(record) if record.state == Phase::Prepared => {
            let _gate = state.claim_launch()?;
            let mut current = Record::read(state, &guard.operation)?.ok_or_else(invalid)?;
            if current.state == Phase::Prepared {
                current.refuse(&state.root, "interrupted")?;
            }
            current.outcome()?
        }
        Some(record) => record.outcome()?,
        None if op == STATUS => Outcome::Absent,
        None => launch(state, guard.clone(), hash.into(), prompt, name)?,
    };
    Ok(json!({"op":op,"guard":guard,"request_hash":hash,"operation_outcome":outcome}))
}
