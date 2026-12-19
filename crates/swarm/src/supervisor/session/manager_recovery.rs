//! A failed manager reservation is never itself replayable.
use super::{Prepared, Session, codex_receipt, field, fs, io, leader_gone, runtime, socket_quiet};
use crate::supervisor::{State, manager, reliable};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

const WAIT: &str = "manager-resume-wait.json";
const UNVERIFIED: &str = "resume_unverified";

pub(super) struct Waiter {
    dir: PathBuf,
    token: String,
    pid: u32,
    birth: u64,
}

impl Waiter {
    // The supervisor that actually waited on its Child is the only writer of this receipt.
    pub(super) fn record(self) -> io::Result<()> {
        let exit = super::exit_report(&self.dir, &self.token)?;
        let refusal = &exit["resume_refusal"];
        if refusal["pid"] == self.pid && refusal["birth"] == self.birth {
            runtime::write_json(
                &self.dir.join(WAIT),
                &json!({
                    "schema":1, "exit_hash":codex_receipt::hash(&exit.to_string()),
                    "waited_at":crate::ipc::spawn::now_ms()
                }),
            )?;
        }
        Ok(())
    }
}

impl Session {
    // A restarted connector has a new listener. Only an unclaimed rollover may adopt it.
    pub(in crate::supervisor) fn rebind_unstarted_recovery(
        &self,
        prepared: &Prepared,
    ) -> io::Result<Option<Session>> {
        if prepared.manager["resume_recovery"].is_null()
            || self.manager["bridge_issuer"] == prepared.manager["bridge_issuer"]
        {
            return Ok(None);
        }
        let mut scope = self.manager.clone();
        scope["bridge_issuer"] = prepared.manager["bridge_issuer"].clone();
        let path = self.dir.join("session.json");
        let mut meta = runtime::read_json(&path)?;
        if scope != prepared.manager
            || meta["id"] != self.id
            || meta["token"] != self.token
            || meta["manager"] != self.manager
            || meta["provider"]["identity"] != prepared.provider.identity
            || meta["provider"]["version"] != prepared.provider.version
            || meta["provider"]["executable"] != json!(prepared.provider.executable)
            || meta["cwd"] != json!(prepared.cwd)
            || fs::read_dir(&self.dir)?
                .any(|item| !item.is_ok_and(|entry| entry.file_name() == "session.json"))
        {
            return Err(refused());
        }
        meta["manager"] = scope;
        runtime::write_json(&path, &meta)?;
        Self::load(self.dir.clone()).map(Some)
    }

    pub(super) fn resume_waiter(&self, pid: u32) -> Option<Waiter> {
        if self.agent != "codex" || manager::native_resume(&self.manager).is_none() {
            return None;
        }
        Some(Waiter {
            dir: self.dir.clone(),
            token: self.token.clone(),
            pid,
            birth: runtime::birth(pid).ok()?,
        })
    }

    fn refusal_time(&self, exit: &Value, thread: &str) -> Option<u64> {
        let dir = &self.dir;
        let meta = runtime::read_json(&dir.join("session.json")).ok()?;
        let refusal = &exit["resume_refusal"];
        let wait = runtime::read_json(&dir.join(WAIT)).ok()?;
        if meta["id"] != self.id
            || meta["token"] != self.token
            || meta["manager"] != self.manager
            || meta["provider"]["name"] != "codex"
            || meta["provider"]["mode"] != "managed"
            || !meta["checkout"].is_null()
            || !meta["mailbox"].is_null()
            || !meta["schedule"].is_null()
            || !meta["codex_resume"].is_null()
            || self.manager["launch"]["initial_prompt"] != ""
            || !exit["code"].is_null()
            || !exit["signal"].is_null()
            || !exit["error"].is_string()
            || refusal["kind"] != "missing_rollout_before_pty_v1"
            || refusal["thread"] != thread
            || refusal["reservation_hash"] != codex_receipt::hash(&meta.to_string())
            || wait["schema"] != 1
            || wait["exit_hash"] != codex_receipt::hash(&exit.to_string())
            || !refusal["birth"].is_u64()
            || !refusal["app_server_birth"].is_u64()
            || refusal["pid"] == refusal["app_server_pid"]
            || !leader_gone(refusal, "pid", "birth").ok()?
            || !leader_gone(refusal, "app_server_pid", "app_server_birth").ok()?
            || !socket_quiet(&dir.join("b")).ok()?
            || !runtime::read_private(&dir.join("claimed"), 0)
                .ok()?
                .is_empty()
        {
            return None;
        }
        // A PTY owner, native ledger, admission, or any unrecognised artifact is a hold.
        for item in fs::read_dir(dir).ok()? {
            match item.ok()?.file_name().to_str()? {
                "session.json" | "exit.json" | "claimed" | "codex-profile.json" | "b" | WAIT => {}
                _ => return None,
            }
        }
        self.verify_effective().ok()?;
        wait["waited_at"].as_u64().filter(|at| *at > 0)
    }

