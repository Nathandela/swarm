use super::*;
use crate::discord::{config, receipt};
use std::io::Write;

fn parent(dir: &Path) -> Config {
    Config(
        json!({"version":1,"enabled":true,"mode":"personal","name":"Primary",
            "installation_id":"test","application_id":"11","owner_id":"22","dm_channel_id":"33",
            "manager_cli":"codex","manager_fallback":"claude","project_access":"vm",
            "work_dir":dir,"token_file":dir.join("token"),"daemon_socket":dir.join("sock"),
            "supervisor":{"state_dir":dir,"log":dir.join("log"),"lock":dir.join("lock")},
            "calls":{"mode":"personal-command","guild_id":"44","room_id":"55","speech_state_dir":dir}
        }),
    )
}

#[test]
fn slots_are_disjoint_and_pinned_independently_of_primary_settings() -> io::Result<()> {
    let mut cfg = parent(Path::new("/fixture"));
    cfg.validate()?;
    let primary = discussion(&cfg)?;
    assert_eq!(primary, discussion_id(&json!(["test", "", "33"]))?);
    let codex = select(&cfg, "codex")?;
    let claude = select(&cfg, "claude")?;
    assert_ne!(discussion(&codex)?, primary);
    assert_ne!(discussion(&codex)?, discussion(&claude)?);
    assert!(codex.validate().is_err());
    assert!(select(&codex, "claude").is_err());
    assert!(select(&cfg, "opencode").is_err());
    assert!(directory(Path::new("/fixture"), "../v-c").is_err());
    assert!(directory(&PathBuf::from("x".repeat(107)), "codex").is_err());
    assert_eq!(cfg.text("manager_fallback"), "claude");
    assert!(codex.text("manager_fallback").is_empty());
    assert!(
        claude
            .manager_capabilities()
            .contains(&crate::ipc::guarded::CAP)
    );
    cfg.0["manager_cli"] = json!("claude");
    cfg.0["manager_fallback"] = json!("");
    assert_eq!(discussion(&codex)?, discussion(&select(&cfg, "codex")?)?);
    for key in [
        "installation_id",
        "application_id",
        "owner_id",
        "dm_channel_id",
        "daemon_socket",
    ] {
        let mut different = cfg.clone();
        different.0[key] = json!("77");
        assert_ne!(
            discussion(&codex)?,
            discussion(&select(&different, "codex")?)?
        );
    }
    cfg.0["project_access"] = json!("enrolled");
    assert!(select(&cfg, "codex").is_err());
    cfg.0["project_access"] = json!("vm");
    cfg.0["calls"]["mode"] = json!("personal");
    assert!(select(&cfg, "claude").is_err());
    Ok(())
}

fn observed(status: &Value, state: &Value, row: &Value) -> io::Result<VoiceReadiness> {
    readiness(status, state, row, &Value::Null, |_| unreachable!())
}

#[test]
fn a_confirmed_voice_final_waits_for_idle_without_extending_the_call() -> io::Result<()> {
    let row = json!({"status":{"Interaction":"none"}});
    for provider in ["codex", "claude"] {
        let binding = json!({"session":"ep/one","session_instance":"instance","provider":provider});
        let mut state = json!({"binding":binding,"input":{"turn_id":"main","final_nonce":"sent",
            "composer":{"manager_admission":{"binding":binding,"nonce":"mine","expected_external_input":0}}}});
        let mut status = json!({"binding":binding,"native_cli":true,"ready_for_input":false,
            "completion_pending":true,"turn":{"state":"completed","native_input_id":"mine",
            "native_turn_id":"main","external_input":0}});
        assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::Pending);
        let mut foreign = status.clone();
        foreign["turn"]["native_turn_id"] = json!("different");
        assert!(observed(&foreign, &state, &row).is_err());
        status["completion_pending"] = json!(false);
        assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::Pending);
        status["ready_for_input"] = json!(true);
        assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::OwnTurn);
        state["input"] = Value::Null;
        assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::Idle);
    }
    Ok(())
}

#[test]
fn only_own_exact_native_turn_can_keep_a_call_alive() -> io::Result<()> {
    let binding = json!({"session":"ep/one","session_instance":"birth","provider":"codex"});
    let mut state = json!({"binding":binding});
    let mut status = json!({"binding":binding,"native_cli":true,"ready_for_input":true,"turn":{"state":"idle","external_input":0}});
    let row = json!({"status":{"Interaction":"none"}});
    assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::Idle);
    assert!(
        observed(
            &status,
            &state,
            &json!({"status":{"Interaction":"permission"}})
        )
        .is_err()
    );
    for field in ["provider_exhausted", "turn"] {
        let mut lost = status.clone();
        lost[field] = json!(true);
        assert!(observed(&lost, &state, &row).is_err());
    }
    status["turn"] = json!({"state":"running","native_input_id":"request","native_turn_id":"turn","external_input":0});
    assert!(observed(&status, &state, &row).is_err());
    state["input"] = json!({"turn_id":"turn","composer":{"manager_admission":{
        "binding":binding,"nonce":"request","expected_external_input":0}}});
    assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::OwnTurn);
    status["turn"]["externally_steered"] = json!(true);
    assert!(observed(&status, &state, &row).is_err());
    status["turn"]["externally_steered"] = json!(false);
    status["binding"]["session_instance"] = json!("replacement");
    assert!(observed(&status, &state, &row).is_err());
    Ok(())
}

