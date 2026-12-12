use super::*;
use std::process::Command;

fn record() -> Journal {
    Journal {
        transaction: runtime::random_id().unwrap(),
        from: format!("1.0.16-{}", "a".repeat(40)),
        to: format!("1.0.17-{}", "b".repeat(40)),
        original: "routes/route-initial".into(),
        held: Some("1.0.18".into()),
        phase: Phase::Quiesced,
        controller: Process::current().unwrap(),
        owner: Process::current().unwrap(),
        socket: [1, 2],
        scope: Scope {
            installation: [1, 3],
            state: [1, 4],
            endpoint: "fixture".into(),
            socket: ([1, 11], "socket".into()),
            daemon_lock: [1, 5],
            state_lock: [1, 6],
            carry: [1, 7],
            admin: [1, 8],
            admission: [1, 9],
            writers: [1, 10],
        },
        workers: json!([]),
    }
}

#[test]
fn recovery_follows_only_the_exact_route_and_held_version() {
    let mut journal = record();
    let mut route = Route {
        active: journal.from.clone(),
        previous: None,
        held: journal.held.clone(),
    };
    let other = Path::new("routes/route-other");
    assert!(!journal.committed(&route, &journal.original).unwrap());
    assert!(journal.committed(&route, other).is_err());
    route.active = journal.to.clone();
    assert!(journal.committed(&route, other).is_err());
    route.previous = Some(journal.from.clone());
    assert!(journal.committed(&route, other).unwrap());
    assert!(journal.committed(&route, &journal.original).is_err());
    journal.phase = Phase::Adopting;
    assert!(journal.committed(&route, other).unwrap());
    route.held = None;
    assert!(journal.committed(&route, other).is_err());
}

#[test]
fn only_the_original_owner_can_release_an_abandoned_prepare_without_recensus() {
    let mut journal = record();
    let peer = Process::current().unwrap();
    assert!(!journal.abandoned_prepare(false, &peer, journal.socket));
    journal.phase = Phase::Prepared;
    assert!(journal.abandoned_prepare(false, &peer, journal.socket));
    assert!(!journal.abandoned_prepare(true, &peer, journal.socket));
    assert!(!journal.abandoned_prepare(false, &peer, [1, 99]));
    journal.owner.birth += 1;
    assert!(!journal.abandoned_prepare(false, &peer, journal.socket));
}

#[test]
fn owner_and_controller_must_be_the_original_processes() {
    let mut journal = record();
    let pid = journal.controller.pid;
    journal.validate_controller(pid).unwrap();
    assert!(journal.validate_controller(pid + 1).is_err());
    journal.controller.birth += 1;
    assert!(journal.validate_controller(pid).is_err());
    let mut census = json!({"slot":journal.from,"endpoint":journal.scope.endpoint,
        "workers":[],"pid":journal.owner.pid,"birth":journal.owner.birth});
    let matches = |value: &Value| {
        check_owner(
            value,
            &journal.scope.endpoint,
            &journal.from,
            &journal.owner,
        )
    };
    matches(&census).unwrap();
    census["birth"] = json!(journal.owner.birth + 1);
    assert!(matches(&census).is_err());
}

#[test]
fn interrupted_handoff_rejects_changed_stage_or_replaced_lock() -> io::Result<()> {
    if std::env::var_os("HANDOFF_PRIVATE_TEST").is_none() {
        let token = runtime::random_id()?;
        let status = Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg("upgrade::transaction::handoff::tests::interrupted_handoff_rejects_changed_stage_or_replaced_lock")
            .env_clear()
            .env("TMPDIR", crate::test_temp::root())
            .env("HANDOFF_PRIVATE_TEST",&token)
            .env("SWARM_DAEMON_STATE",crate::test_temp::root().join(token))
            .status()?;
        assert!(status.success());
        return Ok(());
    }
    let token = std::env::var("HANDOFF_PRIVATE_TEST").unwrap();
    assert!(runtime::valid_id(&token));
    let root = crate::test_temp::root().join(token);
    assert_eq!(root, ipc::state_path()?);
    super::super::dir(&root)?;
    let socket = socket_scope(&root.join("daemon.sock"))?;
    assert_ne!(socket, socket_scope(&root.join("foreign.sock"))?);
    assert!(socket_scope(Path::new("relative")).is_err());
    let _carry = runtime::lock(&root.join("carry.lock"))?;
    let _admin = runtime::lock(&root.join("admin.lock"))?;
    let _writers = pins::shared(&root.join("writers.lock"), true)?;
    let _daemon = runtime::lock(&root.join("daemon.lock"))?;
    let _state = runtime::lock(&root.join(".rust-state-writer.lock"))?;
    abandoned_before_prepare(&root)?;
    let _admission = pins::barrier(&root)?;
    let journal = Journal {
        scope: Scope::current(&root)?,
        ..record()
    };
    let mut stage = Stage {
        route: Some(journal.original.clone()),
        from: journal.from.clone(),
        to: journal.to.clone(),
        downgrade: false,
    };
    let pending_stage = root.join("staged.json");
    save(&pending_stage, &stage)?;
    journal.write(&root)?;
    assert!(pending(&root)?);
    let recovered = load(&root)?;
    recovered.validate_stage(&root)?;
    stage.to = format!("1.0.17-{}", "c".repeat(40));
    save(&pending_stage, &stage)?;
    assert!(recovered.validate_stage(&root).is_err());
    fs::rename(root.join("admission.lock"), root.join("original"))?;
    let _changed = pins::barrier(&root)?;
    assert!(load(&root).is_err());
    assert!(recovered.write(&root).is_err());
    assert!(pending(&root)?);
    fs::remove_dir_all(root)
}

fn abandoned_before_prepare(root: &Path) -> io::Result<()> {
    use std::{io::Read, os::unix::fs::symlink};
    let server = runtime::bind(&ipc::socket_path()?)?;
    let gate = pins::barrier(root)?;
    let mut journal = Journal {
        scope: Scope::current(root)?,
        socket: socket_identity()?,
        phase: Phase::Prepared,
        ..record()
    };
    let slot = release_path(root, &journal.from)?;
    runtime::private_dir(&slot)?;
    fs::write(slot.join("swarm"), b"")?;
    runtime::private_dir(&root.join("routes"))?;
    symlink("current/swarm", root.join("swarm"))?;
    point(
        root,
        Route {
            active: journal.from.clone(),
            previous: None,
            held: journal.held.clone(),
        },
    )?;
    journal.original = fs::read_link(root.join("current"))?;
    journal.write(root)?;
    drop(gate);
    let peer = thread::spawn(move || -> io::Result<()> {
        let (mut stream, _) = server.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let hello = runtime::read_control(&mut stream)?;
        assert_eq!(hello["op"], "hello");
        runtime::write_control(
            &mut stream,
            &json!({"op":"hello","endpoint_id":journal.scope.endpoint,
            "protocol_version":hello["protocol_version"],"capabilities":[adoption::CAP]}),
        )?;
        assert_eq!(
            stream.read(&mut [0])?,
            0,
            "the original owner must not be stopped or asked to adopt"
        );
        Ok(())
    });
    let opts = Options {
        step: "activate",
        json: true,
        dist: None,
        allow_downgrade: false,
        check_media: false,
        carry: false,
        dry_run: false,
    };
    let err = activate(root, &slot.join("swarm"), &opts).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(!pending(root)?);
    peer.join().unwrap()
}