    fn recovery(
        &self,
        scope: &Value,
        intent: &Value,
        receipt: &Value,
    ) -> Result<Value, &'static str> {
        let saved = &self.manager;
        let request = &saved["resume_request"];
        let binding = &request["binding"];
        let current = &intent["manager"];
        let thread = field(binding, "native_session_id");
        if self.agent != "codex"
            || manager::native_resume(saved).is_none()
            || !codex_receipt::canonical_thread(thread)
            || receipt["schema"] != 1
            || receipt["state"] != "outcome_unknown"
            || receipt["session_id"] != self.id
            || receipt["request_hash"] != saved["request_hash"]
            || receipt["operation_id"] != saved["launch_operation"]
            || current["resume_request"] != *request
            || !current["binding"].is_null()
            || !current["session"].is_null()
            || !current["launch_after"].is_null()
            || request["generation"]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                != current["generation"].as_u64()
            || [
                "launch",
                "endpoint_id",
                "installation_id",
                "application_id",
                "owner_id",
                "channel_id",
                "guild_id",
                "supervisor_socket",
                "projects",
                "credential_hash",
                "late_mail",
            ]
            .iter()
            .any(|key| scope[*key] != saved[*key])
        {
            return Err(UNVERIFIED);
        }
        let exit = self.verified_exit().ok_or("launch_unconfirmed")?;
        // Legacy exit text is diagnostic only. Only the typed, reaped receipt below can advance.
        if exit["error"] == manager::IDLE_RESUME_UNPROVEN {
            return Err("idle_resume_unproven");
        }
        let waited = self.refusal_time(&exit, thread).ok_or(UNVERIFIED)?;
        let source = crate::discord::resume_source(intent).ok_or("recovery_source_changed")?;
        if saved["resume_source"] != source {
            return Err("recovery_source_changed");
        }
        if !saved["account"].is_string()
            || saved["account"] != binding["login_epoch"]
            || manager::account(std::path::Path::new(field(saved, "account_home")))
                .ok()
                .as_deref()
                != saved["account"].as_str()
        {
            return Err(UNVERIFIED);
        }
        let attempt = match &saved["resume_recovery"] {
            Value::Null => 1,
            prior if prior["attempt"] == 1 => 2,
            _ => return Err("recovery_exhausted"),
        };
        Ok(json!({
            "attempt":attempt,"operation_id":receipt["operation_id"], "request_hash":receipt["request_hash"],
            "session_id":self.id,"session_instance":self.incarnation(),"source":source,
            "retirement":manager::retirement_id(request).map_err(|_| UNVERIFIED)?,
            "retry_after":waited.saturating_add(manager::REPLACEMENT_BACKOFF_MS)
        }))
    }
}

fn marker(id: &str, owner: &Value) -> Value {
    json!({"session_id":id,"operation_id":owner["launch_operation"],"request_hash":owner["request_hash"]})
}

fn parked(state: &State, sessions: &BTreeMap<String, Arc<Session>>, request: &Value) -> bool {
    let binding = &request["binding"];
    field(binding, "session")
        .strip_prefix(&format!("{}/", state.endpoint))
        .and_then(|id| sessions.get(id))
        .is_some_and(|previous| {
            previous.agent == "codex"
                && previous.owns_manager(field(binding, "conversation_id"))
                && previous.incarnation() == binding["session_instance"]
                && previous.manager_parked(request).unwrap_or(false)
        })
}