struct Fixture {
    root: PathBuf,
    cfg: Config,
    _lease: fs::File,
    _app: fs::File,
    generation: String,
}
impl Fixture {
    fn new() -> io::Result<Self> {
        Self::with_primary("codex")
    }
    fn with_primary(primary: &str) -> io::Result<Self> {
        let root = crate::test_temp::root().join(format!("vs-{}", &runtime::random_id()?[..10]));
        runtime::private_dir(&root)?;
        let place = Place::fixture(root.clone());
        let mut cfg = parent(&root);
        cfg.0["manager_cli"] = json!(primary);
        if primary == "claude" {
            cfg.0["manager_fallback"] = json!("");
        }
        runtime::write_json(&root.join(config::CONFIG), &cfg.0)?;
        runtime::write_json(&root.join(config::OWNER), &cfg.0["installation_id"])?;
        runtime::write_json(&root.join(config::VM_GRANT), &place.vm_grant(&cfg)?)?;
        runtime::write_atomic(&root.join("token"), |f| f.write_all(b"synthetic"))?;
        let (_lease, _app, _socket) = place.claim(&cfg)?;
        let generation = registration::fixture_control_grant(&root, "test")?.generation;
        let mut primary = Inbox::open(&root, &cfg)?;
        primary.enable_replies("100")?;
        Ok(Self {
            root,
            cfg,
            _lease,
            _app,
            generation,
        })
    }
    fn create(&self, agent: &str) -> io::Result<Inbox> {
        let cfg = select(&self.cfg, agent)?;
        let dir = directory(&self.root, agent)?;
        runtime::private_dir(&dir)?;
        runtime::write_json(&dir.with_extension("id"), &marker(&dir, &identity(&cfg))?)?;
        let mut inbox = Inbox::open(&dir, &cfg)?;
        inbox.enable_replies("100")?;
        Ok(inbox)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn first_voice_can_verify_the_owner_before_a_slot_or_primary_manager_exists() -> io::Result<()> {
    use crate::supervisor::late_mail_peer;
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::with_primary("claude")?;
    let place = Place::fixture(f.root.clone());
    let path = f.root.join("sock");
    let listener = runtime::bind(&path)?;
    let pins = late_mail_peer::route(&f.root, &path)?;
    let lock = f.root.join(".rust-state-writer.lock");
    let _writer = runtime::lock(&lock)?;
    let pid = std::process::id();
    runtime::write_json(
        &f.root.join(".rust-late-mail-owner-v1.json"),
        &json!({
            "route":pins,"pid":pid,"birth":runtime::birth(pid)?,
            "socket":late_mail_peer::socket_identity(&path)?, "lock":runtime::held_lock_identity(&lock)?
        }),
    )?;
    let settings = f.root.join(".claude");
    fs::create_dir(&settings)?;
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o775))?;
    assert!(
        crate::discord::manager_launch([(f.root.as_path(), &f.cfg)], f.cfg.text("daemon_socket"))
            .is_err()
    );
    assert!(scope(&place, &f.cfg, "codex").is_err());
    let server = thread::spawn(move || {
        for full in [false, true] {
            let (mut peer, _) = listener.accept().unwrap();
            let hello = runtime::read_control(&mut peer).unwrap();
            let requested = hello["capabilities"].as_array().unwrap();
            for cap in [
                late_mail_peer::CAP,
                crate::ipc::guarded::CAP,
                "owner-launch",
                crate::discord::INBOX_V4,
            ] {
                assert!(requested.contains(&json!(cap)), "{cap}");
            }
            for cap in ["manager-launch", crate::supervisor::manager::NATIVE_CLI_CAP] {
                assert_eq!(requested.contains(&json!(cap)), full, "{cap}");
            }
            runtime::write_control(
                &mut peer,
                &json!({"op":"hello","protocol_version":1,
                "endpoint_id":pins["endpoint"],"late_mail_route":pins,"capabilities":requested}),
            )
            .unwrap();
            assert!(runtime::read_control(&mut peer).is_err());
        }
    });
    drop(super::super::launch::connect(&place, &f.cfg, true)?);
    assert!(retained(&f.root, "codex")?.is_none());
    let codex = f.root.join("codex");
    fs::write(&codex,b"#!/bin/sh\ncase \"$*\" in\n--version) echo 'codex-cli 0.170.0';;\n'login status') exit 0;;\n*) exit 1;;\nesac\n")?;
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o700))?;
    runtime::write_atomic(&f.root.join("daemon.env"), |file| {
        writeln!(file, "PATH={}\nHOME={}", f.root.display(), f.root.display())
    })?;
    assert!(crate::providers::saved_manager_health("codex", &f.root)?.1);
    drop(f.create("codex")?);
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let dispatcher = Dispatcher::open(&cfg, &dir)?.map_err(io::Error::other)?;
    let mut launch = dispatcher.launch();
    assert_eq!(launch["agent"], "codex");
    assert!(crate::discord::native_manager_enrollment_at(&f.root, &launch).is_ok());
    launch["agent"] = json!("claude");
    assert!(crate::discord::native_manager_enrollment_at(&f.root, &launch).is_err());
    server.join().unwrap();
    Ok(())
}

