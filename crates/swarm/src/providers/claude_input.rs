//! Private bridge for Claude's prompt queue and its independent lifecycle guard.
mod hold;
use super::{agy_input, claude, codex_proof, codex_receipt as receipt};
use crate::{ipc::field, supervisor::runtime};
pub(crate) use hold::ManagerHold;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{fs::DirBuilderExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const SENDER: &str = "swarm-native-input";
const HEARTBEAT: Duration = Duration::from_secs(2);
const HANDOFF: Duration = Duration::from_secs(3);
const NATIVE_SUBMIT: &str = "const pending = $.prompt.submit({ text: message.text });";
const TIMED_SUBMIT: &str = r#"if (!Number.isSafeInteger(message.expires_ms) || Date.now() >= message.expires_ms) {
          await request($, '/exchange', { operation_id: message.operation_id, state: 'expired' });
          return;
        }
        const pending = $.prompt.submit({ text: message.text });"#;

pub(crate) fn qualified(version: &str) -> bool {
    super::at_least(version, (2, 1, 329))
}

#[derive(Clone, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Worker {
    native_session_id: String,
    generation: String,
    version: String,
}

#[derive(Default)]
struct Joined {
    sender: Option<Worker>,
    sender_seen: Option<Instant>,
    guard: Option<(Worker, Instant)>,
    revoked: bool,
    guard_observation: u64,
    guard_recovering: bool,
    ordinary_turn: String,
    external_input: u64,
    proof: Option<codex_proof::Ledger>,
    manager_initial_idle: bool,
    operations: BTreeMap<String, Pending>,
}

impl Joined {
    fn sender_is_fresh(&self) -> bool {
        self.sender_seen
            .is_some_and(|heard| heard.elapsed() < HEARTBEAT)
    }

    fn sender_matches_guard(&self, guard: &Worker) -> bool {
        self.sender.as_ref().is_some_and(|sender| {
            sender.native_session_id == guard.native_session_id
                && sender.generation != guard.generation
        })
    }

    fn ready(&self) -> io::Result<&str> {
        if self.revoked {
            return Err(io::Error::other(ManagerHold::Revoked));
        }
        if self.guard_recovering {
            return Err(io::Error::other(ManagerHold::GuardRecovering));
        }
        let (Some(sender), Some((guard, guard_heard))) = (&self.sender, &self.guard) else {
            return Err(io::Error::other(ManagerHold::GuardLoading));
        };
        if !self.sender_matches_guard(guard) {
            return Err(io::Error::other(ManagerHold::NativeIdentityMismatch));
        }
        if !self.sender_is_fresh() || guard_heard.elapsed() >= HEARTBEAT {
            return Err(io::Error::other(ManagerHold::HeartbeatExpired));
        }
        Ok(&sender.native_session_id)
    }
}

/// Whether this process can still take dispatcher input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Custody {
    Live,
    /// Its plugins stopped answering. Their own retirement report may have been lost.
    Silent,
    /// Nothing can restore it. `settled` once no input still awaits its outcome.
    Lost {
        settled: bool,
    },
}

enum Effect {
    Worker {
        _locks: crate::discord::ConnectorWorkerInputGuard,
    },
    Manager {
        _lock: File,
    },
}

struct Pending {
    composer: Value,
    intent: String,
    result: Value,
    claimed: bool,
    /// Never submitted, and waiting for that to be recorded.
    refused: bool,
    hold: Option<Effect>,
}

pub(crate) struct Broker {
    dir: PathBuf,
    supervisor: PathBuf,
    owner_socket: String,
    installation: String,
    token: String,
    auth: String,
    generation: String,
    provider_version: String,
    session: String,
    manager: Value,
    sender_name: String,
    joined: Mutex<Joined>,
    progress: Condvar,
}