pub(in crate::supervisor) fn status(state: &State, scope: &Value, receipt: &Value) -> Value {
    let result = (|| {
        let data = crate::discord::connector_intent(scope).map_err(|_| UNVERIFIED)?;
        let current = &data["manager"];
        if current["launch_operation"] != receipt["operation_id"]
            || !current["session"].is_null()
            || !current["binding"].is_null()
            || !current["input"].is_null()
        {
            return Err(UNVERIFIED);
        }
        let _gate = state.launch_gate.lock().unwrap();
        let sessions = state.sessions.read().unwrap();
        let failed = sessions
            .get(field(receipt, "session_id"))
            .ok_or(UNVERIFIED)?;
        if failed.manager["resume_recovery"] != current["resume_recovery"] {
            return Err(UNVERIFIED);
        }
        let proof = failed.recovery(scope, &data, receipt)?;
        let key = Sha256::digest(field(&scope["launch"]["manager"], "conversation_id"));
        let path = state
            .root
            .join("manager-launches")
            .join(format!("{key:x}.json"));
        if !parked(state, &sessions, &current["resume_request"])
            || runtime::read_json(&path).map_err(|_| UNVERIFIED)?
                != marker(&failed.id, &failed.manager)
        {
            return Err(UNVERIFIED);
        }
        Ok(proof)
    })();
    match result {
        Ok(proof) => json!({"proof":proof}),
        Err(reason) => json!({"hold":reason}),
    }
}

fn refused() -> io::Error {
    io::Error::other("manager resume recovery lost the exact failed reservation")
}