#[test]
fn retained_slot_requires_current_enrollment_and_exact_storage() -> io::Result<()> {
    let f = Fixture::new()?;
    let root = &f.root;
    assert!(retained(root, "codex")?.is_none());
    let mut inbox = f.create("codex")?;
    let dir = retained(root, "codex")?.unwrap();
    let cfg = select(&f.cfg, "codex")?;
    let scope = open_scope(&cfg, &dir)?.unwrap();
    let state = f.state(&scope);
    assert!(pinned(&scope, &state));
    inbox.set_manager(state.clone())?;
    assert!(crate::discord::connector_intent(&scope).is_ok());
    for (key, value) in [
        ("manager_cli", json!("claude")),
        ("launch_operation", json!("other")),
        ("control_generation", json!("old")),
        ("handoff", json!({})),
    ] {
        let mut changed = state.clone();
        changed[key] = value;
        assert!(!pinned(&scope, &changed));
    }
    let mut launch = scope["launch"].clone();
    launch["agent"] = json!("claude");
    assert!(crate::discord::native_manager_enrollment_at(root, &launch).is_err());
    assert!(open_scope(&select(&f.cfg, "claude")?, &dir).is_err());
    let old = root.join("moved");
    fs::rename(&dir, &old)?;
    assert!(retained(root, "codex").is_err());
    std::os::unix::fs::symlink(&old, &dir)?;
    assert!(retained(root, "codex").is_err());
    fs::remove_file(&dir)?;
    fs::rename(old, &dir)?;
    assert_eq!(retained(root, "codex")?.unwrap(), dir);
    runtime::write_atomic(&root.join("token"), |f| f.write_all(b"changed"))?;
    assert!(open_scope(&cfg, &dir).is_err());
    Ok(())
}

#[test]
fn labeled_receipt_keeps_the_native_sentence_and_rejects_cross_slot_recovery() -> io::Result<()> {
    let f = Fixture::new()?;
    let mut inbox = f.create("codex")?;
    let text = "The tests passed.";
    let (nonce, proof) = receipt::fixture_publication(text);
    inbox.prepare_publication(&nonce, proof, Value::Null)?;
    let mut entry = inbox.publication(&nonce);
    assert_eq!(entry["body"], "The tests passed.\n\nDiscord voice · Codex");
    assert_eq!(entry["proof"]["arguments"]["text"], text);
    receipt::verify_publication(&nonce, &entry)?;
    entry["body"] = json!(text);
    assert!(receipt::verify_publication(&nonce, &entry).is_err());
    assert!(labeled(&json!("claude"), "🐈".repeat(940)).is_err());
    let dir = directory(&f.root, "codex")?;
    assert!(Inbox::open(&dir, &select(&f.cfg, "claude")?).is_err());
    assert!(Inbox::open(&dir, &f.cfg).is_err());
    assert!(Inbox::open(&dir, &select(&f.cfg, "codex")?).is_ok());
    Ok(())
}

#[test]
fn held_primary_and_one_stalled_slot_do_not_block_the_other_writer() -> io::Result<()> {
    let f = Fixture::new()?;
    drop(f.create("codex")?);
    drop(f.create("claude")?);
    let primary = Inbox::open(&f.root, &f.cfg)?;
    let _held = primary.late_writer()?;
    let workers = Workers::start(
        &f.root,
        &f.cfg,
        &Discord::connect(&f.cfg)?,
        VoiceControl::new(&Default::default()),
        Default::default(),
        Arc::new(|_, _, _, _, _| {}),
    )?;
    let codex = workers.retained("codex")?.unwrap();
    let claude = workers.retained("claude")?.unwrap();
    let (started, running) = mpsc::sync_channel(1);
    let (finish, blocked) = mpsc::sync_channel(1);
    let task = thread::spawn(move || {
        codex.repair(move |cfg, inbox, _, _| {
            assert_eq!(slot(cfg), "codex");
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(inbox.late_data()["identity"].clone())
        })
    });
    running.recv_timeout(Duration::from_secs(3)).unwrap();
    let other = claude.repair(|cfg, inbox, _, _| {
        assert_eq!(slot(cfg), "claude");
        Ok(inbox.late_data()["identity"].clone())
    })?;
    finish.send(()).unwrap();
    let first = task.join().unwrap()?;
    assert_ne!(first, other);
    assert_eq!(first[6], "codex");
    assert_eq!(other[6], "claude");
    assert_eq!(primary.cursor(), Some("100"));
    assert!(primary.manager().is_null());
    Ok(())
}

