//! Real owner callbacks, control grant, guarded RPC, slot writers and room. Only the peers are synthetic.
use super::*;
use crate::{
    ipc::guarded::{Guard, LAUNCH, Outcome},
    supervisor::late_mail_peer,
};
use std::{
    env,
    net::Shutdown,
    os::unix::net::UnixStream,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

struct Peer {
    stop: Arc<AtomicBool>,
    task: Option<thread::JoinHandle<io::Result<Vec<String>>>>,
}

impl Peer {
    fn start(dir: &Path) -> io::Result<Self> {
        let socket = dir.join("daemon.sock");
        let listener = runtime::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let lock = dir.join(".rust-state-writer.lock");
        let lease = runtime::lock(&lock)?;
        let pin = late_mail_peer::route(dir, &socket)?;
        let pid = std::process::id();
        runtime::write_json(
            &dir.join(".rust-late-mail-owner-v1.json"),
            &json!({
                "route":pin,"pid":pid,"birth":runtime::birth(pid)?,"socket":late_mail_peer::socket_identity(&socket)?,
                "lock":runtime::held_lock_identity(&lock)?
            }),
        )?;
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let root = dir.to_owned();
        let task = thread::spawn(move || {
            let _lease = lease;
            let endpoint = field(&pin, "endpoint");
            let mut rows: Vec<Value> = Vec::new();
            let mut runtimes = std::collections::HashMap::new();
            let mut launched = Vec::new();
            let mut startup = 0;
            while !done.load(Ordering::Acquire) {
                let (mut peer, _) = match listener.accept() {
                    Ok(next) => next,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(2));
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                peer.set_nonblocking(false)?;
                peer.set_read_timeout(Some(WAIT))?;
                let hello = runtime::read_control(&mut peer)?;
                assert_eq!(hello["op"], "hello");
                runtime::write_control(
                    &mut peer,
                    &json!({"op":"hello","protocol_version":1,
                    "endpoint_id":endpoint,"late_mail_route":pin,"capabilities":hello["capabilities"]}),
                )?;
                let Ok(request) = runtime::read_control(&mut peer) else {
                    continue;
                };
                let op = field(&request, "op");
                let mut response = match op {
                    LAUNCH => {
                        let guard: Guard = serde_json::from_value(request["guard"].clone())?;
                        let agent = &guard.agent;
                        assert_eq!(request["request_hash"], guard.fingerprint("", "")?);
                        let dir = slots::directory(&root, agent)?;
                        let state = runtime::read_json(&dir.join("rust-text-v1.json"))?;
                        let manager = &state["manager"];
                        assert_eq!(manager["voice_launch"], request["guard"]);
                        let launch = &manager["launch"];
                        let scope = crate::discord::native_manager_enrollment_at(&root, launch)?;
                        assert_eq!(scope["discussion_slot"], *agent);
                        assert_eq!(scope["launch"], *launch);
                        let call_auth = || -> io::Result<Vec<u8>> {
                            let mut socket = UnixStream::connect(root.join("call-auth.sock"))?;
                            socket.set_read_timeout(Some(Duration::from_millis(250)))?;
                            socket
                                .write_all(&serde_json::to_vec(&json!({"voice_launch":guard}))?)?;
                            socket.shutdown(Shutdown::Write)?;
                            let mut reply = Vec::new();
                            socket.take(2).read_to_end(&mut reply)?;
                            Ok(reply)
                        };
                        assert_eq!(call_auth()?, b"y");
                        assert!(call_auth()?.is_empty());
                        let id = format!("{endpoint}/{}", runtime::random_id()?);
                        let instance = runtime::random_id()?;
                        let m = &launch["manager"];
                        let binding = json!({"session":id,"session_instance":instance,"provider":agent,
                            "conversation_id":m["conversation_id"],"native_session_id":runtime::random_id()?,
                            "native_generation":"native","observation_generation":"observed","login_epoch":"account"});
                        rows.push(json!({"id":id,"endpoint_id":endpoint,"role":"manager","agent":agent,
                            "cwd":root,"manager_conversation_id":m["conversation_id"],
                            "status":{"Process":"running"},"capabilities":{"session_instance":instance}}));
                        runtimes.insert(
                            id.clone(),
                            json!({"binding":binding,"native_cli":true,
                            "bridge_socket":m["bridge_socket"],"auth_file":m["auth_file"],
                            "ready_for_input":true,"turn":{"state":"idle","external_input":0}}),
                        );
                        launched.push(agent.clone());
                        json!({"guard":guard,"request_hash":request["request_hash"],"operation_outcome":Outcome::Applied(id)})
                    }
                    "manager_runtime" => {
                        let id = field(&request, "session_id");
                        let status = &runtimes[id];
                        assert_eq!(
                            request["manager_runtime_request"]["session_instance"],
                            status["binding"]["session_instance"]
                        );
                        // Real Claude reports guard_loading both before and after binding.
                        if status["binding"]["provider"] == "claude" && startup < 2 {
                            use crate::providers::claude_input::ManagerHold;
                            startup += 1;
                            if startup == 1 {
                                runtime::write_control(
                                    &mut peer,
                                    &json!({"op":"error",
                                    "endpoint_id":endpoint, "session_id":id, "error_code":ManagerHold::CODE,
                                    "claude_hold":ManagerHold::GuardLoading}),
                                )?;
                                continue;
                            }
                            let mut loading = status.clone();
                            loading["claude_hold"] = json!(ManagerHold::GuardLoading);
                            loading["ready_for_input"] = json!(false);
                            loading["turn"]["state"] = json!("unknown");
                            json!({"session_id":id,"manager_runtime":loading})
                        } else {
                            json!({"session_id":id,"manager_runtime":status})
                        }
                    }
                    "list" => json!({"sessions":rows}),
                    _ => panic!("unexpected supervisor operation {op}"),
                };
                response["op"] = json!(op);
                response["endpoint_id"] = json!(endpoint);
                runtime::write_control(&mut peer, &response)?;
            }
            Ok(launched)
        });
        Ok(Self {
            task: Some(task),
            stop,
        })
    }

    fn finish(&mut self) -> io::Result<Vec<String>> {
        self.stop.store(true, Ordering::Release);
        let task = self.task.take().unwrap();
        task.thread().unpark();
        task.join()
            .map_err(|_| io::Error::other("voice supervisor fixture panicked"))?
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        if self.task.is_some() {
            let _ = self.finish();
        }
    }
}

fn voice(h: &mut Harness, agent: &str) {
    let text = h.command("voice", json!([{"name":"agent","type":3,"value":agent}]));
    assert!(text.starts_with("Received."), "{text}");
}
fn notice(h: &Harness, n: usize) -> String {
    eventually(|| h.bot.remote.lock().unwrap().notices.len() > n);
    h.bot.remote.lock().unwrap().notices[n]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn dispatch(h: &mut Harness, kind: &str, data: Value) -> io::Result<()> {
    h.sequence += 1;
    gateway::send(
        &mut h.gateway,
        json!({"op":0,"t":kind,"s":h.sequence,"d":data}),
    )
}

fn presence(h: &mut Harness, user: &str, entered: bool) -> io::Result<()> {
    dispatch(
        h,
        "VOICE_STATE_UPDATE",
        json!({
            "guild_id":"455","channel_id":entered.then_some("566"),"user_id":user,
            "session_id":format!("session-{user}"), "member":{"user":{"id":user,"bot":user=="122"}},
            "mute":false,"deaf":false,"self_mute":false,"self_deaf":false,"suppress":false,
        }),
    )
}

fn expect_move(h: &mut Harness, channel: Option<&str>) {
    let event: Value = serde_json::from_str(h.gateway.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(event["op"], 4);
    assert_eq!(event["d"]["guild_id"], "455");
    assert_eq!(event["d"]["channel_id"], json!(channel));
}

#[test]
fn private_voice_starts_verified_slots_and_clears_failed_setup() -> io::Result<()> {
    // Claude runtime verification reads process HOME and PATH. Isolate both from the owner.
    if env::var_os("SWARM_TEST_VOICE_PEER").is_none() {
        let dir = crate::test_temp::root().join(runtime::random_id()?);
        runtime::private_dir(&dir)?;
        for (binary, version) in [
            ("codex", "codex-cli 0.179.0"),
            ("claude", "2.1.353 (Claude Code)"),
        ] {
            let path = dir.join(binary);
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\ncase \"$*\" in\n--version) echo '{version}';;\n'login status'|'auth status') exit 0;;\n*) exit 1;;\nesac\n"
                ),
            )?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
        for stage in ["bound", "prepared"] {
            let result = Command::new(env::current_exe()?)
                .env_clear()
                .env("TMPDIR", crate::test_temp::root())
                .env("HOME", &dir)
                .env("PATH", &dir)
                .env("SWARM_TEST_VOICE_PEER", stage)
                .args([
                    "--exact",
                    concat!(
                        module_path!(),
                        "::private_voice_starts_verified_slots_and_clears_failed_setup"
                    )
                    .split_once("::")
                    .unwrap()
                    .1,
                    "--nocapture",
                ])
                .status();
            assert!(result?.success() && fs::read_to_string(dir.join("complete"))? == stage);
        }
        fs::remove_dir_all(dir)?;
        return Ok(());
    }
    let home = env::var("HOME").unwrap();
    assert_eq!(env::var("PATH").unwrap(), home);
    let bot = Bot::new();
    let dir = bot.place.dir.clone();
    runtime::write_atomic(&dir.join("daemon.env"), |file| {
        writeln!(file, "PATH={home}\nHOME={home}")
    })?;
    runtime::write_json(
        &dir.join("voice-port"),
        &json!(LOOPBACK_FIXTURE_PORT.get().unwrap()),
    )?;
    let mut cfg = bot.place.load()?;
    let helper = dir.join("helper");
    fs::write(
        &helper,
        r#"test "$3" = "--check" && exit 0
read -r start
printf '%s\n' '{"type":"gateway","data":{"op":4,"d":{"guild_id":"455","channel_id":"566","self_deaf":false,"self_mute":false}}}'
read -r first
read -r second
printf '%s\n' '{"type":"ready"}'
while read -r frame; do
    case "$frame" in *'"type":"play"'*) : > "$0.cue";; esac
done
"#,
    )?;
    cfg.0["calls"]["helper_path"] = json!(helper);
    runtime::write_json(&dir.join(config::CONFIG), &cfg.0)?;
    bot.cmd("install --voice-command")?;
    let mut h = Harness::installed(bot)?;
    let mut peer = Peer::start(&dir)?;
    h.controls.endpoint.state.voice.use_loopback_permissions();
    let mut inbox = Inbox::open(&dir, &h.cfg)?;
    inbox.enable_replies("100")?;
    h.controls.open_slots()?;
    h.controls.ready();
    h.controls.tick(&mut inbox, None, true)?;
    let _blocked_primary = inbox.late_writer()?;
    dispatch(
        &mut h,
        "GUILD_CREATE",
        json!({"id":"455","channels":[{"id":"566","type":2}],"voice_states":[]}),
    )?;
    h.heartbeat();
    h.bot.remote.lock().unwrap().failed_callback = true;
    voice(&mut h, "codex");
    eventually(|| h.controls.status()["missed"] == 1 && h.controls.status()["quiescent"] == true);
    assert_eq!(h.bot.remote.lock().unwrap().permission_checks, 0);
    assert!(h.bot.remote.lock().unwrap().notices.is_empty());
    h.bot.remote.lock().unwrap().deny_voice = true;
    voice(&mut h, "codex");
    assert!(notice(&h, 0).contains("Voice could not start"));
    assert!(
        h.command("status", json!([]))
            .contains("Voice could not start")
    );
    assert!(!dir.join("v-c").exists());
    assert_eq!(h.bot.remote.lock().unwrap().permission_checks, 1);
    h.bot.remote.lock().unwrap().deny_voice = false;
    for (index, agent) in ["codex", "claude", "codex"].into_iter().enumerate() {
        voice(&mut h, agent);
        let receipt = notice(&h, index + 1);
        assert!(
            receipt.contains(&format!("{agent} is ready"))
                && receipt.contains("<#566>")
                && receipt.contains("Join Voice")
                && receipt.contains("Wait for the tone"),
            "{receipt}"
        );
        let status = h.command("status", json!([]));
        assert!(
            status.contains("Voice · armed") && !status.contains("Voice could not start"),
            "{status}"
        );
        let ledger = runtime::read_json(&slots::directory(&dir, agent)?.join("rust-text-v1.json"))?;
        assert_eq!(ledger["manager"]["binding"]["provider"], agent);
        // Do not provide audio or invoke hosted speech. The helper only sinks the local ready cue.
        if index < 2 {
            presence(&mut h, "233", true)?;
            expect_move(&mut h, Some("566"));
            presence(&mut h, "122", true)?;
            dispatch(
                &mut h,
                "VOICE_SERVER_UPDATE",
                json!({"guild_id":"455","endpoint":"voice.invalid","token":"synthetic"}),
            )?;
            eventually(|| dir.join("helper.cue").is_file());
            assert!(
                h.command("status", json!([]))
                    .contains("Voice · encrypted ready")
            );
        }
        assert!(h.command("hangup", json!([])).contains("Voice stopped"));
        if index < 2 {
            expect_move(&mut h, None);
            presence(&mut h, "122", false)?;
            presence(&mut h, "233", false)?;
            h.heartbeat();
            fs::remove_file(dir.join("helper.cue"))?;
        }
        eventually(|| h.controls.status()["quiescent"] == true);
        assert!(h.command("status", json!([])).contains("Voice · waiting"));
        h.heartbeat();
    }
    assert!(inbox.manager().is_null());
    // Keep the first writer paused at its card edit until the second sees disconnect.
    let (arrived, wait) = std::sync::mpsc::channel();
    let (release, paused) = std::sync::mpsc::channel();
    let stage = env::var("SWARM_TEST_VOICE_PEER").unwrap();
    let prepared = stage == "prepared";
    let codex = handoff_after_binding(&h, "codex", Some((arrived, paused)), prepared)?;
    wait.recv_timeout(WAIT).unwrap();
    let claude = handoff_after_binding(&h, "claude", None, prepared)?
        .join()
        .unwrap();
    drop(release);
    codex.join().unwrap()?;
    claude?;
    assert_eq!(peer.finish()?, ["codex", "claude"]);
    assert_eq!(h.controls.status()["missed"], 1);
    fs::write(Path::new(&home).join("complete"), stage)?;
    Ok(())
}

type Pause = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

fn handoff_after_binding(
    h: &Harness,
    agent: &'static str,
    pause: Option<Pause>,
    prepared: bool,
) -> io::Result<thread::JoinHandle<io::Result<Value>>> {
    use crate::discord::verify_prepared_connector_input;
    use crate::discord::{
        mail_wake, manager::Manager, verify_bound_connector_input, verify_connector_input,
    };
    use crate::providers::{codex_proof, codex_receipt};
    use crate::supervisor::{mail, mail_store};
    let endpoint = h.controls.endpoint.clone();
    let epoch = h.controls.epoch;
    let root = h.bot.place.dir.clone();
    let writer = endpoint.state.slots.get().unwrap().writer(agent)?;
    let signal = writer.clone();
    let check = move |cfg: &Config, inbox: &mut Inbox| -> io::Result<Value> {
        let mut manager = inbox.manager().clone();
        let scope = crate::discord::native_manager_enrollment_at(&root, &manager["launch"])?;
        let owner = Manager::new(cfg)?;
        let status = json!({"ready_for_input":true,"binding":manager["binding"],"turn":{"state":"idle","external_input":0}});
        let id = ((spawn::now_ms() - 1_420_070_400_000) << 22).to_string();
        let row=inbox.admit(&json!({"id":id,"type":0,"author":{"id":"233"},"channel_id":"344","content":"continue","attachments":[]}))?.unwrap();
        let request = owner.composer(&row, &status, "")?;
        let op = codex_receipt::operation()?;
        manager["input"] = json!({"source_id":id,"operation":op,"composer":request});
        inbox.cutover(&id, field(&row, "revision"), manager.clone())?;
        verify_connector_input(&scope, &op, &request, Some(&root))?;
        assert!(verify_bound_connector_input(&scope, &op, &request, Some(&root)).is_err());
        let bind = |op: &str, c: &Value| {
            codex_receipt::bind(
                &root.join("rust-v1"),
                op,
                field(c, "session"),
                field(c, "session_instance"),
                field(c, "text"),
            )
        };
        bind(&op, &request)?;
        let interrupt = || -> io::Result<()> {
            if pause.is_none() {
                endpoint.disconnected(epoch);
            } else {
                signal.request_repair()?;
            }
            Ok(())
        };
        if !prepared {
            interrupt()?;
            let denied = verify_connector_input(&scope, &op, &request, Some(&root)).unwrap_err();
            assert!(
                denied
                    .get_ref()
                    .is_some_and(|e| e.is::<codex_receipt::SelectedUnavailable>())
            );
        }
        verify_bound_connector_input(&scope, &op, &request, Some(&root))?;
        let mut changed = request.clone();
        changed["text"] = json!("different");
        assert!(verify_bound_connector_input(&scope, &op, &changed, Some(&root)).is_err());
        // The final provider-side check after preparation sees the same admitted request.
        verify_bound_connector_input(&scope, &op, &request, Some(&root))?;
        manager["input"]["turn_id"] = json!("fixture-turn");
        inbox.settled_input(&id, manager.clone())?;

        // The worker note remains queued. Reading it is deferred until history is repaired.
        let binding = &manager["binding"];
        let (ep, parent) = field(&request, "session").split_once('/').unwrap();
        let worker = json!({"Discussion":binding["conversation_id"],"Parent":parent,
            "Session":format!("{ep}/worker-{agent}"),"Instance":"worker","Attempt":format!("job-{agent}"),
            "Agent":"codex","Project":"private","ParentInputHash":mail::parent_hash(field(&request["manager_admission"],"nonce"))});
        let note =
            mail_store::fixture_submit(&root, &worker, &format!("note-{agent}"), "needs-input")?;
        let key = mail_wake::key(&note)?;
        let mut source = inbox.message(&id).clone();
        source["operation_id"] = json!(format!("mail_{key}"));
        source["revision"] = json!(key);
        source["text"] = json!(mail_wake::text(
            &note,
            crate::manager_prompt::input_budget_version(agent, "", true, 1)
        )?);
        let wake = owner.composer(&source, &status, "")?;
        let op = codex_receipt::operation()?;
        manager["input"] = json!({"source_id":id,"operation":op,"composer":wake,
            "worker_wake":{"id":note["ID"],"binding":mail_wake::identity(&note),"key":key,
                "owner_revision":row["revision"],"note_digest":mail_wake::note_digest(&note)?}});
        inbox.set_manager(manager)?;
        mail_wake::verify(inbox.late_data(), &scope, &root, &wake)?;
        if prepared {
            verify_connector_input(&scope, &op, &wake, Some(&root))?;
        }
        bind(&op, &wake)?;
        if prepared {
            verify_bound_connector_input(&scope, &op, &wake, Some(&root))?;
            let native = root.join("rust-v1").join(parent);
            runtime::private_dir(&native)?;
            let binding = &wake["manager_admission"]["binding"];
            let mut ledger = codex_proof::Ledger::open(&native, binding)?;
            let admitted =
                || verify_prepared_connector_input(&scope, &op, &wake, Some(&root), &native);
            assert!(
                admitted().is_err(),
                "operation binding alone is insufficient"
            );
            let nonce = field(&wake["manager_admission"], "nonce");
            let text = field(&wake, "text");
            ledger.prepare(&op, nonce, text, 0)?;
            codex_receipt::fence_for(
                &native,
                &op,
                field(&wake, "session"),
                "fixture",
                field(binding, "native_session_id"),
                agent,
            )?;
            let marker = json!({"operation_id":op,"state":"outcome_unknown","session":wake["session"],
                "session_instance":wake["session_instance"],"native_session_id":binding["native_session_id"],"agent":agent});
            codex_receipt::save(&native, &op, &codex_receipt::hash(text), &marker)?;
            interrupt()?;
            admitted()?;
            assert!(
                verify_prepared_connector_input(&scope, &op, &wake, Some(&root), &root).is_err()
            );
            assert_eq!(
                mail_store::lookup(&root, &worker, field(&note, "ID"))?["State"],
                "queued"
            );
        }
        let error = verify_connector_input(&scope, &op, &wake, Some(&root)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            verify_bound_connector_input(&scope, &op, &wake, Some(&root))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            mail_store::lookup(&root, &worker, field(&note, "ID"))?["State"],
            "queued"
        );
        if let Some((arrived, wait)) = pause {
            arrived.send(()).unwrap();
            assert_eq!(
                wait.recv_timeout(WAIT),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            );
        }
        Ok(Value::Null)
    };
    Ok(thread::spawn(move || {
        writer.apply(move |cfg, inbox, _, _| check(cfg, inbox))
    }))
}