pub(in crate::supervisor) fn rollover(
    state: &State,
    sessions: &BTreeMap<String, Arc<Session>>,
    prepared: &Prepared,
    recorded: Option<&Value>,
    existing: Option<&Session>,
) -> io::Result<String> {
    let scope = &prepared.manager;
    let claim = &scope["resume_recovery"];
    let old = field(claim, "operation_id");
    let receipt = reliable::receipt(state, old)?.ok_or_else(refused)?;
    let failed = sessions
        .get(field(&receipt, "session_id"))
        .ok_or_else(refused)?;
    let intent = crate::discord::connector_intent(scope)?;
    let current = &intent["manager"];
    let proof = failed
        .recovery(scope, &intent, &receipt)
        .map_err(|_| refused())?;
    let meta = runtime::read_json(&failed.dir.join("session.json"))?;
    let provider = &meta["provider"];
    let record = recorded.ok_or_else(refused)?;
    let previous = &current["resume_request"];
    if proof != *claim
        || current["resume_recovery"] != proof
        || !parked(state, sessions, &current["resume_request"])
        || current["launch_operation"] != scope["launch_operation"]
        || scope["launch_operation"] == old
        || current["resume_request"] != scope["resume_request"]
        || scope["request_hash"] != receipt["request_hash"]
        || scope["resume_source"] != proof["source"]
        || provider["identity"] != prepared.provider.identity
        || provider["version"] != prepared.provider.version
        || provider["executable"] != json!(prepared.provider.executable)
        || meta["cwd"] != json!(prepared.cwd)
        || scope["account"] != failed.manager["account"]
        || scope["account_home"] != failed.manager["account_home"]
        || (scope["reconstruct"] == true) != (proof["attempt"] == 2)
        || current["reconstruct"] != scope["reconstruct"]
        || proof["attempt"] == 2
            && current["successor_note"]
                != crate::manager_prompt::successor_note(
                    "parked",
                    "codex",
                    field(&previous["binding"], "native_session_id"),
                    field(&previous["binding"], "session"),
                )?
        || proof["retry_after"]
            .as_u64()
            .is_none_or(|at| crate::ipc::spawn::now_ms() < at)
        || *record != marker(&failed.id, &failed.manager)
            && !existing.is_some_and(|s| *record == marker(&s.id, scope))
        || sessions.values().any(|row| {
            row.owns_manager(field(&scope["launch"]["manager"], "conversation_id"))
                && row.id != failed.id
                && !existing.is_some_and(|s| s.id == row.id)
                && row.verified_exit().is_none()
        })
    {
        return Err(refused());
    }
    Ok(failed.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::manager_reservation_tests::fixture;
    use std::os::unix::{
        fs::{PermissionsExt, symlink},
        net::UnixListener,
        process::CommandExt,
    };
    use std::process::{Command, Stdio};

    const CHILD: &str = "supervisor::session::manager_recovery::tests::native_process";
    const THREAD: &str = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";

    #[test]
    fn native_process() {
        if let Ok(dir) = std::env::var("FIXTURE_SESSION") {
            std::process::exit(crate::shim::run(&["--rust-session".into(), dir]).into());
        }
        let Ok(socket) = std::env::var("FIXTURE_SERVER") else {
            return;
        };
        let listener = UnixListener::bind(socket.strip_prefix("unix://").unwrap()).unwrap();
        let mut peer = tungstenite::accept(listener.accept().unwrap().0).unwrap();
        for (id, method) in [(1, "initialize"), (0, "initialized"), (2, "thread/resume")] {
            let req: Value = serde_json::from_str(peer.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(req["method"], method);
            if id == 0 {
                continue;
            }
            assert_eq!(req["id"], id);
            let reply = if id == 1 {
                json!({"id":1,"result":{"userAgent":"fixture"}})
            } else {
                assert_eq!(
                    req["params"],
                    json!({"threadId":THREAD,"excludeTurns":true})
                );
                json!({"id":2,"error":{"code":-32600,"message":format!("no rollout found for thread id {THREAD}")}})
            };
            peer.send(tungstenite::Message::Text(reply.to_string().into()))
                .unwrap();
        }
        // The shim must contain and wait for this group before issuing its witness.
        let _ = peer.read();
    }

    #[test]
    fn only_a_reaped_refusal_can_spend_the_failed_marker_once() -> io::Result<()> {
        let base = crate::test_temp::root()
            .canonicalize()?
            .join(format!("rc-{}", &runtime::random_id()?[..8]));
        let root = base.join("rust-v1");
        let place = base.join("discord");
        let bridge = place.join("manager-v1");
        let auth = bridge.join("bridge.auth");
        runtime::private_dir(&bridge)?;
        runtime::private_dir(&root.join("operations"))?;
        runtime::private_dir(&root.join(".codex"))?;
        runtime::write_atomic(&auth, |file| {
            std::io::Write::write_all(file, "a".repeat(64).as_bytes())
        })?;
        runtime::write_json(
            &root.join(".codex/auth.json"),
            &json!({"auth_mode":"chatgpt","tokens":{"account_id":"test"}}),
        )?;
        symlink(std::env::current_exe()?, root.join("fixture"))?;
        fs::write(
            root.join("codex"),
            format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo codex-cli 0.167.0; exit; fi\n[ \"$1\" = app-server ] || exit 44\nexport FIXTURE_SERVER=\"$3\"\nexec \"$HOME/fixture\" --exact {CHILD}\n"
            ),
        )?;
        fs::set_permissions(root.join("codex"), fs::Permissions::from_mode(0o700))?;
        let state = fixture(&root, BTreeMap::new());
        let request = json!({"launch":{"agent":"codex","cwd":root,
            "env":[format!("PATH={}",root.display()),format!("HOME={}",root.display())]}});
        let listener = runtime::bind(&bridge.join("bridge.sock"))?;
        let config = json!({"version":1,"name":"fixture","enabled":true,"mode":"personal","manager_cli":"codex",
            "installation_id":"fixture","application_id":"2","owner_id":"3","dm_channel_id":"4",
            "token_file":base.join("token"),"work_dir":root,"daemon_socket":state.socket});
        runtime::write_json(&place.join("config.json"), &config)?;
        runtime::write_json(&place.join(".rust-offline-owner.json"), &json!("fixture"))?;
        let enrolled = crate::discord::native_manager_enrollment_at(
            &base,
            &json!({"agent":"codex","manager":{"auth_file":auth}}),
        )?;
        let mut scope = manager::launch_scope(&state, &enrolled["launch"])?;
        let conversation = field(&scope["launch"]["manager"], "conversation_id").to_owned();
        scope["launch_operation"] = json!("first");
        scope["request_hash"] = json!("b".repeat(64));
        let original = state.reserve(&request, &[], Some(scope.clone()), None)?;
        let retire = json!({"generation":1,"binding":{"provider":"codex","conversation_id":conversation,
            "session":format!("fixture/{}",original.id),"session_instance":original.incarnation(),
            "login_epoch":manager::account(&root)?,"native_session_id":THREAD},
            "expected_turn":{"state":"idle","external_input":0},"checkpoint":"c".repeat(64)});
        runtime::write_json(
            &original.dir.join("manager-retire.json"),
            &json!({"token":original.token,"request":retire}),
        )?;
        runtime::write_json(
            &original.dir.join("owner.json"),
            &json!({"token":original.token,"pid":2147483646,"birth":123}),
        )?;
        runtime::write_json(
            &original.dir.join("exit.json"),
            &json!({"token":original.token,"code":0}),
        )?;
        scope["resume_request"] = retire.clone();
        scope["launch_operation"] = json!(crate::ipc::spawn::new_id()?);
        let mut inbox = json!({"version":2,"identity":["fixture","2","3","4",state.socket],"outbox":{},
            "manager":{"generation":2,"launch":scope["launch"],"launch_operation":scope["launch_operation"],"resume_request":retire},
            "messages":{"100":{"state":"prepared","authority":"owner_direct","operation_id":"dm","revision":"verified",
                "route":{"message_id":"100","guild_id":"","channel_id":"4"},"author":{"id":"3"},"text":"hello"}}});
        let ledger = place.join("rust-text-v1.json");
        runtime::write_json(&ledger, &inbox)?;
        scope["resume_source"] = crate::discord::resume_source(&inbox).unwrap();
        let child = state.reserve(&request, &[], Some(scope.clone()), None)?;
        let mut shim = Command::new(std::env::current_exe()?)
            .args(["--exact", CHILD])
            .env_clear()
            .env("HOME", &root)
            .env("PATH", &root)
            .env("FIXTURE_SESSION", &child.dir)
            .stdin(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let waiter = child.resume_waiter(shim.id()).unwrap();
        runtime::write_control(
            &mut shim.stdin.take().unwrap(),
            &json!({"argv":["resume",THREAD]}),
        )?;
        assert_eq!(shim.wait()?.code(), Some(1));
        let exit = runtime::read_json(&child.dir.join("exit.json"))?;
        assert_eq!(exit["resume_refusal"]["thread"], THREAD, "{exit}");
        assert!(!child.dir.join("owner.json").exists());
        let receipt = json!({"schema":1,"state":"outcome_unknown","session_id":child.id,
          "operation_id":scope["launch_operation"],"request_hash":scope["request_hash"]});
        let path = root.join("operations").join(format!(
            "{}.json",
            codex_receipt::hash(field(&receipt, "operation_id"))
        ));
        runtime::write_json(&path, &receipt)?;
        let before = fs::read(&path)?;
        let report = || status(&state, &scope, &receipt);
        assert_eq!(report()["hold"], UNVERIFIED);
        waiter.record()?;
        let allowed = report();
        assert_eq!(allowed["proof"]["attempt"], 1, "{allowed}");
        let owner = runtime::bind(&state.socket)?;
        let _client = std::os::unix::net::UnixStream::connect(&state.socket)?;
        let (peer, _) = owner.accept()?;
        let query = json!({"op":"owner_launch_status","subject_operation_id":receipt["operation_id"],
            "manager_resume_status":scope["launch"]});
        let old_caps = ["owner-launch", "manager-launch"];
        let caps = [
            "owner-launch",
            "manager-launch",
            manager::RESUME_RECOVERY_CAP,
        ];
        let old = reliable::handle(&state, &query, &old_caps, &peer)?;
        assert_eq!(old["operation_outcome"], json!({"state":"outcome_unknown"}));
        let current = reliable::handle(&state, &query, &caps, &peer)?;
        assert_eq!(current["operation_outcome"]["manager_resume"], allowed);
        let mut wrong = query.clone();
        wrong["subject_operation_id"] = json!("different");
        assert!(
            reliable::handle(&state, &wrong, &caps, &peer)?["operation_outcome"]["manager_resume"]
                .is_null()
        );
        runtime::write_json(
            &child.dir.join("exit.json"),
            &json!({"error":manager::IDLE_RESUME_UNPROVEN,"token":child.token}),
        )?;
        assert_eq!(report()["hold"], "idle_resume_unproven");
        runtime::write_json(&child.dir.join("exit.json"), &exit)?;
        for name in [
            "owner.json",
            "manager-binding.json",
            "manager-proof.json",
            "semantic",
            "observation.json",
        ] {
            let file = child.dir.join(name);
            runtime::write_json(&file, &json!({}))?;
            assert!(report()["proof"].is_null(), "{name}");
            fs::remove_file(file)?;
        }
        let mut wait = runtime::read_json(&child.dir.join(WAIT))?;
        wait["waited_at"] = json!(1);
        runtime::write_json(&child.dir.join(WAIT), &wait)?;
        let proof = report()["proof"].clone();
        let mut successor = scope.clone();
        successor["launch_operation"] = json!(crate::ipc::spawn::new_id()?);
        successor["resume_recovery"] = proof.clone();
        inbox["manager"]["launch_operation"] = successor["launch_operation"].clone();
        inbox["manager"]["resume_recovery"] = proof;
        runtime::write_json(&ledger, &inbox)?;
        let launch = |state: &State| state.reserve(&request, &[], Some(successor.clone()), None);
        let marker = root
            .join("manager-launches")
            .join(format!("{}.json", codex_receipt::hash(&conversation)));
        let prior = runtime::read_json(&marker)?;
        let mut changed = config.clone();
        changed["enabled"] = json!(false);
        runtime::write_json(&place.join("config.json"), &changed)?;
        assert!(launch(&state).is_err());
        runtime::write_json(&place.join("config.json"), &config)?;
        inbox["messages"]["100"]["state"] = json!("withdrawn");
        runtime::write_json(&ledger, &inbox)?;
        assert!(launch(&state).is_err());
        inbox["messages"]["100"]["state"] = json!("prepared");
        runtime::write_json(&ledger, &inbox)?;
        let retry = launch(&state)?;
        assert_ne!(retry.id, child.id);
        let restart = || {
            fixture(
                &root,
                [&original, &child, &retry]
                    .into_iter()
                    .map(|s| {
                        (
                            s.id.clone(),
                            Arc::new(Session::load(s.dir.clone()).unwrap()),
                        )
                    })
                    .collect(),
            )
        };
        assert_eq!(launch(&restart())?.id, retry.id);
        runtime::write_json(&marker, &prior)?;
        assert_eq!(launch(&restart())?.id, retry.id);
        assert_eq!(runtime::read_json(&marker)?["session_id"], retry.id);
        drop(listener);
        fs::remove_file(bridge.join("bridge.sock"))?;
        let _replacement = runtime::bind(&bridge.join("bridge.sock"))?;
        let mut rebooted = successor.clone();
        rebooted["bridge_issuer"] =
            manager::launch_scope(&state, &scope["launch"])?["bridge_issuer"].clone();
        let rebound = restart().reserve(&request, &[], Some(rebooted.clone()), None)?;
        assert_eq!(rebound.id, retry.id);
        assert_eq!(rebound.manager["bridge_issuer"], rebooted["bridge_issuer"]);
        runtime::write_atomic(&retry.dir.join("claimed"), |_| Ok(()))?;
        assert!(
            restart()
                .reserve(&request, &[], Some(rebooted), None)
                .is_err()
        );
        assert!(launch(&restart()).is_err());
        assert_eq!(fs::read(&path)?, before);
        assert_eq!(
            runtime::read_json(&ledger)?["messages"]["100"]["state"],
            "prepared"
        );
        fs::remove_dir_all(base)
    }
}