#[test]
fn unconfirmed_voice_start_is_never_converted_to_a_plain_launch() -> io::Result<()> {
    let f = Fixture::new()?;
    let mut inbox = f.create("codex")?;
    let state = json!({"voice_launch":{"operation":"original"},"launch_operation":"original","generation":1});
    inbox.set_manager(state.clone())?;
    assert!(outcome(&mut inbox, state.clone(), Outcome::Unknown, true).is_err());
    assert!(outcome(&mut inbox, state.clone(), Outcome::Absent, false).is_err());
    assert_eq!(inbox.manager(), &state);
    outcome(&mut inbox, state, Outcome::Absent, true)?;
    assert_eq!(inbox.manager()["voice_refused"], true);
    assert_eq!(inbox.manager()["voice_launch"]["operation"], "original");
    Ok(())
}

impl Fixture {
    fn shared(&self) -> io::Result<Shared> {
        Ok(Shared {
            root: self.root.clone(),
            parent: self.cfg.clone(),
            generation: enrolled(&self.root, &self.cfg)?.1,
            api: Discord::connect(&self.cfg)?,
            voice: VoiceControl::new(&Default::default()),
            snapshot: Arc::new(|_, _, _, _, _| {}),
            gateway: Arc::new(super::super::Gateway {
                epoch: 1.into(),
                verified: 1.into(),
                repaired: 1.into(),
            }),
            stop: AtomicBool::new(false),
        })
    }

    fn intent(&self, cfg: &Config) -> io::Result<Value> {
        let (place, _) = enrolled(&self.root, &self.cfg)?;
        Ok(
            json!({"version":1,"creating":"100","identity":identity(cfg),
            "parent":private(&self.root)?,"authority":authority(&place,cfg)?}),
        )
    }

    fn state(&self, scope: &Value) -> Value {
        let mut guard = Guard::fixture(
            "codex",
            Some(crate::ipc::guarded::Voice {
                epoch: 1,
                sequence: 1,
                slot: "codex".into(),
            }),
        );
        guard.installation_id = self.cfg.text("installation_id").into();
        guard.generation = self.generation.clone();
        json!({"generation":1,"manager_cli":"codex","launch":scope["launch"],
            "control_generation":self.generation,"voice_launch":guard,"launch_operation":guard.operation,
            "slot_authority":scope["slot_authority"]})
    }
}

#[test]
fn absent_slots_do_not_require_room_for_a_manager_socket() -> io::Result<()> {
    let f = Fixture::new()?;
    let dir = f.root.join("p".repeat(86 - f.root.as_os_str().len()));
    runtime::private_dir(&dir)?;
    SocketAddr::from_pathname(dir.join("bridge.sock"))?;
    assert!(directory(&dir, "codex").is_err());
    assert!(retained(&dir, "codex")?.is_none());
    assert!(retained(&dir, "claude")?.is_none());
    Ok(())
}

#[test]
fn restart_completes_only_the_original_creation_across_each_durable_cut() -> io::Result<()> {
    for step in 0..=5 {
        for renamed in [false, true] {
            let f = Fixture::new()?;
            let shared = f.shared()?;
            let cfg = select(&f.cfg, "codex")?;
            let dir = directory(&f.root, "codex")?;
            let marker_path = dir.with_extension("id");
            let seed = dir.with_extension("seed");
            let mut intent = f.intent(&cfg)?;
            let empty = initial(&identity(&cfg), "100");
            if step >= 1 {
                runtime::write_json(&marker_path, &intent)?;
            }
            if step >= 2 {
                runtime::private_dir(&dir)?;
            }
            if step >= 3 {
                intent["directory"] = json!(private(&dir)?);
                runtime::write_json(&marker_path, &intent)?;
            }
            if step == 4 {
                runtime::write_json(&seed, &empty)?;
            }
            if step == 5 {
                runtime::write_json(&dir.join(LEDGER), &empty)?;
            }
            let fail = if step == 3 {
                seed.clone()
            } else {
                marker_path.clone()
            };
            runtime::FAIL_WRITE.with(|fault| fault.replace(Some((fail, renamed))));
            assert!(Discussion::open(&shared, &cfg, &dir, true).is_err());
            assert!(runtime::FAIL_WRITE.with(|fault| fault.take()).is_none());
            if step == 0 && !renamed {
                assert!(retained(&f.root, "codex")?.is_none());
                assert!(Discussion::open(&shared, &cfg, &dir, false).is_err());
            }
            let recovered = Discussion::open(&shared, &cfg, &dir, step == 0 && !renamed)?;
            assert_eq!(recovered.inbox.late_data(), &empty);
            assert!(recovered.target.is_none() && recovered.dispatcher.is_none());
            assert!(absent(&seed)?);
            assert_eq!(retained(&f.root, "codex")?, Some(dir.clone()));
            drop(recovered);
            assert_eq!(
                Discussion::open(&shared, &cfg, &dir, false)?
                    .inbox
                    .late_data(),
                &empty
            );
            fs::remove_file(dir.join(LEDGER))?;
            assert!(Discussion::open(&shared, &cfg, &dir, true).is_err());
            assert!(absent(&dir.join(LEDGER))?);
        }
    }
    Ok(())
}