impl Broker {
    pub(crate) fn prepare(
        dir: &Path,
        config: &Value,
        owner_socket: &str,
        argv: &mut Vec<String>,
    ) -> io::Result<Arc<Self>> {
        let provider = &config["provider"];
        let provider_version = field(provider, "version");
        let token = field(config, "token");
        let manager = &config["manager"];
        let installation = if manager.is_null() {
            field(provider, "claude_native_installation")
        } else {
            field(manager, "installation_id")
        };
        let supervisor = dir.parent().and_then(Path::parent).ok_or_else(refused)?;
        if provider["name"] != "claude"
            || !qualified(provider_version)
            || if manager.is_null() {
                !crate::discord::worker_installation_enrolled(
                    supervisor,
                    owner_socket,
                    installation,
                )
            } else {
                manager["launch"]["agent"] != "claude"
                    || manager["supervisor_socket"] != owner_socket
                    || crate::discord::connector_intent(manager).is_err()
            }
        {
            return Err(refused());
        }
        let mut random = [0; 48];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let generation = hex(&random[..16]);
        let auth = format!("Bearer {}", hex(&random[16..]));
        let socket = dir.join("cl");
        let descriptor = dir.join("claude-input.json");
        let descriptor_js = serde_json::to_string(&descriptor)?;
        let listener = runtime::bind(&socket)?;
        let sender_name = if manager.is_null() {
            SENDER.to_owned()
        } else {
            format!("swarm-manager-input-{generation}")
        };
        runtime::write_json(
            &descriptor,
            &json!({
                "socket_path":socket,"token":auth.strip_prefix("Bearer "),
                "generation":generation,"provider_version":provider_version,"sender_name":sender_name,
                "manager_conversation_id":manager["launch"]["manager"]["conversation_id"],
                "native_turns":true,
            }),
        )?;
        for (name, source) in [
            (
                sender_name.as_str(),
                include_str!("../../assets/claude/plugin.js"),
            ),
            (
                "swarm-native-input-guard",
                include_str!("../../assets/claude/guard.js"),
            ),
        ] {
            let plugin = dir.join(name);
            for part in [".claude-plugin", "hooks", "types"] {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(plugin.join(part))?;
            }
            runtime::write_json(
                &plugin.join(".claude-plugin/plugin.json"),
                &json!({"name":name,"version":"1.1.0","description":"Swarm native input","types":"./types/index.d.ts"}),
            )?;
            runtime::write_json(
                &plugin.join("hooks/hooks.json"),
                &json!({"modules":["./input.js"]}),
            )?;
            let mut body = source.replace("__CONFIG_PATH__", &descriptor_js);
            if name == sender_name {
                if body.matches(NATIVE_SUBMIT).count() != 1 {
                    return Err(refused());
                }
                body = body.replacen(NATIVE_SUBMIT, TIMED_SUBMIT, 1);
            }
            write_artifact(&plugin.join("hooks/input.js"), &body)?;
            write_artifact(&plugin.join("types/index.d.ts"), "export {};\n")?;
            let path = plugin.to_str().ok_or_else(refused)?;
            argv.extend(["--plugin-dir".into(), path.into()]);
        }
        let broker = Arc::new(Self {
            dir: dir.to_owned(),
            supervisor: supervisor.to_owned(),
            owner_socket: owner_socket.into(),
            session: field(config, "id").into(),
            installation: installation.into(),
            token: token.into(),
            auth,
            generation,
            provider_version: provider_version.into(),
            manager: manager.clone(),
            sender_name,
            joined: Mutex::new(Joined::default()),
            progress: Condvar::new(),
        });
        let receiver = broker.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = receiver.respond(stream);
            }
        });
        Ok(broker)
    }

    pub(crate) fn ready(&self) -> io::Result<String> {
        self.joined.lock().unwrap().ready().map(str::to_owned)
    }

    fn verify_manager_origin(&self) -> io::Result<()> {
        claude::verify_manager_origin(
            &self.manager,
            Path::new(field(&self.manager["launch"], "cwd")),
        )
    }

    pub(crate) fn custody(&self) -> Custody {
        let mut joined = self.joined.lock().unwrap();
        let refused = joined.operations.iter().filter(|(_, entry)| entry.refused);
        for operation in refused.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
            let _ = self.reject(&mut joined, &operation);
        }
        let custody = if joined.revoked
            || joined
                .proof
                .as_ref()
                .is_some_and(codex_proof::Ledger::blocked)
        {
            Custody::Lost {
                settled: joined.operations.is_empty(),
            }
        } else if joined.proof.is_some() && joined.ready().is_err() {
            Custody::Silent
        } else {
            Custody::Live
        };
        // Its connector can only replace a dispatcher it bound and is not already retiring.
        if custody != Custody::Live
            && !crate::discord::connector_intent(&self.manager).is_ok_and(|intent| {
                let manager = &intent["manager"];
                manager["binding"]["native_generation"] == self.generation
                    && manager["retirement"].is_null()
            })
        {
            return Custody::Live;
        }
        custody
    }

    #[cfg(test)]
    pub(crate) fn fixture_retired(dir: &Path) -> Arc<Self> {
        let (manager, composer, _) =
            receipt::voice_fixture(&dir.join("connector"), "claude").unwrap();
        let native = &composer["manager_admission"]["binding"]["native_generation"];
        Arc::new(Self {
            dir: dir.to_owned(),
            supervisor: dir.to_owned(),
            owner_socket: String::new(),
            installation: String::new(),
            token: String::new(),
            auth: String::new(),
            generation: native.as_str().unwrap().into(),
            provider_version: String::new(),
            session: String::new(),
            manager,
            sender_name: SENDER.into(),
            joined: Mutex::new(Joined {
                revoked: true,
                ..Joined::default()
            }),
            progress: Condvar::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn fixture_restore(&self) {
        self.joined.lock().unwrap().revoked = false;
    }

    #[cfg(test)]
    pub(crate) fn fixture_unsettled(&self) {
        self.joined.lock().unwrap().operations.insert(
            "semantic:1:fixture".into(),
            Pending {
                composer: Value::Null,
                intent: String::new(),
                result: Value::Null,
                claimed: true,
                refused: false,
                hold: None,
            },
        );
    }

    pub(crate) fn manager_snapshot(&self) -> io::Result<Value> {
        self.verify_manager_origin()
            .map_err(|_| io::Error::other(ManagerHold::NativeIdentityMismatch))?;
        let joined = self.joined.lock().unwrap();
        let session = joined.ready()?;
        let proof = joined
            .proof
            .as_ref()
            .ok_or_else(|| io::Error::other(ManagerHold::LedgerUnverified))?;
        if proof.binding()["native_session_id"] != session
            || proof.binding()["native_generation"] != self.generation
        {
            return Err(io::Error::other(ManagerHold::NativeIdentityMismatch));
        }
        proof
            .claude_snapshot()
            .map_err(|_| io::Error::other(ManagerHold::LedgerUnverified))
    }

    pub(crate) fn submit(&self, request: &Value) -> io::Result<Value> {
        let operation = field(request, "operation_id");
        let session = field(request, "session");
        let text = field(request, "text");
        let instance = receipt::provider_instance("claude", &self.token);
        let manager = !self.manager.is_null();
        let origin = if manager {
            request["composer_send"]["origin"].clone()
        } else {
            agy_input::origin(&request["origin"])?
        };
        let intent = if manager {
            receipt::hash(text)
        } else {
            agy_input::intent(text, &origin)?
        };
        if !receipt::timely(operation)
            || text.is_empty()
            || text.len() > 4096
            || text.contains('\0')
            || request["session_instance"] != instance
            || session
                .split_once('/')
                .is_none_or(|(_, local)| local != self.session)
        {
            return Err(refused());
        }
        let composer = if manager {
            let composer = &request["composer_send"];
            if composer["text"] != text
                || composer["session"] != session
                || composer["session_instance"] != instance
            {
                return Err(refused());
            }
            composer.clone()
        } else {
            json!({"session":session,"session_instance":instance,"text":text,"origin":origin})
        };
        let mut joined = self.joined.lock().unwrap();
        let native = joined.ready()?.to_owned();
        if let Some(saved) = receipt::load_for(
            &self.dir,
            operation,
            session,
            &self.token,
            &native,
            "claude",
        )? {
            return if saved["intent"] == intent {
                Ok(saved["receipt"].clone())
            } else {
                Err(refused())
            };
        }
        if joined.operations.len() >= 128 {
            return Err(refused());
        }
        let root = self.dir.parent().ok_or_else(refused)?;
        receipt::verify_binding(root, operation, session, &instance, &intent)?;
        if manager {
            self.verify_manager_origin()?;
            let _effect = crate::discord::lock_manager_mail_effect(&self.manager)?;
            let admission = &composer["manager_admission"];
            let proof = joined.proof.as_mut().ok_or_else(refused)?;
            let evidence = proof.claude_snapshot()?;
            if admission["binding"] != *proof.binding()
                || evidence["thread_state"] != "idle"
                || evidence["externally_steered"] == true
                || evidence["external_input"] != admission["expected_external_input"]
            {
                return Err(refused());
            }
            let nonce = field(admission, "nonce");
            codex_proof::claude::envelope(nonce, text)?;
            if let Err(error) = crate::discord::verify_bound_connector_input(
                &self.manager,
                operation,
                &composer,
                Some(&self.supervisor),
            ) {
                return receipt::reject_voice(error, &self.dir, proof, operation, &composer, None);
            }
            if !proof.prepare(
                operation,
                nonce,
                text,
                field_number(admission, "expected_external_input")?,
            )? && origin["voice"].is_object()
            {
                return Err(refused());
            }
        } else {
            crate::discord::verify_connector_worker_input(
                &self.supervisor,
                &self.owner_socket,
                &self.installation,
                "claude",
                operation,
                &composer,
            )?;
        }
        let result = self.outcome(operation, session, &native, &origin, "outcome_unknown");
        let saved = receipt::fence_for(
            &self.dir,
            operation,
            session,
            &self.token,
            &native,
            "claude",
        )
        .and_then(|_| receipt::save(&self.dir, operation, &intent, &result));
        let refused = saved.is_err();
        if refused && (!manager || !origin["voice"].is_null() || !origin["decision"].is_null()) {
            return saved.map(|()| result);
        }
        joined.operations.insert(
            operation.into(),
            Pending {
                composer,
                intent,
                result: result.clone(),
                claimed: refused,
                refused,
                hold: None,
            },
        );
        saved?;
        let (mut joined, _) = self
            .progress
            .wait_timeout_while(joined, Duration::from_secs(3), |state| {
                state
                    .operations
                    .get(operation)
                    .is_some_and(|entry| entry.result["state"] == "outcome_unknown")
            })
            .unwrap();
        if joined
            .operations
            .get(operation)
            .is_some_and(|entry| !entry.claimed)
        {
            self.reject(&mut joined, operation)?;
        }
        Ok(receipt::load_for(
            &self.dir,
            operation,
            session,
            &self.token,
            &native,
            "claude",
        )?
        .map_or(result, |record| record["receipt"].clone()))
    }

    fn respond(self: &Arc<Self>, stream: UnixStream) -> io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut reader = BufReader::new(stream);
        let (path, request) = read_request(&mut reader, &self.auth)?;
        let (status, body) = match self.exchange(&path, &request) {
            Ok(data) => ("200 OK", serde_json::to_vec(&data)?),
            Err(error)
                if !self.manager.is_null()
                    && !matches!(path.as_str(), "/guard" | "/exchange" | "/revoke")
                    && busy(&error) =>
            {
                ("503 Service Unavailable", b"null".to_vec())
            }
            Err(_) => ("409 Conflict", b"null".to_vec()),
        };
        write!(
            reader.get_mut(),
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        reader.get_mut().write_all(&body)
    }

    fn exchange(self: &Arc<Self>, path: &str, req: &Value) -> io::Result<Value> {
        let worker: Worker = serde_json::from_value(req["worker"].clone())?;
        if req["generation"] != self.generation
            || !claude::canonical_id(&worker.native_session_id)
            || !claude::canonical_id(&worker.generation)
            || worker.version != self.provider_version
        {
            return Err(refused());
        }
        let mut joined = self.joined.lock().unwrap();
        let observation = match req.get("observation") {
            Some(value) => value.as_u64().ok_or_else(refused)?,
            None => 0,
        };
        if !matches!(path, "/guard" | "/exchange" | "/revoke") {
            let (guard, heard) = joined.guard.as_ref().ok_or_else(refused)?;
            if joined.revoked
                || joined.guard_recovering
                || observation != joined.guard_observation
                || guard != &worker
            {
                return Err(refused());
            }
            if heard.elapsed() >= HEARTBEAT {
                return Err(io::Error::other(ManagerHold::HeartbeatExpired));
            }
            if self.manager.is_null() {
                match path {
                    "/activity" => {
                        joined.external_input = req["external_input"]
                            .as_u64()
                            .filter(|value| *value > joined.external_input)
                            .ok_or_else(refused)?;
                    }
                    "/turn" => {
                        let turn = &req["turn"];
                        let id = field(turn, "turn_id");
                        let state = field(turn, "state");
                        if id.len() > 128
                            || state != "idle" && id.is_empty()
                            || !matches!(state, "idle" | "running" | "completed")
                            || state == "completed"
                                && (joined.ordinary_turn != id
                                    || !matches!(
                                        field(turn, "reason"),
                                        "answer" | "aborted" | "refusal" | "error"
                                    ))
                        {
                            return Err(refused());
                        }
                        joined.ordinary_turn = id.to_owned();
                    }
                    _ => return Err(refused()),
                }
                return Ok(Value::Null);
            }
            if path == "/turn"
                && req["turn"]["state"] == "idle"
                && field(&req["turn"], "turn_id").is_empty()
                && joined.proof.is_none()
            {
                return Ok(Value::Null);
            }
            if path == "/manager-idle" && field(req, "turn_id").is_empty() && joined.proof.is_none()
            {
                joined.manager_initial_idle = true;
                return Ok(Value::Null);
            }
            joined.ready()?;
            let mut _effect = None;
            if path == "/manager-tool" {
                self.verify_manager_origin()?;
            }
            if path == "/manager-prompt" {
                self.verify_manager_origin()?;
                let input = field(req, "text");
                let (operation, entry) = joined
                    .operations
                    .iter()
                    .find(|(_, entry)| {
                        entry.claimed
                            && !entry.refused
                            && codex_proof::claude::envelope(
                                field(&entry.composer["manager_admission"], "nonce"),
                                field(&entry.composer, "text"),
                            )
                            .as_deref()
                            .ok()
                                == Some(input)
                    })
                    .ok_or_else(refused)?;
                // The handoff lock can expire before a stalled Claude asks. Take it again.
                if entry.hold.is_none() {
                    _effect = Some(crate::discord::lock_manager_mail_effect(&self.manager)?);
                }
                crate::discord::verify_prepared_connector_input(
                    &self.manager,
                    operation,
                    &entry.composer,
                    Some(&self.supervisor),
                    &self.dir,
                )?;
            }
            let proof = joined.proof.as_mut().ok_or_else(refused)?;
            return proof.claude_guard(&self.sender_name, path, req);
        }
        let is_guard = path == "/guard";
        let existing = if is_guard {
            joined.guard.as_ref().map(|(guard, _)| guard)
        } else {
            joined.sender.as_ref()
        };
        if existing.is_some_and(|existing| existing != &worker) {
            return Err(refused());
        }
        let state = field(req, "state");
        let revoked = path == "/revoke" || is_guard && state == "revoked";
        if is_guard && !revoked {
            if joined.revoked {
                return Err(refused());
            }
            if state == "revalidate" {
                if !self.manager.is_null()
                    || existing.is_none()
                    || observation == 0
                    || observation < joined.guard_observation
                {
                    return Err(refused());
                }
                if observation > joined.guard_observation {
                    joined.guard_observation = observation;
                    joined.guard_recovering = true;
                    joined.sender_seen = None;
                    joined.ordinary_turn.clear();
                }
                let sender_ready = joined.sender_is_fresh() && joined.sender_matches_guard(&worker);
                joined.guard = Some((worker, Instant::now()));
                return Ok(json!(sender_ready));
            }
            if !state.is_empty() || observation != joined.guard_observation {
                return Err(refused());
            }
        }
        if is_guard {
            let sender_ready = joined.sender_is_fresh() && joined.sender_matches_guard(&worker);
            joined.guard = Some((worker, Instant::now()));
            if !revoked && joined.guard_recovering {
                if !sender_ready {
                    return Ok(json!(false));
                }
                joined.guard_recovering = false;
                return Ok(Value::Null);
            }
        } else {
            joined.sender = Some(worker);
            if field(req, "operation_id").is_empty() || !joined.guard_recovering {
                joined.sender_seen = Some(Instant::now());
            }
        }
        if revoked {
            joined.revoked = true;
            let mut unclaimed = Vec::new();
            for (operation, entry) in &mut joined.operations {
                entry.hold.take();
                if !entry.claimed {
                    unclaimed.push(operation.clone());
                }
            }
            for operation in unclaimed {
                self.reject(&mut joined, &operation)?;
            }
            self.progress.notify_all();
            return Ok(Value::Null);
        }
        if path == "/exchange" && !field(req, "operation_id").is_empty() {
            let operation = field(req, "operation_id");
            let Some(entry) = joined
                .operations
                .get_mut(operation)
                .filter(|entry| entry.claimed)
            else {
                return Err(refused());
            };
            let disposition = match field(req, "state") {
                // Speech and decisions reconcile an unknown outcome themselves.
                "expired"
                    if ["voice", "decision"]
                        .iter()
                        .any(|key| !entry.composer["origin"][*key].is_null()) =>
                {
                    "uncertain"
                }
                "expired" => "rejected",
                state => state,
            };
            if !matches!(
                disposition,
                "submitted" | "started" | "rejected" | "uncertain"
            ) {
                return Err(refused());
            }
            if self.manager.is_null() || disposition != "submitted" {
                entry.hold.take();
            }
            match disposition {
                "submitted" => self.settle(entry, "submitted")?,
                "started" => {
                    self.settle(entry, "submitted")?;
                    joined.operations.remove(operation);
                }
                "rejected" => self.reject(&mut joined, operation)?,
                "uncertain" => {
                    self.settle(entry, "outcome_unknown")?;
                    joined.operations.remove(operation);
                }
                _ => return Err(refused()),
            }
            self.progress.notify_all();
            return Ok(Value::Null);
        }
        let Ok(id) = joined.ready() else {
            return Ok(Value::Null);
        };
        if !self.manager.is_null() && joined.proof.is_none() {
            let guard = &joined.guard.as_ref().ok_or_else(refused)?.0;
            if crate::supervisor::manager::native_resume(&self.manager)
                .and_then(|resume| resume["binding"]["native_session_id"].as_str())
                .is_some_and(|expected| id != expected)
            {
                joined.revoked = true;
                return Err(refused());
            }
            let binding = json!({
                "session":format!("{}/{}", field(&self.manager,"endpoint_id"),self.session),
                "session_instance":receipt::provider_instance("claude",&self.token),
                "conversation_id":self.manager["launch"]["manager"]["conversation_id"],
                "provider":"claude","native_session_id":id,"native_generation":self.generation,
                "observation_generation":format!("{}:{}",self.generation,guard.generation),
                "login_epoch":self.manager["account"]
            });
            let mut proof = codex_proof::Ledger::open(&self.dir, &binding)?;
            if joined.manager_initial_idle {
                proof.claude_guard(&self.sender_name, "/manager-idle", &json!({"turn_id":""}))?;
            }
            joined.proof = Some(proof);
            return Ok(Value::Null);
        }
        let registration = self.dir.join("claude-native.json");
        if !registration.exists() {
            runtime::write_json(
                &registration,
                &json!({"token":self.token,"conversation_id":id}),
            )?;
        }
        if path == "/exchange"
            && let Some((operation, entry)) = joined
                .operations
                .iter_mut()
                .find(|(_, entry)| !entry.claimed)
        {
            let guard = if self.manager.is_null() {
                crate::discord::lock_connector_worker_input(
                    &self.supervisor,
                    &self.owner_socket,
                    &self.installation,
                    "claude",
                    operation,
                    &entry.composer,
                )
                .map(|locks| Effect::Worker { _locks: locks })
            } else {
                (|| {
                    let lock = crate::discord::lock_manager_mail_effect(&self.manager)?;
                    crate::discord::verify_prepared_connector_input(
                        &self.manager,
                        operation,
                        &entry.composer,
                        Some(&self.supervisor),
                        &self.dir,
                    )?;
                    Ok(Effect::Manager { _lock: lock })
                })()
            };
            if !self.manager.is_null() && guard.as_ref().is_err_and(busy) {
                return Ok(Value::Null);
            }
            let Ok(guard) = guard else {
                let operation = operation.clone();
                if let Err(error) = guard
                    && !self.manager.is_null()
                    && error
                        .get_ref()
                        .is_some_and(|e| e.is::<receipt::VoiceWithdrawn>())
                {
                    // Still under the joined lock, before delivering any envelope.
                    // Remove it even if recording the refusal fails.
                    let entry = joined.operations.remove(&operation).ok_or_else(refused)?;
                    self.progress.notify_all();
                    receipt::reject_voice(
                        error,
                        &self.dir,
                        joined.proof.as_mut().ok_or_else(refused)?,
                        &operation,
                        &entry.composer,
                        Some(&entry.result),
                    )?;
                    return Ok(Value::Null);
                }
                self.reject(&mut joined, &operation)?;
                self.progress.notify_all();
                return Ok(Value::Null);
            };
            entry.claimed = true;
            entry.hold = Some(guard);
            let broker = Arc::clone(self);
            let pending_id = operation.clone();
            let expires_ms = crate::ipc::spawn::now_ms() + HANDOFF.as_millis() as u64;
            thread::spawn(move || {
                thread::sleep(HANDOFF);
                if let Some(entry) = broker
                    .joined
                    .lock()
                    .unwrap()
                    .operations
                    .get_mut(&pending_id)
                {
                    entry.hold.take();
                }
            });
            let raw = field(&entry.composer, "text");
            let text = if self.manager.is_null() {
                raw.to_owned()
            } else {
                codex_proof::claude::envelope(
                    field(&entry.composer["manager_admission"], "nonce"),
                    raw,
                )?
            };
            return Ok(json!({"operation_id":operation,"text":text,"expires_ms":expires_ms}));
        }
        Ok(Value::Null)
    }

    fn outcome(
        &self,
        operation: &str,
        session: &str,
        native: &str,
        origin: &Value,
        state: &str,
    ) -> Value {
        json!({
            "operation_id":operation,"session":session,
            "session_instance":receipt::provider_instance("claude", &self.token),
            "state":state,"agent":"claude","native_session_id":native,
            "native_generation":self.generation,"origin":origin,
        })
    }

    /// Settle an input Claude never submitted. From here on it cannot be delivered, even if
    /// recording that fails and `custody` has to try again.
    fn reject(&self, joined: &mut Joined, operation: &str) -> io::Result<()> {
        let Some(entry) = joined.operations.get_mut(operation) else {
            return Ok(());
        };
        (entry.claimed, entry.refused) = (true, true);
        entry.hold.take();
        let unsent = match &mut joined.proof {
            Some(proof) if entry.composer["origin"]["voice"].is_null() => {
                let nonce = field(&entry.composer["manager_admission"], "nonce");
                // A failed write ends this process, and its successor gets a new nonce.
                proof.release(operation, nonce).unwrap_or(true)
            }
            _ => true,
        };
        self.settle(
            entry,
            if unsent {
                "rejected"
            } else {
                "outcome_unknown"
            },
        )?;
        joined.operations.remove(operation);
        Ok(())
    }

    /// Record that a plain message failed before it was admitted. Without this receipt its
    /// connector cannot tell the failure from a lost reply and waits forever. The others
    /// retry their own operation.
    pub(crate) fn refuse(&self, request: &Value) -> io::Result<()> {
        let composer = &request["composer_send"];
        let origin = &composer["origin"];
        let admission = &composer["manager_admission"];
        let operation = field(request, "operation_id");
        let session = field(request, "session");
        let native = field(&admission["binding"], "native_session_id");
        let mut joined = self.joined.lock().unwrap();
        if self.manager["discussion_slot"].is_string()
            || !origin["voice"].is_null()
            || !origin["decision"].is_null()
            // A note retries its own operation, unless this process can take nothing more.
            || !receipt::plain(origin)
                && !joined.proof.as_ref().is_some_and(codex_proof::Ledger::blocked)
            || joined.operations.contains_key(operation)
            || receipt::load_for(&self.dir, operation, session, &self.token, native, "claude")?
                .is_some()
        {
            return Ok(());
        }
        if let Some(proof) = joined.proof.as_mut() {
            let _ = proof.release(operation, field(admission, "nonce"));
        }
        receipt::save(
            &self.dir,
            operation,
            &receipt::hash(field(request, "text")),
            &self.outcome(operation, session, native, origin, "rejected"),
        )
    }

    fn settle(&self, entry: &mut Pending, state: &str) -> io::Result<()> {
        let mut result = entry.result.clone();
        result["state"] = json!(state);
        receipt::save(
            &self.dir,
            field(&result, "operation_id"),
            &entry.intent,
            &result,
        )?;
        entry.result = result;
        Ok(())
    }
}

fn field_number(value: &Value, key: &str) -> io::Result<u64> {
    value[key].as_u64().ok_or_else(refused)
}

fn write_artifact(path: &Path, body: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(body.as_bytes())
}

fn refused() -> io::Error {
    io::Error::other("Claude native input is unproven; explicitly refresh this session")
}

/// The request met a check that has not finished yet, before anything was recorded.
fn busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || ManagerHold::from_error(error) == Some(ManagerHold::HeartbeatExpired)
}

fn read_request(reader: &mut impl BufRead, auth: &str) -> io::Result<(String, Value)> {
    let mut header = String::new();
    let mut limited = reader.take(4097);
    limited.read_line(&mut header)?;
    let path = header
        .strip_prefix("POST ")
        .and_then(|line| line.strip_suffix(" HTTP/1.1\r\n"))
        .ok_or_else(refused)?
        .to_owned();
    let mut authorization = None;
    let mut length = None;
    loop {
        header.clear();
        limited.read_line(&mut header)?;
        if header == "\r\n" {
            break;
        }
        let (key, value) = header.trim_end().split_once(':').ok_or_else(refused)?;
        if key.eq_ignore_ascii_case("authorization") {
            if authorization.replace(value.trim().to_owned()).is_some() {
                return Err(refused());
            }
        } else if key.eq_ignore_ascii_case("content-length") {
            if length
                .replace(value.trim().parse::<usize>().map_err(|_| refused())?)
                .is_some()
            {
                return Err(refused());
            }
        } else if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(refused());
        }
    }
    if !authorization.is_some_and(|value| bool::from(value.as_bytes().ct_eq(auth.as_bytes()))) {
        return Err(refused());
    }
    let len = length.filter(|len| *len <= 16 * 1024).ok_or_else(refused)?;
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok((path, serde_json::from_slice(&body)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_withdrawal_at_exchange_only_retires_the_unclaimed_envelope() -> io::Result<()> {
        for claimed in [false, true] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            let dir = root.join("session");
            let (manager, composer, op) = receipt::voice_fixture(&root, "claude")?;
            let admission = &composer["manager_admission"];
            let binding = &admission["binding"];
            let native = field(binding, "native_session_id");
            let nonce = field(admission, "nonce");
            let session = field(&composer, "session");
            let mut proof = codex_proof::Ledger::open(&dir, binding)?;
            assert!(proof.prepare(&op, nonce, "hello", 0)?);
            let intent = receipt::hash("hello");
            let result = json!({"operation_id":op,"session":session,"session_instance":composer["session_instance"],
                "state":"outcome_unknown","agent":"claude","native_session_id":native,
                "native_generation":binding["native_generation"],"origin":composer["origin"]});
            receipt::fence_for(&dir, &op, session, "fixture", native, "claude")?;
            receipt::save(&dir, &op, &intent, &result)?;
            let pending = Pending {
                composer: composer.clone(),
                intent,
                result: result.clone(),
                claimed,
                refused: false,
                hold: None,
            };
            let worker = json!({"native_session_id":native,"generation":"9ee3ad51-2785-46aa-a173-9da51d2c61fd","version":"2.1.329"});
            let mut guard: Worker = serde_json::from_value(worker.clone())?;
            guard.generation = "e39c2a76-8551-4ef2-9da3-be5ee2db0dba".into();
            let broker = Arc::new(Broker {
                dir: dir.clone(),
                supervisor: root.clone(),
                owner_socket: String::new(),
                installation: "install".into(),
                token: "fixture".into(),
                auth: String::new(),
                generation: field(binding, "native_generation").into(),
                provider_version: "2.1.329".into(),
                session: "manager".into(),
                manager,
                sender_name: SENDER.into(),
                progress: Condvar::new(),
                joined: Mutex::new(Joined {
                    guard: Some((guard, Instant::now())),
                    proof: Some(proof),
                    operations: BTreeMap::from([(op.clone(), pending)]),
                    ..Default::default()
                }),
            });
            let request = json!({"worker":worker,"generation":broker.generation});
            for _ in 0..2 {
                assert_eq!(broker.exchange("/exchange", &request)?, Value::Null);
            }
            assert_eq!(
                broker.joined.lock().unwrap().operations.contains_key(&op),
                claimed
            );
            let stored =
                receipt::load_for(&dir, &op, session, "fixture", native, "claude")?.unwrap();
            let status =
                codex_proof::input_status(&codex_proof::Ledger::snapshot(&dir, binding)?, nonce);
            if claimed {
                assert_eq!(stored["receipt"], result);
                assert_eq!(status["state"], "prepared");
            } else {
                assert!(receipt::exact_voice_rejection(
                    &op,
                    &composer,
                    &stored["receipt"],
                    &status
                )?);
            }
            assert_eq!(
                receipt::require_resolved(&dir, session, "fixture", native, "claude").is_ok(),
                !claimed
            );
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    /// A dispatcher broker whose one owner DM was claimed by the sender.
    fn claimed_text(root: &Path) -> io::Result<(Arc<Broker>, String, Value)> {
        let (mut manager, mut composer, op) = receipt::voice_fixture(root, "claude")?;
        let home = root.canonicalize()?.join("home");
        runtime::private_dir(&home)?;
        runtime::private_dir(&home.join(".claude"))?;
        runtime::write_json(
            &home.join(".claude.json"),
            &json!({"oauthAccount":{"accountUuid":"account","organizationUuid":"org"}}),
        )?;
        manager["launch"]["cwd"] = json!(home);
        manager["account_home"] = json!(home);
        manager["claude_home"] = json!(home);
        manager["account"] = json!(claude::manager_account(&home, &Value::Null)?);
        manager["project_authority"] =
            claude::manager_project_authority(&home, &home, &Value::Null)?;
        let origin = &mut composer["origin"];
        origin.as_object_mut().unwrap().shift_remove("voice");
        origin["message_id"] = json!("101");
        origin["request_id"] = json!("request");
        let file = root.join("rust-text-v1.json");
        let mut ledger = runtime::read_json(&file)?;
        ledger["manager"]["launch"] = manager["launch"].clone();
        ledger["manager"]["input"] = json!({"composer":composer,"source_id":"101","operation":op});
        ledger["messages"] = json!({"101":{"operation_id":"request","revision":composer["origin"]["revision"],
            "text":"hello","route":{"message_id":"101"},"state":"sending",
            "native_input_id":composer["manager_admission"]["nonce"],
            "native_binding":composer["manager_admission"]["binding"]}});
        runtime::write_json(&file, &ledger)?;

        let dir = root.join("session");
        // The fixture recorded this dispatch as speech.
        for entry in fs::read_dir(dir.join("semantic"))? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("dispatcher-")
            {
                fs::remove_file(entry.path())?;
            }
        }
        assert!(!receipt::manager_dispatch(&dir, &op, &composer, false)?);
        let binding = &composer["manager_admission"]["binding"];
        let nonce = field(&composer["manager_admission"], "nonce");
        let mut proof = codex_proof::Ledger::open(&dir, binding)?;
        assert!(proof.prepare(&op, nonce, "hello", 0)?);
        let native = field(binding, "native_session_id");
        let session = field(&composer, "session");
        let intent = receipt::hash("hello");
        let result = json!({"operation_id":op,"session":session,"session_instance":composer["session_instance"],
            "state":"outcome_unknown","agent":"claude","native_session_id":native,
            "native_generation":binding["native_generation"],"origin":composer["origin"]});
        receipt::fence_for(&dir, &op, session, "fixture", native, "claude")?;
        receipt::save(&dir, &op, &intent, &result)?;
        let worker = |generation: &str| -> Worker {
            serde_json::from_value(
                json!({"native_session_id":native,"generation":generation,"version":"2.1.329"}),
            )
            .unwrap()
        };
        let broker = Arc::new(Broker {
            dir,
            supervisor: root.to_owned(),
            owner_socket: String::new(),
            installation: "install".into(),
            token: "fixture".into(),
            auth: String::new(),
            generation: field(binding, "native_generation").into(),
            provider_version: "2.1.329".into(),
            session: "manager".into(),
            manager,
            sender_name: SENDER.into(),
            progress: Condvar::new(),
            joined: Mutex::new(Joined {
                sender: Some(worker("9ee3ad51-2785-46aa-a173-9da51d2c61fd")),
                sender_seen: Some(Instant::now()),
                guard: Some((
                    worker("e39c2a76-8551-4ef2-9da3-be5ee2db0dba"),
                    Instant::now(),
                )),
                proof: Some(proof),
                operations: BTreeMap::from([(
                    op.clone(),
                    Pending {
                        composer: composer.clone(),
                        intent,
                        result,
                        claimed: true,
                        refused: false,
                        hold: None,
                    },
                )]),
                ..Default::default()
            }),
        });
        let request = json!({"generation":broker.generation,"text":codex_proof::claude::envelope(nonce, "hello")?,
            "worker":{"native_session_id":native,"generation":"e39c2a76-8551-4ef2-9da3-be5ee2db0dba","version":"2.1.329"}});
        Ok((broker, op, request))
    }

    #[test]
    fn a_prompt_checked_after_its_handoff_expired_is_still_admitted_once() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, _, request) = claimed_text(&root)?;
        let busy = crate::discord::lock_manager_mail_effect(&broker.manager)?;
        let waiting = broker.exchange("/manager-prompt", &request).unwrap_err();
        assert_eq!(waiting.kind(), io::ErrorKind::WouldBlock);
        drop(busy);
        let proof = broker.exchange("/manager-prompt", &request)?;
        assert_eq!(proof["nonce"].as_str().map(str::len), Some(64));
        assert!(broker.exchange("/manager-prompt", &request).is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn an_expired_handoff_is_sent_again_unless_its_kind_settles_itself() -> io::Result<()> {
        assert!(TIMED_SUBMIT.contains("state: 'expired'"));
        for (kind, state) in [
            ("", "rejected"),
            ("voice", "outcome_unknown"),
            ("decision", "outcome_unknown"),
        ] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            let (broker, op, mut request) = claimed_text(&root)?;
            let mut joined = broker.joined.lock().unwrap();
            let entry = joined.operations.get_mut(&op).unwrap();
            if !kind.is_empty() {
                entry.composer["origin"][kind] = json!({"key":"value"});
            }
            drop(joined);
            request["worker"]["generation"] = json!("9ee3ad51-2785-46aa-a173-9da51d2c61fd");
            request["operation_id"] = json!(op);
            request["state"] = json!("expired");
            broker.exchange("/exchange", &request)?;
            let native = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
            let saved =
                receipt::load_for(&broker.dir, &op, "ep/manager", "fixture", native, "claude")?;
            assert_eq!(saved.unwrap()["receipt"]["state"], state, "{kind}");
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn a_refusal_that_could_not_be_saved_is_saved_later_and_never_delivered() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, op, request) = claimed_text(&root)?;
        let saved = || {
            receipt::load_for(
                &broker.dir,
                &op,
                "ep/manager",
                "fixture",
                "019dc0a0-6bd5-71e1-9bd7-629de956bfe4",
                "claude",
            )
            .map(|record| record.unwrap()["receipt"]["state"].clone())
        };
        let semantic = broker.dir.join("semantic");
        let writable = |mode| {
            fs::set_permissions(
                &semantic,
                std::os::unix::fs::PermissionsExt::from_mode(mode),
            )
        };
        let mut joined = broker.joined.lock().unwrap();
        joined.operations.get_mut(&op).unwrap().claimed = false;
        joined.revoked = true;
        writable(0o500)?;
        assert!(broker.reject(&mut joined, &op).is_err());
        assert!(joined.operations[&op].claimed, "it can still be delivered");
        drop(joined);
        assert!(broker.exchange("/manager-prompt", &request).is_err());
        assert_eq!(broker.custody(), Custody::Lost { settled: false });
        writable(0o700)?;
        assert_eq!(saved()?, "outcome_unknown");
        assert_eq!(broker.custody(), Custody::Lost { settled: true });
        assert_eq!(saved()?, "rejected");
        fs::remove_dir_all(root)
    }

    #[test]
    fn a_prompt_already_in_the_transcript_is_never_reported_as_unsent() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, op, request) = claimed_text(&root)?;
        broker.exchange("/manager-prompt", &request)?;
        let mut joined = broker.joined.lock().unwrap();
        let proof = joined.proof.as_mut().unwrap();
        proof.fixture_append();
        broker.reject(&mut joined, &op)?;
        drop(joined);
        let record = receipt::load_for(
            &broker.dir,
            &op,
            "ep/manager",
            "fixture",
            "019dc0a0-6bd5-71e1-9bd7-629de956bfe4",
            "claude",
        )?;
        assert_eq!(record.unwrap()["receipt"]["state"], "outcome_unknown");
        fs::remove_dir_all(root)
    }

    #[test]
    fn only_a_dispatcher_its_connector_uses_is_given_up() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let broker = Broker::fixture_retired(&root);
        let lost = Custody::Lost { settled: true };
        assert_eq!(broker.custody(), lost);
        let file = root.join("connector/rust-text-v1.json");
        let bound = runtime::read_json(&file)?;
        for (key, value) in [
            ("binding", Value::Null),
            ("retirement", json!({"request":{}})),
        ] {
            let mut ledger = bound.clone();
            ledger["manager"][key] = value;
            runtime::write_json(&file, &ledger)?;
            assert_eq!(broker.custody(), Custody::Live, "{key}");
        }
        fs::remove_dir_all(root)
    }

    #[test]
    fn a_worker_note_a_full_ledger_refused_is_known_to_be_unsent() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, op, _) = claimed_text(&root)?;
        let mut composer = broker.joined.lock().unwrap().operations[&op]
            .composer
            .clone();
        composer["origin"]["request_id"] = json!("mail_note");
        let next = receipt::operation()?;
        let request = json!({"operation_id":next,"session":"ep/manager","text":"hello","composer_send":composer});
        let saved = || {
            let native = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
            receipt::load_for(
                &broker.dir,
                &next,
                "ep/manager",
                "fixture",
                native,
                "claude",
            )
        };
        broker.refuse(&request)?;
        assert!(saved()?.is_none(), "a note retries its own operation");
        let mut joined = broker.joined.lock().unwrap();
        let proof = joined.proof.as_mut().unwrap();
        proof.fixture_fill();
        assert!(proof.prepare(&next, &"c".repeat(64), "hello", 0).is_err());
        drop(joined);
        broker.refuse(&request)?;
        assert_eq!(saved()?.unwrap()["receipt"]["state"], "rejected");
        fs::remove_dir_all(root)
    }

    #[test]
    fn a_full_ledger_can_take_no_more_input() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, _, _) = claimed_text(&root)?;
        let mut joined = broker.joined.lock().unwrap();
        let proof = joined.proof.as_mut().unwrap();
        assert!(!proof.blocked());
        proof.fixture_fill();
        assert!(!proof.blocked(), "its last answer may still be on its way");
        let next = receipt::operation()?;
        assert!(proof.prepare(&next, &"c".repeat(64), "hello", 0).is_err());
        assert!(proof.blocked());
        drop(joined);
        fs::remove_dir_all(root)
    }

    #[test]
    fn a_late_prompt_whose_message_was_withdrawn_is_refused() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, _, request) = claimed_text(&root)?;
        let file = root.join("rust-text-v1.json");
        let mut ledger = runtime::read_json(&file)?;
        ledger["messages"]["101"]["state"] = json!("withdrawn");
        runtime::write_json(&file, &ledger)?;
        assert!(!busy(
            &broker.exchange("/manager-prompt", &request).unwrap_err()
        ));
        let joined = broker.joined.lock().unwrap();
        let saved = joined.proof.as_ref().unwrap().claude_snapshot()?;
        let prepared = saved["prepared"].as_object().unwrap();
        assert!(prepared.values().all(|entry| entry["prompted"].is_null()));
        drop(joined);
        fs::remove_dir_all(root)
    }

    #[test]
    fn a_busy_mailbox_leaves_the_message_waiting_for_the_next_poll() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let (broker, op, mut request) = claimed_text(&root)?;
        broker
            .joined
            .lock()
            .unwrap()
            .operations
            .get_mut(&op)
            .unwrap()
            .claimed = false;
        request["worker"]["generation"] = json!("9ee3ad51-2785-46aa-a173-9da51d2c61fd");
        let busy = crate::discord::lock_manager_mail_effect(&broker.manager)?;
        assert_eq!(broker.exchange("/exchange", &request)?, Value::Null);
        assert_eq!(
            broker.joined.lock().unwrap().operations[&op].result["state"],
            "outcome_unknown"
        );
        drop(busy);
        assert_eq!(broker.exchange("/exchange", &request)?["operation_id"], op);
        fs::remove_dir_all(root)
    }

    #[test]
    fn only_waiting_is_reported_as_busy() {
        assert!(busy(&io::Error::other(ManagerHold::HeartbeatExpired)));
        assert!(busy(&io::ErrorKind::WouldBlock.into()));
        assert!(!busy(&io::Error::other(ManagerHold::Revoked)));
        assert!(!busy(&refused()));
    }

    #[test]
    fn native_input_requires_two_distinct_live_roles_and_stays_retired() {
        let mut sender = Worker {
            native_session_id: "2eb27cbe-8007-4ff3-b852-c92b77bbd112".into(),
            generation: "9ee3ad51-2785-46aa-a173-9da51d2c61fd".into(),
            version: "2.1.329".into(),
        };
        let mut state = Joined {
            sender: Some(sender.clone()),
            sender_seen: Some(Instant::now()),
            ..Joined::default()
        };
        assert_eq!(
            ManagerHold::from_error(&state.ready().unwrap_err()),
            Some(ManagerHold::GuardLoading)
        );
        state.guard = Some((sender.clone(), Instant::now()));
        assert_eq!(
            ManagerHold::from_error(&state.ready().unwrap_err()),
            Some(ManagerHold::NativeIdentityMismatch)
        );
        sender.generation = "e39c2a76-8551-4ef2-9da3-be5ee2db0dba".into();
        state.guard = Some((sender.clone(), Instant::now() - HEARTBEAT));
        assert_eq!(
            ManagerHold::from_error(&state.ready().unwrap_err()),
            Some(ManagerHold::HeartbeatExpired)
        );
        state.guard = Some((sender.clone(), Instant::now()));
        assert_eq!(state.ready().unwrap(), sender.native_session_id);
        state.revoked = true;
        assert_eq!(
            ManagerHold::from_error(&state.ready().unwrap_err()),
            Some(ManagerHold::Revoked)
        );
    }

    #[test]
    fn worker_handshake_requires_the_qualified_floor() {
        assert!(qualified("2.1.329"));
        assert!(qualified("2.1.340"));
        assert!(!qualified("2.1.328"));

        let broker = Arc::new(Broker {
            dir: PathBuf::new(),
            supervisor: PathBuf::new(),
            owner_socket: String::new(),
            installation: String::new(),
            token: String::new(),
            auth: String::new(),
            generation: "broker".into(),
            provider_version: "2.1.329".into(),
            session: String::new(),
            manager: Value::Null,
            sender_name: SENDER.into(),
            joined: Mutex::new(Joined::default()),
            progress: Condvar::new(),
        });
        let request = |version: &str| {
            json!({
                "generation":broker.generation,
                "worker":{
                    "native_session_id":"2eb27cbe-8007-4ff3-b852-c92b77bbd112",
                    "generation":"9ee3ad51-2785-46aa-a173-9da51d2c61fd",
                    "version":version,
                },
            })
        };
        for role in ["/guard", "/exchange"] {
            assert!(broker.exchange(role, &request("2.1.332")).is_err());
        }
        assert!(broker.exchange("/guard", &request("2.1.329")).is_ok());
    }

    #[test]
    fn transient_guard_observation_needs_both_fresh_roles_and_confirmation() {
        let temp = crate::test_temp::root().join(runtime::random_id().unwrap());
        fs::create_dir(&temp).unwrap();
        let broker = Arc::new(Broker {
            dir: temp.clone(),
            supervisor: temp.clone(),
            owner_socket: String::new(),
            installation: String::new(),
            token: String::new(),
            auth: String::new(),
            generation: "broker".into(),
            provider_version: "2.1.329".into(),
            session: String::new(),
            manager: Value::Null,
            sender_name: SENDER.into(),
            joined: Mutex::new(Joined::default()),
            progress: Condvar::new(),
        });
        let native = "2eb27cbe-8007-4ff3-b852-c92b77bbd112";
        let mut guard = json!({
            "generation":broker.generation,"observation":0,
            "worker":{"native_session_id":native,"generation":"9ee3ad51-2785-46aa-a173-9da51d2c61fd","version":"2.1.329"}
        });
        let mut sender = guard.clone();
        sender["worker"]["generation"] = json!("e39c2a76-8551-4ef2-9da3-be5ee2db0dba");
        assert!(broker.exchange("/guard", &guard).is_ok());
        assert!(broker.exchange("/exchange", &sender).is_ok());
        assert_eq!(broker.ready().unwrap(), native);
        let mut activity = guard.clone();
        activity["external_input"] = json!(1);
        assert!(broker.exchange("/activity", &activity).is_ok());
        let mut turn = guard.clone();
        turn["turn"] = json!({"turn_id":"old","state":"running"});
        assert!(broker.exchange("/turn", &turn).is_ok());
        guard["observation"] = json!(1);
        guard["state"] = json!("revalidate");
        assert_eq!(broker.exchange("/guard", &guard).unwrap(), json!(false));
        assert!(
            broker
                .ready()
                .unwrap_err()
                .to_string()
                .contains("fresh sender and guard")
        );
        let mut ack = sender.clone();
        ack["operation_id"] = json!("stale");
        ack["state"] = json!("submitted");
        assert!(broker.exchange("/exchange", &ack).is_err());
        assert_eq!(broker.exchange("/guard", &guard).unwrap(), json!(false));
        guard["state"] = json!("");
        assert_eq!(broker.exchange("/guard", &guard).unwrap(), json!(false));
        assert!(broker.exchange("/exchange", &sender).is_ok());
        guard["state"] = json!("revalidate");
        assert_eq!(broker.exchange("/guard", &guard).unwrap(), json!(true));
        assert!(broker.ready().is_err());
        assert!(broker.exchange("/activity", &activity).is_err());
        guard["state"] = json!("");
        assert_eq!(broker.exchange("/guard", &guard).unwrap(), Value::Null);
        assert_eq!(broker.ready().unwrap(), native);
        assert!(broker.exchange("/turn", &turn).is_err());
        turn["observation"] = json!(1);
        turn["turn"] = json!({"turn_id":"old","state":"completed","reason":"answer"});
        assert!(broker.exchange("/turn", &turn).is_err());
        turn["turn"] = json!({"turn_id":"current","state":"running"});
        assert!(broker.exchange("/turn", &turn).is_ok());
        activity["observation"] = json!(1);
        assert!(broker.exchange("/activity", &activity).is_err());
        activity["external_input"] = json!(2);
        assert!(broker.exchange("/activity", &activity).is_ok());
        let mut other_guard = guard.clone();
        other_guard["worker"]["generation"] = json!("7378b719-b46f-4af0-ba50-88c4605ad632");
        assert!(broker.exchange("/guard", &other_guard).is_err());
        guard["state"] = json!("revoked");
        assert!(broker.exchange("/guard", &guard).is_ok());
        guard["state"] = json!("revalidate");
        guard["observation"] = json!(2);
        assert!(broker.exchange("/guard", &guard).is_err());
        assert!(broker.ready().unwrap_err().to_string().contains("retired"));
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn private_http_requires_one_exact_authorization_and_bounded_body() {
        let prefix = "POST /guard HTTP/1.1\r\nAuthorization: Bearer example\r\n";
        let parse = |headers: &str| {
            read_request(
                &mut format!("{prefix}{headers}\r\n{{}}").as_bytes(),
                "Bearer example",
            )
        };
        assert_eq!(
            parse("Content-Length: 2\r\n").unwrap(),
            ("/guard".into(), json!({}))
        );
        assert!(parse("Content-Length: 2\r\nContent-Length: 2\r\n").is_err());
        assert!(parse("Content-Length: 2\r\nAuthorization: Bearer fake\r\n").is_err());
        assert!(parse("Content-Length: 20000\r\n").is_err());
    }
}
