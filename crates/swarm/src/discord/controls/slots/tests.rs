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

#[test]
fn only_own_exact_native_turn_can_keep_a_call_alive() -> io::Result<()> {
    let binding = json!({"session":"ep/one","session_instance":"birth","provider":"codex"});
    let mut state = json!({"binding":binding});
    let mut status = json!({"binding":binding,"native_cli":true,"ready_for_input":true,"turn":{"state":"idle","external_input":0}});
    let row = json!({"status":{"Interaction":"none"}});
    assert!(idle(&status, &state, &row)?);
    assert!(
        idle(
            &status,
            &state,
            &json!({"status":{"Interaction":"permission"}})
        )
        .is_err()
    );
    for field in ["provider_exhausted", "turn"] {
        let mut lost = status.clone();
        lost[field] = json!(true);
        assert!(idle(&lost, &state, &row).is_err());
    }
    status["turn"] = json!({"state":"running","native_input_id":"request","native_turn_id":"turn","external_input":0});
    assert!(idle(&status, &state, &row).is_err());
    state["input"] = json!({"turn_id":"turn","composer":{"manager_admission":{
        "binding":binding,"nonce":"request","expected_external_input":0}}});
    assert!(!idle(&status, &state, &row)?);
    status["turn"]["externally_steered"] = json!(true);
    assert!(idle(&status, &state, &row).is_err());
    status["turn"]["externally_steered"] = json!(false);
    status["binding"]["session_instance"] = json!("replacement");
    assert!(idle(&status, &state, &row).is_err());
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
        let root = crate::test_temp::root().join(format!("vs-{}", &runtime::random_id()?[..10]));
        runtime::private_dir(&root)?;
        let place = Place::fixture(root.clone());
        let cfg = parent(&root);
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
fn retained_slot_requires_current_enrollment_and_exact_storage() -> io::Result<()> {
    let f = Fixture::new()?;
    let root = &f.root;
    assert!(retained(root, "codex")?.is_none());
    let mut inbox = f.create("codex")?;
    let dir = retained(root, "codex")?.unwrap();
    let cfg = select(&f.cfg, "codex")?;
    let scope = open_scope(&cfg, &dir)?.unwrap();
    let mut guard = Guard::fixture(
        "codex",
        Some(crate::ipc::guarded::Voice {
            epoch: 1,
            sequence: 1,
            slot: "codex".into(),
        }),
    );
    guard.installation_id = f.cfg.text("installation_id").into();
    guard.generation = f.generation.clone();
    let state = json!({"generation":1,"manager_cli":"codex","launch":scope["launch"],
        "control_generation":f.generation,"voice_launch":guard, "launch_operation":guard.operation});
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
        Arc::new(|_, _, _, _| {}),
    )?;
    let codex = workers.retained("codex")?.unwrap();
    let claude = workers.retained("claude")?.unwrap();
    let (started, running) = mpsc::sync_channel(1);
    let (finish, blocked) = mpsc::sync_channel(1);
    let task = thread::spawn(move || {
        codex.apply(move |cfg, inbox, _, _| {
            assert_eq!(slot(cfg), "codex");
            started.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(inbox.late_data()["identity"].clone())
        })
    });
    running.recv_timeout(Duration::from_secs(3)).unwrap();
    let other = claude.apply(|cfg, inbox, _, _| {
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