#[test]
fn partial_creation_preserves_unknown_data_and_rejects_substitution() -> io::Result<()> {
    let f = Fixture::new()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let shared = f.shared()?;
    runtime::private_dir(&dir)?;
    assert!(Discussion::open(&shared, &cfg, &dir, true).is_err());
    let mut intent = f.intent(&cfg)?;
    runtime::write_json(&dir.with_extension("id"), &intent)?;
    runtime::write_json(&dir.join("unexpected"), &json!("private"))?;
    assert!(Discussion::open(&shared, &cfg, &dir, true).is_err());
    assert_eq!(runtime::read_json(&dir.join("unexpected"))?, "private");
    intent["directory"] = json!(private(&dir)?);
    runtime::write_json(&dir.with_extension("id"), &intent)?;
    fs::rename(&dir, f.root.join("previous"))?;
    runtime::private_dir(&dir)?;
    assert!(Discussion::open(&shared, &cfg, &dir, true).is_err());
    assert!(absent(&dir.join(LEDGER))?);
    intent["directory"] = json!(private(&dir)?);
    runtime::write_json(&dir.with_extension("id"), &intent)?;
    runtime::write_json(&dir.join(LEDGER), &json!({"unknown":true}))?;
    assert!(Discussion::open(&shared, &cfg, &dir, true).is_err());
    assert_eq!(
        runtime::read_json(&dir.join(LEDGER))?,
        json!({"unknown":true})
    );
    Ok(())
}

fn voice_scope(scope: &Value) -> io::Result<Value> {
    let mut live = scope.clone();
    live["binding"] = json!({"session":"ep/manager","session_instance":"first","provider":"codex",
        "conversation_id":scope["launch"]["manager"]["conversation_id"],"native_session_id":"fixture-thread",
        "native_generation":"native","observation_generation":"observation","login_epoch":"account"});
    live["voice_arm"] = json!({"id":runtime::random_id()?,"endpoint":"ep",
        "registration":scope["control_generation"],"room_id":"55","guild_id":"44"});
    Ok(live)
}

#[test]
fn submitted_voice_waits_for_its_native_turn_without_renewing_authority() -> io::Result<()> {
    let f = Fixture::new()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let mut inbox = f.create("codex")?;
    let scope = voice_scope(&open_scope(&cfg, &dir)?.unwrap())?;
    let binding = &scope["binding"];
    let origin = call_origin::origin(&scope, &"f".repeat(32), 1, 1, "question")?;
    let id = field(&origin, "request_id");
    inbox.admit_voice(&scope, origin.clone(), "question")?;
    let nonce = "a".repeat(64);
    let composer = json!({"session":binding["session"],"session_instance":binding["session_instance"],
        "manager_admission":{"binding":binding,"expected_external_input":0,"nonce":nonce},"origin":origin});
    let state = json!({"binding":binding,"input":{"operation":"request","source_id":id,"composer":composer}});
    inbox.cutover(id, field(&origin, "revision"), state.clone())?;
    let message = inbox.message(id);
    let row = json!({"status":{"Interaction":"none"}});
    let mut status = json!({"native_cli":true,"binding":binding,"ready_for_input":true,"provider_exhausted":false,
        "turn":{"state":"idle","external_input":0,"native_input_id":"","native_turn_id":""}});
    let proof =
        json!({"state":"prepared","external_input":0,"native_input_id":nonce,"native_turn_id":""});
    let check = |status: &Value, state: &Value, row: &Value, message: &Value, proof: &Value| {
        readiness(status, state, row, message, |observed| {
            assert_eq!(observed, &composer);
            Ok((proof.clone(), Value::Null))
        })
    };
    let pending = VoiceReadiness::Pending;
    assert_eq!(check(&status, &state, &row, message, &proof)?, pending);
    status["turn"] = json!({"state":"completed","external_input":0,"externally_steered":false,"native_input_id":"previous","native_turn_id":"last"});
    assert_eq!(check(&status, &state, &row, message, &proof)?, pending);
    let mut raced = proof.clone();
    raced["state"] = json!("running");
    raced["native_turn_id"] = json!("own");
    assert_eq!(check(&status, &state, &row, message, &raced)?, pending);
    for (path, value) in [
        ("/turn/state", json!("running")),
        ("/turn/externally_steered", json!(true)),
        ("/turn/external_input", json!(1)),
        ("/binding/session_instance", json!("changed")),
        ("/native_cli", json!(false)),
        ("/provider_exhausted", json!(true)),
        ("/ready_for_input", json!(false)),
    ] {
        let mut changed = status.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(
            check(&changed, &state, &row, message, &proof).is_err(),
            "{path}"
        );
    }
    for (key, value) in [
        ("state", json!("unknown")),
        ("state", json!("withdrawn")),
        ("external_input", json!(1)),
        ("externally_steered", json!(true)),
        ("native_input_id", json!("other")),
        ("native_turn_id", json!("other")),
    ] {
        let mut changed = proof.clone();
        changed[key] = value;
        assert!(
            check(&status, &state, &row, message, &changed).is_err(),
            "{key}"
        );
    }
    let mut changed = state.clone();
    changed["input"]["turn_id"] = json!("already-admitted");
    assert!(check(&status, &changed, &row, message, &proof).is_err());
    assert!(
        check(
            &status,
            &state,
            &json!({"status":{"Interaction":"permission"}}),
            message,
            &proof
        )
        .is_err()
    );
    assert!(check(&status, &state, &row, &Value::Null, &proof).is_err());
    assert!(
        readiness(&status, &state, &row, message, |_| Err(
            io::ErrorKind::TimedOut.into()
        ))
        .is_err()
    );
    status["ready_for_input"] = json!(false);
    let receipt = json!({"operation_id":"request","agent":"codex","state":"native_accepted",
        "session":binding["session"],"session_instance":binding["session_instance"],
        "native_session_id":binding["native_session_id"],"native_turn_id":"own"});
    let accepted = |proof: &Value, receipt: &Value| {
        readiness(&status, &state, &row, message, |_| {
            Ok((proof.clone(), receipt.clone()))
        })
    };
    assert_eq!(accepted(&proof, &receipt)?, pending);
    assert_eq!(accepted(&raced, &receipt)?, pending);
    for key in [
        "operation_id",
        "agent",
        "state",
        "session",
        "session_instance",
        "native_session_id",
        "native_turn_id",
    ] {
        let mut changed = receipt.clone();
        changed[key] = json!("other");
        assert!(accepted(&raced, &changed).is_err(), "{key}");
    }
    let mut stale = receipt.clone();
    stale["native_turn_id"] = json!("last");
    assert!(accepted(&proof, &stale).is_err());
    status["turn"] = raced;
    assert_eq!(observed(&status, &state, &row)?, VoiceReadiness::OwnTurn);
    Ok(())
}

#[test]
fn renewal_preserves_the_exact_launch_and_late_receipt_but_never_rearms() -> io::Result<()> {
    let f = Fixture::new()?;
    let old = f.shared()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let mut d = Discussion::open(&old, &cfg, &dir, true)?;
    let prior = open_scope(&cfg, &dir)?.unwrap();
    let live = voice_scope(&prior)?;
    let mut state = f.state(&prior);
    let origin = crate::discord::call_origin::origin(&live, &"1".repeat(32), 1, 1, "question")?;
    let source = field(&origin, "request_id");
    d.inbox.admit_voice(&live, origin.clone(), "question")?;
    state["session"] = live["binding"]["session"].clone();
    state["binding"] = live["binding"].clone();
    state["input"] = json!({"source_id":source,"composer":{"manager_admission":{
        "binding":live["binding"],"nonce":"a".repeat(64)},"origin":origin}});
    d.inbox
        .cutover(source, field(&origin, "revision"), state.clone())?;
    state["input"]["turn_id"] = json!("fixture-turn");
    d.inbox.settled_input(source, state.clone())?;
    let (_, mut proof) = receipt::fixture_publication("Finished.");
    proof["source_id"] = json!(source);
    proof["binding"] = live["binding"].clone();
    let nonce = receipt::publication_nonce(&proof)?;
    state["input"]["final_nonce"] = json!(nonce);
    d.inbox.prepare_publication(&nonce, proof, state.clone())?;
    d.inbox.publication_state(&nonce, "sending", None)?;
    d.inbox.publication_state(&nonce, "uncertain", None)?;
    let pending = d.inbox.late_data().clone();
    drop(d);

    let record = f.root.join("rust-controls-v1.json");
    let mut revoked = runtime::read_json(&record)?;
    revoked["phase"] = json!("revoked");
    runtime::write_json(&record, &revoked)?;
    assert!(open_scope(&cfg, &dir).is_err());
    assert!(crate::discord::verify_manager_vm_scope(&prior, Some(&f.root)).is_err());
    registration::fixture_control_grant(&f.root, "test")?;
    assert!(old.verify().is_err());
    let renewed = f.shared()?;
    let scope = open_scope(&cfg, &dir)?.unwrap();
    assert_ne!(prior["control_generation"], scope["control_generation"]);
    assert!(pinned(&scope, &state));
    assert!(same_enrollment(&scope, &prior));
    assert!(crate::discord::verify_manager_vm_scope(&prior, Some(&f.root)).is_ok());
    let mut routed = prior.clone();
    routed["claude_gateway"] = json!("https://withdrawn.example");
    assert!(crate::discord::verify_manager_vm_scope(&routed, Some(&f.root)).is_err());
    assert!(crate::discord::call_origin::validate(&scope, &origin, "question").is_err());
    let resumed = Discussion::open(&renewed, &cfg, &dir, false)?;
    assert!(resumed.target.is_none() && resumed.dispatcher.is_none());
    assert_eq!(resumed.inbox.late_data(), &pending);
    assert_eq!(crate::discord::connector_intent(&scope)?, pending);
    assert!(resumed.inbox.accepted_voice(source, &origin));
    assert_eq!(
        resumed.inbox.turn_publications(&state)?,
        std::slice::from_ref(&nonce)
    );
    drop(resumed);
    let receipt = json!({"type":0,"id":"123","channel_id":"33","author":{"id":"11","bot":true},
        "content":pending["outbox"][&nonce]["body"],"nonce":nonce,"attachments":[]});
    let workers = Workers::start(
        &f.root,
        &f.cfg,
        &renewed.api,
        renewed.voice,
        renewed.gateway,
        renewed.snapshot,
    )?;
    let writer = workers.retained("codex")?.unwrap();
    writer.observe(receipt.clone(), Observation::History)?;
    writer.observe(receipt, Observation::Gateway)?;
    let saved = writer.repair(|_, inbox, _, _| Ok(inbox.late_data().clone()))?;
    assert_eq!(saved["manager"], state);
    assert_eq!(saved["outbox"][&nonce]["message_id"], "123");
    assert_eq!(saved["outbox"][&nonce]["history_seen"], true);
    let mut foreign = scope.clone();
    foreign["slot_authority"] = json!("f".repeat(64));
    assert!(!pinned(&foreign, &state));
    assert!(!same_enrollment(&foreign, &prior));
    Ok(())
}

#[test]
fn renewal_can_reconcile_but_cannot_submit_a_pending_guard() -> io::Result<()> {
    let f = Fixture::new()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let mut d = Discussion::open(&f.shared()?, &cfg, &dir, true)?;
    let original = f.state(&open_scope(&cfg, &dir)?.unwrap());
    d.inbox.set_manager(original.clone())?;
    drop(d);
    registration::fixture_control_grant(&f.root, "test")?;
    let mut d = Discussion::open(&f.shared()?, &cfg, &dir, false)?;
    let live = open_scope(&cfg, &dir)?.unwrap();
    let guard: Guard = serde_json::from_value(original["voice_launch"].clone())?;
    assert!(pinned(&live, d.inbox.manager()));
    assert!(validate(&guard, &live, &live["control_generation"]).is_err());
    assert!(outcome(&mut d.inbox, original.clone(), Outcome::Unknown, true).is_err());
    assert_eq!(d.inbox.manager(), &original);
    let mut swapped = original.clone();
    swapped["control_generation"] = live["control_generation"].clone();
    assert!(!pinned(&live, &swapped));
    Ok(())
}

#[test]
fn followups_queue_behind_the_active_native_turn_in_capture_order() -> io::Result<()> {
    let f = Fixture::new()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let mut inbox = f.create("codex")?;
    let scope = voice_scope(&open_scope(&cfg, &dir)?.unwrap())?;
    let binding = &scope["binding"];
    let admission = json!({"binding":binding,"nonce":"previous","expected_external_input":0});
    let manager = json!({"binding":binding,"input":{"turn_id":"running","composer":{"manager_admission":admission}}});
    let status = json!({"binding":binding,"native_cli":true,"turn":{"external_input":0,
        "state":"running","native_input_id":"previous","native_turn_id":"running"}});
    assert_eq!(
        observed(&status, &manager, &json!({}))?,
        VoiceReadiness::OwnTurn
    );
    inbox.set_manager(manager.clone())?;
    let call = "f".repeat(32);
    let mut order = Vec::new();
    let (sender, rx) = mpsc::sync_channel(2);
    let history = Arc::new(History::new());
    history.verified.store(1, Ordering::Release);
    let writer = Writer { sender, history };
    for (turn, text) in [(2, "first follow-up"), (3, "second follow-up")] {
        let origin = crate::discord::call_origin::origin(&scope, &call, 1, turn, text)?;
        order.push(field(&origin, "request_id").to_owned());
        writer.transcript(origin, text.into())?;
    }
    assert_eq!(
        writer
            .transcript(Value::Null, "full".into())
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    for job in rx.try_iter() {
        let Job::Transcript(1, origin, text) = job else {
            panic!("unrelated action")
        };
        inbox.admit_voice(&scope, origin.clone(), &text)?;
        inbox.admit_voice(&scope, origin, &text)?;
    }
    drop(inbox);
    let mut inbox = Inbox::open(&dir, &cfg)?;
    assert_eq!(inbox.manager(), &manager);
    for id in order {
        assert_eq!(inbox.prepared_voice().unwrap()["operation_id"], id);
        inbox.withdraw(&id)?;
    }
    assert!(inbox.prepared_voice().is_none());
    Ok(())
}

#[test]
fn verified_bot_edits_keep_the_call_epoch_and_queued_speech() -> io::Result<()> {
    let f = Fixture::new()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let shared = f.shared()?;
    let mut d = Discussion::open(&shared, &cfg, &dir, true)?;
    let (sender, rx) = mpsc::sync_channel(4);
    let history = Arc::new(History::new());
    let writer = Writer {
        sender,
        history: history.clone(),
    };
    d.repair(&shared, &cfg, &dir, &history)?;
    let epoch = history.current()?;
    let scope = voice_scope(&open_scope(&cfg, &dir)?.unwrap())?;
    let origin = crate::discord::call_origin::origin(&scope, &"c".repeat(32), 1, 1, "follow-up")?;
    // The watch edit and disabled decision both signal the selected writer.
    writer.request_repair()?;
    writer.request_repair()?;
    assert!(!writer.history_ready(false));
    assert!(writer.apply(|_, _, _, _| unreachable!()).is_err());
    writer.transcript(origin.clone(), "follow-up".into())?;
    assert!(matches!(rx.try_recv(), Ok(Job::Recheck)));
    d.repair(&shared, &cfg, &dir, &history)?;
    assert!(writer.history_ready(false));
    assert_eq!(d.ticket_epoch, epoch);
    assert_eq!(history.current()?, epoch);
    assert!(matches!(rx.try_recv(),Ok(Job::Transcript(e, value, _)) if e==epoch && value==origin));

    // A failed recheck must still fence speech and ordinary actions.
    writer.request_repair()?;
    runtime::write_atomic(&f.root.join("token"), |f| f.write_all(b"changed"))?;
    assert!(d.repair(&shared, &cfg, &dir, &history).is_err());
    assert!(!writer.history_ready(false));
    assert!(writer.transcript(origin, "follow-up".into()).is_err());
    Ok(())
}

#[test]
fn invalidation_closes_effects_immediately_and_forgets_old_tickets() -> io::Result<()> {
    let f = Fixture::new()?;
    let cfg = select(&f.cfg, "codex")?;
    let dir = directory(&f.root, "codex")?;
    let shared = f.shared()?;
    let mut d = Discussion::open(&shared, &cfg, &dir, true)?;
    let (sender, _rx) = mpsc::sync_channel(1);
    let history = Arc::new(History::new());
    let writer = Writer {
        sender,
        history: history.clone(),
    };
    d.repair(&shared, &cfg, &dir, &history)?;
    let epoch = history.current()?;
    let source = json!({"id":"101","type":0,"channel_id":"33","author":{"id":"22"},"content":"owner","attachments":[]});
    d.inbox.admit(&source)?.unwrap();
    let code = |d: &mut Discussion| -> io::Result<String> {
        Ok(d.tickets
            .snapshot(&d.inbox, &cfg, "codex", &f.generation)?
            .items[0]
            .code
            .clone()
            .unwrap())
    };
    let old = code(&mut d)?;
    history.invalidate();
    assert!(writer.apply(|_, _, _, _| unreachable!()).is_err());
    assert!(writer.transcript(Value::Null, String::new()).is_err());
    shared.gateway.epoch.store(0, Ordering::Release);
    assert!(d.repair(&shared, &cfg, &dir, &history).is_err());
    assert_ne!(d.ticket_epoch, epoch);
    assert_ne!(old, code(&mut d)?);
    Ok(())
}

#[test]
fn selected_input_rechecks_history_after_interrupted_lookup() -> io::Result<()> {
    use crate::discord::controls::{Personal, verify_selected};
    let f = Fixture::new()?;
    drop(f.create("codex")?);
    let place = Place::fixture(f.root.clone());
    let api = Discord::loopback_fixture(&f.cfg, 1)?;
    let reg = registration::current(&place, &f.cfg)?.unwrap();
    let mut controls = Personal::start(&place, &f.cfg, &api, reg, &Default::default(), &f._lease)?;
    let _connection = controls.connect(true)?;
    controls.open_slots()?;
    let scope = scope(&place, &f.cfg, "codex")?;
    assert!(verify_selected(&scope, &Value::Null).is_err());
    controls.ready();
    let end = Instant::now() + Duration::from_secs(3);
    while verify_selected(&scope, &Value::Null).is_err() {
        assert!(
            Instant::now() < end,
            "waiting for an empty discussion history"
        );
        thread::sleep(Duration::from_millis(10));
    }
    // Hold the writer after its first source lookup, then inject a card edit at both
    // the connector cutover and native verification points.
    let writer = controls
        .endpoint
        .state
        .slots
        .get()
        .unwrap()
        .writer("codex")?;
    let (started, entered) = mpsc::channel();
    let (finish, paused) = mpsc::channel();
    let waiter = writer.clone();
    let task = thread::spawn(move || {
        waiter.repair(move |_, _, _, _| {
            started.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(2)).unwrap();
            Ok(Value::Null)
        })
    });
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let origin =
        crate::discord::call_origin::origin(&voice_scope(&scope)?, &"d".repeat(32), 1, 2, "next")?;
    let speech = json!({"source_id":origin["request_id"],"composer":{"origin":origin}});
    for _ in 0..2 {
        writer.request_repair()?;
        verify_selected(&scope, &speech)?;
        assert!(verify_selected(&scope, &Value::Null).is_err());
        let mut mismatch = speech.clone();
        mismatch["composer"]["origin"]["voice"]["target"]["slot"] = json!("claude");
        assert!(verify_selected(&scope, &mismatch).is_err());
    }
    finish.send(()).unwrap();
    task.join().unwrap()?;
    let end = Instant::now() + Duration::from_secs(3);
    while !writer.history_ready(false) {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(10));
    }
    // The writer has read a source and is waiting to hand it off.
    let (release, wait) = mpsc::channel();
    let after = scope.clone();
    let lookup = thread::spawn(move || {
        wait.recv().unwrap();
        verify_selected(&after, &Value::Null)
    });
    controls.disconnect();
    assert!(verify_selected(&scope, &speech).is_err());
    release.send(()).unwrap();
    assert!(lookup.join().unwrap().is_err());
    let _next = controls.connect(true)?;
    assert!(verify_selected(&scope, &Value::Null).is_err());
    controls.ready();
    let end = Instant::now() + Duration::from_secs(3);
    while verify_selected(&scope, &Value::Null).is_err() {
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(10));
    }
    let s = &controls.endpoint.state;
    s.unverified(controls.epoch);
    assert!(!s.gateway.ready());
    assert!(verify_selected(&scope, &Value::Null).is_err());
    Ok(())
}
