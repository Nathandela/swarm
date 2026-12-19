use super::*;
use crate::ipc::{
    Client,
    guarded::{Deadline, Voice},
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;

const CAPS: &[&str] = &[
    "owner-launch",
    CAP,
    "manager-launch",
    manager::NATIVE_CLI_CAP,
    late_mail_peer::CAP,
];

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        let root =
            crate::test_temp::root().join(format!("gl{}", &runtime::random_id().unwrap()[..10]));
        runtime::private_dir(&root.join("operations")).unwrap();
        runtime::private_dir(&root.join("manager-launches")).unwrap();
        Self(root)
    }
    fn state(&self) -> State {
        super::super::manager_reservation_tests::fixture(&self.0, Default::default())
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn voice() -> Voice {
    Voice {
        epoch: 42,
        sequence: 6,
        slot: "codex".into(),
    }
}

fn request(guard: &Guard, status: bool, prompt: &str) -> Value {
    let mut body = json!({"op":if status{STATUS}else{LAUNCH},"guard":guard,"endpoint_id":guard.endpoint,
        "request_hash":guard.fingerprint(prompt,"").unwrap()});
    if !status {
        body["prompt"] = json!(prompt);
        body["name"] = json!("");
    }
    body
}

fn peer(root: &Path) -> (UnixStream, UnixStream) {
    let path = root.join("peer");
    let listener = runtime::bind(&path).unwrap();
    let client = UnixStream::connect(&path).unwrap();
    let server = listener.accept().unwrap().0;
    fs::remove_file(path).unwrap();
    (client, server)
}

fn replay(state: &State, guard: &Guard, prompt: &str, expected: Outcome) {
    let (_client, server) = peer(&state.root);
    for status in [true, false, true] {
        let reply = handle(state, &server, &request(guard, status, prompt), CAPS).unwrap();
        assert_eq!(reply["operation_outcome"], json!(expected));
    }
}

#[test]
fn invalid_capability_mutation_and_expiry_cannot_become_a_plain_launch() {
    let root = Root::new();
    let state = root.state();
    let (_client, server) = peer(&root.0);
    let mut guard = Guard::fixture("agy", None);
    let mut deadline = json!(guard.deadline);
    deadline["until_ms"] = json!(1);
    guard.deadline = serde_json::from_value(deadline).unwrap();
    let mut body = request(&guard, false, "one");
    assert!(handle(&state, &server, &body, &["owner-launch"]).is_err());
    body["launch"] = json!({"cwd":root.0});
    assert!(handle(&state, &server, &body, CAPS).is_err());
    body["op"] = json!("owner_launch");
    assert!(handle(&state, &server, &body, CAPS).is_err());
    assert!(Record::read(&state, &guard.operation).unwrap().is_none());
    let response = handle(&state, &server, &request(&guard, false, "one"), CAPS).unwrap();
    assert_eq!(
        response["operation_outcome"],
        json!(Outcome::Refused("expired".into()))
    );
    replay(&state, &guard, "one", Outcome::Refused("expired".into()));
    for status in [true, false] {
        assert!(handle(&state, &server, &request(&guard, status, "two"), CAPS).is_err());
    }
    guard.generation = runtime::random_id().unwrap();
    assert!(handle(&state, &server, &request(&guard, true, "one"), CAPS).is_err());
    assert!(state.sessions.read().unwrap().is_empty());
    assert!(
        !runtime::read_json(
            &fs::read_dir(root.0.join("operations"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
        )
        .unwrap()
        .to_string()
        .contains("\"one\"")
    );
}

#[test]
fn restart_separates_semantic_input_receipts_from_guarded_launches() {
    let root = Root::new();
    let dir = root.0.join("operations");
    let hash = "a".repeat(64);
    let semantic = dir.join(format!("semantic-{hash}.json"));
    let binding =
        json!({"operation":"semantic:fixture","session":"test","instance":"local","intent":"test"});
    runtime::write_json(&semantic, &binding).unwrap();
    runtime::write_json(
        &dir.join(format!("{hash}.json")),
        &json!({"schema":1,"state":"prepared"}),
    )
    .unwrap();
    let guard = Guard::fixture("agy", None);
    let intent = Reservation::new(
        &root.0,
        guard.clone(),
        guard.fingerprint("hello", "").unwrap(),
    )
    .unwrap();
    let file = dir.join(format!("{:x}.json", Sha256::digest(&guard.operation)));
    let mut saved = runtime::read_json(&file).unwrap();
    validate_guarded_operation(&saved, &file, &root.0, "fixture").unwrap();
    saved["schema"] = json!(1);
    runtime::write_json(&file, &saved).unwrap();
    assert!(recover(&root.0, "fixture").is_err());
    intent.record.save(&root.0).unwrap();
    recover(&root.0, "fixture").unwrap();
    assert_eq!(runtime::read_json(&file).unwrap()["state"], "refused");
    assert_eq!(runtime::read_json(&semantic).unwrap(), binding);
}

fn marker(root: &Path) -> PathBuf {
    root.join("manager-launches")
        .join(format!("{:x}.json", Sha256::digest("conversation")))
}

fn prepared(root: &Path, previous: Option<Value>, phase: u8) -> Reservation {
    prepared_for(
        root,
        previous,
        phase,
        Guard::fixture("codex", Some(voice())),
    )
}

fn prepared_for(root: &Path, previous: Option<Value>, phase: u8, guard: Guard) -> Reservation {
    let hash = guard.fingerprint("", "").unwrap();
    let mut attempt = Reservation::new(root, guard, hash).unwrap();
    if let Some(prior) = &previous {
        runtime::write_json(&marker(root), prior).unwrap();
    }
    if phase == 0 {
        return attempt;
    }
    let (id, token, proof) = attempt.coordinates();
    let mut scope = json!({"launch":{"manager":{"conversation_id":"conversation"}}});
    scope["launch_operation"] = proof["operation_id"].clone();
    scope["request_hash"] = proof["request_hash"].clone();
    attempt.claim(root, Some(&scope), previous.clone()).unwrap();
    if phase == 1 {
        return attempt;
    }
    let dir = root.join(&id);
    runtime::write_json(
        &dir.join("session.json"),
        &json!({"schema":1,"id":id,"token":token,"cwd":root,"name":"fixture","created_at":runtime::timestamp_now(),
        "guarded_launch":proof,"manager":scope,"provider":{"name":"codex"}}),
    )
    .unwrap();
    if phase == 2 {
        return attempt;
    }
    attempt.publish_marker(root).unwrap();
    if phase == 3 {
        return attempt;
    }
    match previous {
        Some(previous) => runtime::write_json(&marker(root), &previous).unwrap(),
        None => fs::remove_file(marker(root)).unwrap(),
    }
    if phase >= 5 {
        fs::remove_file(dir.join("session.json")).unwrap();
    }
    if phase >= 6 {
        fs::remove_dir(dir).unwrap();
    }
    attempt
}

fn predecessor() -> Value {
    json!({"session_id":runtime::random_id().unwrap(),"request_hash":"a".repeat(64),"operation_id":spawn::new_id().unwrap()})
}

#[test]
fn restart_at_each_prepared_boundary_unwinds_only_the_exact_unused_claim_before_refusing() {
    for previous in [None, Some(predecessor())] {
        for phase in 0..=6 {
            let root = Root::new();
            let reservation = prepared(&root.0, previous.clone(), phase);
            let record = reservation.record;
            for _ in 0..2 {
                recover(&root.0, "fixture").unwrap();
                assert!(!root.0.join(&record.session_id).exists());
                assert_eq!(runtime::read_json(&marker(&root.0)).ok(), previous);
                replay(
                    &root.state(),
                    &record.guard,
                    "",
                    Outcome::Refused("interrupted".into()),
                );
            }
        }
    }
}

#[test]
fn conflicting_marker_claim_file_or_incarnation_blocks_cleanup_and_the_next_live_claim() {
    for change in ["marker", "claimed", "token", "directory"] {
        let root = Root::new();
        let state = root.state();
        let attempt = prepared(&root.0, Some(predecessor()), 3);
        let dir = root.0.join(&attempt.record.session_id);
        let guard = attempt.record.guard.clone();
        let session = dir.join("session.json");
        match change {
            "marker" => runtime::write_json(&marker(&root.0), &predecessor()).unwrap(),
            "claimed" => fs::write(dir.join("claimed"), b"").unwrap(),
            "token" => {
                let mut data = runtime::read_json(&session).unwrap();
                data["token"] = json!(runtime::random_id().unwrap());
                runtime::write_json(&session, &data).unwrap();
            }
            _ => {
                fs::rename(&dir, root.0.join("moved")).unwrap();
                runtime::private_dir(&dir).unwrap();
            }
        }
        *state.launch_gate.lock().unwrap() = Some(attempt);
        let before = runtime::read_json(&marker(&root.0)).unwrap();
        assert!(state.claim_launch().is_err());
        assert!(recover(&root.0, "fixture").is_err());
        assert_eq!(runtime::read_json(&marker(&root.0)).unwrap(), before);
        assert!(dir.exists());
        assert!(
            Record::read(&state, &guard.operation)
                .unwrap()
                .unwrap()
                .state
                == Phase::Prepared
        );
    }
}

#[test]
fn restart_after_the_irrevocable_boundary_never_undoes_or_relaunches_even_without_claimed() {
    for claimed in [true, false] {
        let root = Root::new();
        let mut record = prepared(&root.0, None, 3).record;
        let dir = root.0.join(&record.session_id);
        if claimed {
            fs::write(dir.join("claimed"), b"").unwrap();
        }
        record.state = Phase::OutcomeUnknown;
        record.save(&root.0).unwrap();
        let original = runtime::read_json(&marker(&root.0)).unwrap();
        recover(&root.0, "fixture").unwrap();
        replay(&root.state(), &record.guard, "", Outcome::Unknown);
        assert!(dir.join("session.json").exists());
        assert_eq!(runtime::read_json(&marker(&root.0)).unwrap(), original);
    }
}

#[test]
fn voice_permit_requires_the_same_private_live_listener_and_a_single_positive_byte() {
    let root = Root::new();
    let socket = root.0.join("call-auth.sock");
    let listener = runtime::bind(&socket).unwrap();
    let mut guard = Guard::fixture("codex", Some(voice()));
    guard.listener = Some(late_mail_peer::socket_identity(&socket).unwrap());
    let packet = json!({"voice_launch":guard});
    let owner = thread::spawn(move || {
        for answer in [b"y".as_slice(), b"", b"yy"] {
            let mut stream = listener.accept().unwrap().0;
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), packet);
            stream.write_all(answer).unwrap();
        }
    });
    authorize_voice(&guard, &root.0).unwrap();
    assert!(authorize_voice(&guard, &root.0).is_err());
    assert!(authorize_voice(&guard, &root.0).is_err());
    owner.join().unwrap();
    assert!(authorize_voice(&guard, &root.0).is_err());
    fs::rename(&socket, root.0.join("retired")).unwrap();
    let _replacement = runtime::bind(&socket).unwrap();
    assert!(authorize_voice(&guard, &root.0).is_err());
    guard.listener = Some(late_mail_peer::socket_identity(&socket).unwrap());
    let start = Instant::now();
    assert!(authorize_voice(&guard, &root.0).is_err());
    assert!(start.elapsed() < Duration::from_millis(500));
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(authorize_voice(&guard, &root.0).is_err());
    fs::remove_file(&socket).unwrap();
    assert!(authorize_voice(&guard, &root.0).is_err());
}

#[test]
fn an_old_supervisor_cannot_receive_a_prompt_even_if_it_accepts_owner_launch() {
    let root = Root::new();
    let socket = root.0.join("daemon");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        let mut stream = listener.accept().unwrap().0;
        assert_eq!(runtime::read_control(&mut stream).unwrap()["op"], "hello");
        runtime::write_control(
            &mut stream,
            &json!({"op":"hello","protocol_version":1,
            "endpoint_id":"fixture","capabilities":["owner-launch"]}),
        )
        .unwrap();
        assert!(runtime::read_control(&mut stream).is_err());
    });
    let mut client = Client::dial(&socket, CAPS).unwrap();
    assert!(
        Guard::fixture("agy", None)
            .launch(&mut client, "hidden", "")
            .is_err()
    );
    drop(client);
    peer.join().unwrap();
}

fn wait_for(mut check: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(6);
    while !check() {
        assert!(
            Instant::now() < end,
            "timed out waiting for synthetic supervisor"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

struct Daemon(std::process::Child);
impl Daemon {
    fn start(root: &Path) -> Self {
        use std::process::{Command, Stdio};
        let child = Command::new(
            std::env::var_os("SWARM_TEST_BIN").expect("build swarm and set SWARM_TEST_BIN"),
        )
        .env_clear()
        .env("HOME", root)
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .env("SWARM_DAEMON_STATE", root)
        .env("SWARM_DAEMON_SOCK", root.join("d"))
        .env("DISCORD_TOKEN", "synthetic-bot")
        .env("SWARM_SPEECH_KEY", "synthetic-key")
        .env("LC_DISCORD_TOKEN", "synthetic-locale")
        .arg("daemon")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
        let daemon = Self(child);
        wait_for(|| Self::dial(root).is_ok());
        daemon
    }

    fn dial(root: &Path) -> io::Result<Client> {
        let route = late_mail_peer::route(root, &root.join("d"))?;
        late_mail_peer::connect_with(&route, CAPS, Instant::now() + Duration::from_secs(2))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn install(root: &Path) -> (File, UnixListener, String) {
    let cwd = root.join("project");
    runtime::private_dir(&cwd).unwrap();
    let meta = cwd.metadata().unwrap();
    let socket = root.join("d");
    let cfg = json!({"version":1,"enabled":true,"mode":"personal","manager_cli":"codex","project_access":"vm",
        "installation_id":"fixture","application_id":"122","owner_id":"233","dm_channel_id":"344","name":"private",
        "work_dir":cwd,"daemon_socket":socket,"token_file":root.join("token"),
        "supervisor":{"state_dir":root,"log":root.join("daemon.log"),"lock":root.join("daemon.lock")},
        "calls":{"mode":"personal-command","guild_id":"455","room_id":"566","discussion_id":"344","speech_state_dir":root}});
    runtime::write_json(&root.join("config.json"), &cfg).unwrap();
    runtime::write_json(&root.join(".rust-offline-owner.json"), &json!("fixture")).unwrap();
    runtime::write_json(&root.join("discord-active.json"), &json!(root)).unwrap();
    runtime::write_json(
        &root.join("discord-enrollments-v1.json"),
        &json!({"fixture":{
        "directory":root,"application_id":"122","owner_id":"233","supervisor_socket":socket}}),
    )
    .unwrap();
    runtime::write_json(&root.join(".rust-vm-manager-grant-v1.json"),&json!({
        "schema":1,"authority":"discord-connect","installation_id":"fixture","application_id":"122","owner_id":"233",
        "mode":"personal","personal_channel":"344","guilds":null,"channels":null,"supervisor":root,"socket":socket,
        "place":root,"cwd":cwd,"cwd_identity":[meta.dev(),meta.ino()]})).unwrap();
    runtime::write_atomic(&root.join("token"), |f| f.write_all(b"fixture-token")).unwrap();
    runtime::write_atomic(&root.join("openai.key"), |f| f.write_all(b"fixture-key")).unwrap();
    let registration = discord::fixture_control_grant(root, "fixture").unwrap();
    let lease = runtime::lock(&root.join("bridge.lock")).unwrap();
    let listener = runtime::bind(&root.join("bridge.sock")).unwrap();
    (lease, listener, registration.generation)
}

fn journal(root: &Path, guard: &Guard, prompt: &str) {
    runtime::write_json(&root.join("rust-control-launches-v1.json"),&json!({
        "version":1,"installation":"fixture","records":[{"guard":guard,"hash":guard.fingerprint(prompt,"").unwrap(),
            "at":spawn::now_ms(),"outcome":Outcome::Unknown}]})).unwrap();
}

fn actual_guard(root: &Path, generation: &str, interaction: u64, voice: Option<Voice>) -> Guard {
    let (_grant, value) = discord::lock_control_grant(root, "fixture", generation).unwrap();
    Guard::new(
        &value,
        &super::super::endpoint(root),
        &spawn::new_id().unwrap(),
        interaction,
        if voice.is_some() { "codex" } else { "agy" },
        Deadline::at(Instant::now()).unwrap(),
        voice,
    )
    .unwrap()
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn launch_with_permit(
    daemon: &Daemon,
    client: &mut Client,
    listener: &UnixListener,
    guard: &Guard,
    prompt: &str,
    allow: bool,
) -> Outcome {
    assert_eq!(guard.connector_pid, std::process::id());
    assert_eq!(
        guard.connector_birth,
        runtime::birth(guard.connector_pid).unwrap()
    );
    let packet = if guard.voice.is_some() {
        json!({"voice_launch":guard})
    } else {
        json!({"launch":guard,"hash":guard.fingerprint(prompt,"").unwrap()})
    };
    thread::scope(|scope| {
        let challenge = scope.spawn(|| {
            let end = Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                if let Ok((stream, _)) = listener.accept() {
                    break stream;
                }
                assert!(Instant::now() < end, "missing final launch challenge");
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(late_mail_peer::peer(&stream).unwrap(), daemon.0.id());
            stream
                .set_read_timeout(Some(Duration::from_millis(300)))
                .unwrap();
            let mut bytes = Vec::new();
            (&mut stream).take(2049).read_to_end(&mut bytes).unwrap();
            assert!(bytes.len() <= 2048);
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), packet);
            if allow {
                stream.write_all(b"y").unwrap();
            }
        });
        let result = guard.launch(client, prompt, "").unwrap();
        challenge.join().unwrap();
        result
    })
}

#[test]
#[ignore = "set SWARM_TEST_BIN to the candidate Rust swarm executable; uses only temporary fake providers"]
fn installed_guarded_owner_launch_is_literal_pinned_and_exact_across_restart() {
    let root = Root::new();
    let root = &root.0;
    executable(
        &root.join("agy"),
        r#"#!/bin/sh
if [ "$1" = --version ]; then
    if [ -e "$HOME/hold" ]; then
        touch "$HOME/probing"
        while [ -e "$HOME/hold" ]; do sleep 0.02; done
    fi
    echo 1.1.0
    exit 0
fi
test "$1" = --prompt-interactive && test "$#" = 2 || exit 3
test -z "$DISCORD_TOKEN$SWARM_SPEECH_KEY$LC_DISCORD_TOKEN" || exit 4
pwd -P >> "$HOME/effects"
printf %s "$2" > "$HOME/literal"
sleep 1
"#,
    );
    let (_lease, _listener, generation) = install(root);
    let control = runtime::bind(&root.join("control.sock")).unwrap();
    control.set_nonblocking(true).unwrap();
    let daemon = Daemon::start(root);
    let mut client = Daemon::dial(root).unwrap();
    let prompt = "two words; $(touch attacked)\n\t東京";
    let mut stale = actual_guard(root, &generation, 1, None);
    stale.generation = runtime::random_id().unwrap();
    journal(root, &stale, prompt);
    assert!(matches!(
        stale.launch(&mut client, prompt, "").unwrap(),
        Outcome::Refused(_)
    ));
    let swapped = actual_guard(root, &generation, 2, None);
    journal(root, &swapped, prompt);
    fs::write(root.join("hold"), b"").unwrap();
    let original = root.join("project");
    let saved = root.join("saved");
    let negative = thread::scope(|scope| {
        let pending = scope.spawn(|| swapped.launch(&mut client, prompt, "").unwrap());
        wait_for(|| root.join("probing").exists());
        let swapped = &swapped;
        let mut other = Daemon::dial(root).unwrap();
        let status = scope.spawn(move || {
            swapped
                .status(&mut other, &swapped.fingerprint(prompt, "").unwrap())
                .unwrap()
        });
        thread::sleep(Duration::from_millis(30));
        assert!(!status.is_finished(), "status must wait for this operation");
        fs::rename(&original, &saved).unwrap();
        runtime::private_dir(&original).unwrap();
        fs::remove_file(root.join("hold")).unwrap();
        let negative = pending.join().unwrap();
        assert_eq!(negative, status.join().unwrap());
        negative
    });
    assert!(matches!(negative, Outcome::Refused(_)));
    fs::remove_dir(&original).unwrap();
    fs::rename(&saved, &original).unwrap();
    assert!(client.sessions().unwrap().is_empty());
    let revoked = actual_guard(root, &generation, 4, None);
    journal(root, &revoked, prompt);
    let denied = launch_with_permit(&daemon, &mut client, &control, &revoked, prompt, false);
    assert_eq!(denied, Outcome::Refused("authority".into()));
    assert_eq!(revoked.launch(&mut client, prompt, "").unwrap(), denied);
    assert_eq!(
        revoked
            .status(&mut client, &revoked.fingerprint(prompt, "").unwrap())
            .unwrap(),
        denied
    );
    assert!(client.sessions().unwrap().is_empty());
    assert!(!root.join("effects").exists());
    let guard = actual_guard(root, &generation, 3, None);
    let hash = guard.fingerprint(prompt, "").unwrap();
    journal(root, &guard, prompt);
    let applied = launch_with_permit(&daemon, &mut client, &control, &guard, prompt, true);
    let Outcome::Applied(id) = &applied else {
        panic!("unexpected receipt {applied:?}")
    };
    assert_eq!(guard.launch(&mut client, prompt, "").unwrap(), applied);
    assert_eq!(guard.status(&mut client, &hash).unwrap(), applied);
    wait_for(|| root.join("literal").exists());
    assert_eq!(fs::read_to_string(root.join("literal")).unwrap(), prompt);
    assert!(!original.join("attacked").exists());
    let session = root.join("rust-v1").join(id.split_once('/').unwrap().1);
    wait_for(|| session.join("exit.json").exists());
    assert_eq!(
        runtime::read_json(&session.join("exit.json")).unwrap()["code"],
        0
    );
    drop(client);
    drop(daemon);
    let _replacement = Daemon::start(root);
    let mut client = Daemon::dial(root).unwrap();
    assert_eq!(guard.status(&mut client, &hash).unwrap(), applied);
    assert_eq!(guard.launch(&mut client, prompt, "").unwrap(), applied);
    assert_eq!(
        fs::read_to_string(root.join("effects")).unwrap(),
        format!("{}\n", original.display())
    );
    assert_eq!(client.sessions().unwrap().len(), 1);
    assert!(guard.launch(&mut client, "changed", "").is_err());
}

fn voice_intent(root: &Path, guard: &Guard) -> Value {
    let dir = root.join("v-c");
    let bridge = dir.join("manager-v1");
    let identity = json!([
        "fixture",
        "122",
        "233",
        "344",
        root.join("d"),
        "personal-command",
        "codex"
    ]);
    let digest = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&identity).unwrap())
    );
    let conversation = format!("discord-teammate-dt_{}", &digest[..32]);
    let launch = json!({"agent":"codex","name":"Discord voice · Codex","cwd":root.join("project"),
        "options":{},"env":null,"cols":120,"rows":32,"initial_prompt":"","manager":{
            "conversation_id":conversation,"bridge_socket":bridge.join("bridge.sock"),
            "auth_file":bridge.join("bridge.auth"),"native_cli":true}});
    let id = |dir: &Path| {
        let meta = dir.metadata().unwrap();
        [meta.dev(), meta.ino()]
    };
    runtime::write_json(
        &dir.with_extension("id"),
        &json!({"version":1,"identity":identity,
        "parent":id(root),"directory":id(&dir)}),
    )
    .unwrap();
    runtime::write_json(&dir.join("rust-text-v1.json"),&json!({
        "version":4,"identity":identity,"manager":{"generation":1,"launch_operation":guard.operation,
            "launch":launch,"manager_cli":"codex","voice_launch":guard,"control_generation":guard.generation}})).unwrap();
    launch
}

#[test]
#[ignore = "set SWARM_TEST_BIN to the candidate Rust swarm executable; uses a temporary fake Codex"]
fn installed_guarded_voice_refuses_before_spawn_and_keeps_unknown_after_cutover() {
    let root = Root::new();
    let root = &root.0;
    executable(
        &root.join("codex"),
        r#"#!/bin/sh
if [ "$1" = --version ]; then echo codex-cli 0.167.0; exit 0; fi
echo "$1" >> "$HOME/effects"
exit 1
"#,
    );
    let (_lease, _listener, generation) = install(root);
    runtime::private_dir(&root.join(".codex")).unwrap();
    runtime::write_json(
        &root.join(".codex/auth.json"),
        &json!({"auth_mode":"chatgpt","tokens":{"account_id":"synthetic"}}),
    )
    .unwrap();
    let bridge = root.join("v-c/manager-v1");
    runtime::private_dir(&bridge).unwrap();
    runtime::write_atomic(&bridge.join("bridge.auth"), |f| {
        f.write_all(b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    })
    .unwrap();
    let _manager = runtime::bind(&bridge.join("bridge.sock")).unwrap();
    let listener = runtime::bind(&root.join("call-auth.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let daemon = Daemon::start(root);
    let mut client = Daemon::dial(root).unwrap();
    for (interaction, allow) in [(1, false), (2, true)] {
        let guard = actual_guard(root, &generation, interaction, Some(voice()));
        let hash = guard.fingerprint("", "").unwrap();
        let launch = voice_intent(root, &guard);
        let legacy = json!({"op":"owner_launch","operation_id":guard.operation,"launch":launch});
        assert!(client.request_body(legacy, "launch").is_err());
        let result = launch_with_permit(&daemon, &mut client, &listener, &guard, "", allow);
        assert_eq!(result, guard.status(&mut client, &hash).unwrap());
        assert_eq!(result, guard.launch(&mut client, "", "").unwrap());
        if allow {
            assert_eq!(result, Outcome::Unknown);
            assert_eq!(
                fs::read_to_string(root.join("effects")).unwrap(),
                "app-server\n"
            );
            drop(client);
            drop(daemon);
            let _restart = Daemon::start(root);
            let mut new = Daemon::dial(root).unwrap();
            assert_eq!(guard.status(&mut new, &hash).unwrap(), Outcome::Unknown);
            assert_eq!(guard.launch(&mut new, "", "").unwrap(), Outcome::Unknown);
            assert_eq!(
                fs::read_to_string(root.join("effects")).unwrap(),
                "app-server\n"
            );
            return;
        }
        assert_eq!(result, Outcome::Refused("authority".into()));
        assert!(client.sessions().unwrap().is_empty());
        assert_eq!(
            fs::read_dir(root.join("rust-v1/manager-launches"))
                .unwrap()
                .count(),
            0
        );
        assert!(!root.join("effects").exists());
    }
}

#[test]
fn failed_writes_require_readback_and_never_release_a_possible_spawn() {
    for after_rename in [false, true] {
        for fault in [
            "reservation",
            "session",
            "marker",
            "restore",
            "terminal",
            "cutover",
        ] {
            let root = Root::new();
            let state = root.state();
            let previous = predecessor();
            let phase = match fault {
                "reservation" => 0,
                "marker" => 2,
                _ => 3,
            };
            let mut attempt = prepared(&root.0, Some(previous.clone()), phase);
            let guard = attempt.record.guard.clone();
            let dir = root.0.join(&attempt.record.session_id);
            let file = dir.join("session.json");
            let operation = root
                .0
                .join("operations")
                .join(format!("{:x}.json", Sha256::digest(&guard.operation)));
            let target = match fault {
                "session" => file.clone(),
                "marker" | "restore" => marker(&root.0),
                _ => operation,
            };
            runtime::FAIL_WRITE.with(|armed| armed.replace(Some((target, after_rename))));
            let result = match fault {
                "reservation" => attempt.claim(
                    &root.0,
                    Some(&json!({"launch":{"manager":{"conversation_id":"conversation"}}})),
                    Some(previous.clone()),
                ),
                "session" => {
                    let data = runtime::read_json(&file).unwrap();
                    fs::remove_file(&file).unwrap();
                    runtime::write_json(&file, &data)
                }
                "marker" => attempt.publish_marker(&root.0),
                "restore" | "terminal" => attempt.record.refuse(&root.0, "authority").map(drop),
                "cutover" => {
                    attempt.record.state = Phase::OutcomeUnknown;
                    attempt.record.save(&root.0)
                }
                _ => unreachable!(),
            };
            assert!(result.is_err(), "{fault} {after_rename}");
            assert!(runtime::FAIL_WRITE.with(|armed| armed.borrow().is_none()));
            *state.launch_gate.lock().unwrap() = Some(attempt);
            let actual = Record::read(&state, &guard.operation).unwrap().unwrap();
            let unknown = after_rename && fault == "cutover";
            if !unknown && !(fault == "terminal" && after_rename) {
                assert!(actual.state == Phase::Prepared, "{fault}");
            }
            drop(state.claim_launch().unwrap());
            recover(&root.0, "fixture").unwrap();
            let actual = Record::read(&state, &guard.operation).unwrap().unwrap();
            if unknown {
                assert!(actual.state == Phase::OutcomeUnknown);
                assert!(file.exists());
                assert!(
                    state
                        .sessions
                        .read()
                        .unwrap()
                        .contains_key(&actual.session_id)
                );
                assert_ne!(runtime::read_json(&marker(&root.0)).unwrap(), previous);
            } else {
                assert!(actual.state == Phase::Refused);
                assert!(!dir.exists());
                assert_eq!(runtime::read_json(&marker(&root.0)).unwrap(), previous);
            }
        }
    }
}

#[test]
fn a_launch_gate_wait_cannot_extend_or_restore_either_grant() {
    for is_voice in [false, true] {
        for revoke in [false, true] {
            let temp = Root::new();
            let root = &temp.0;
            let (_lease, _listener, generation) = install(root);
            let _call = runtime::bind(&root.join("call-auth.sock")).unwrap();
            let (state, _lock, _daemon) = owner(root);
            let path = &state.root;
            let mut guard = actual_guard(root, &generation, 1, is_voice.then(voice));
            executable(
                &root.join(&guard.agent),
                if is_voice {
                    "#!/bin/sh\necho codex-cli 0.167.0\n"
                } else {
                    "#!/bin/sh\necho 1.1.0\n"
                },
            );
            let prepared = Session::prepare(
                &json!({"launch":{"agent":guard.agent,"cwd":root.join("project"),
                "env":[format!("PATH={}",root.display()),format!("HOME={}",root.display())]}}),
            )
            .unwrap();
            if !revoke {
                guard.deadline =
                    Deadline::at(Instant::now() - Duration::from_millis(9_000)).unwrap();
            }
            let prompt = if is_voice { "" } else { "literal" };
            if !is_voice {
                journal(root, &guard, prompt);
            }
            let attempt =
                Reservation::new(path, guard.clone(), guard.fingerprint(prompt, "").unwrap())
                    .unwrap();
            let id = attempt.record.session_id.clone();
            drop(attempt.record.authorize(&state).unwrap());
            let gate = state.claim_launch().unwrap();
            let refused = thread::scope(|scope| {
                let state = &state;
                let (begun, ready) = std::sync::mpsc::sync_channel(0);
                let launch = scope.spawn(move || {
                    begun.send(()).unwrap();
                    reserve_and_start(state, attempt, Ok((prepared, None))).unwrap()
                });
                ready.recv().unwrap();
                if revoke {
                    discord::fixture_control_grant(root, "fixture").unwrap();
                } else {
                    thread::sleep(
                        guard.deadline.remaining().unwrap_or_default() + Duration::from_millis(5),
                    );
                }
                assert!(!launch.is_finished());
                drop(gate);
                launch.join().unwrap()
            });
            assert_eq!(
                refused,
                Outcome::Refused(if revoke { "authority" } else { "expired" }.into())
            );
            replay(&state, &guard, prompt, refused);
            assert!(state.sessions.read().unwrap().is_empty());
            assert!(!path.join(&id).exists());
            assert!(!path.join(format!(".preparing-{id}")).exists());
        }
    }
}

thread_local! {
    static AFTER_SYNC: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<()>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn after_sync(root: &Path, record: &Record) {
    if let Some(barrier) = AFTER_SYNC.take() {
        assert!(record.state == Phase::OutcomeUnknown);
        record.require_current(root).unwrap();
        barrier.send(()).unwrap();
    }
}

fn owner(root: &Path) -> (State, File, UnixListener) {
    let lock = runtime::lock(&root.join("daemon.lock")).unwrap();
    let daemon = runtime::bind(&root.join("d")).unwrap();
    let path = root.join("rust-v1");
    runtime::private_dir(&path.join("operations")).unwrap();
    let mut state = super::super::manager_reservation_tests::fixture(&path, Default::default());
    state.endpoint = super::super::endpoint(root);
    state.socket = root.join("d");
    state.socket_identity = late_mail_peer::socket_identity(&state.socket).unwrap();
    let identity = lock.metadata().unwrap();
    state.lock_identity = [identity.dev(), identity.ino()];
    (state, lock, daemon)
}

#[test]
fn expiry_after_durable_unknown_before_spawn_restores_the_marker_and_releases_the_slot() {
    let root = Root::new();
    let state = &root.state();
    let prior = predecessor();
    let mut guard = Guard::fixture("codex", Some(voice()));
    guard.deadline = Deadline::at(Instant::now() - Duration::from_secs(8)).unwrap();
    let first = prepared_for(&root.0, Some(prior.clone()), 3, guard.clone());
    let id = first.record.session_id.clone();
    let effect = &root.0.join("child-started");
    let outcome = thread::scope(|scope| {
        let (blocked, release) = std::sync::mpsc::sync_channel(0);
        let worker = scope.spawn(move || {
            let mut gate = state.claim_launch().unwrap();
            *gate = Some(first);
            let mut shim = Command::new("/usr/bin/touch");
            shim.arg(effect);
            AFTER_SYNC.replace(Some(blocked));
            let result =
                spawn_guarded(&state.root, &mut gate.as_mut().unwrap().record, &mut shim).unwrap();
            assert!(matches!(result, SpawnAttempt::Expired));
            assert!(gate.as_ref().unwrap().record.state == Phase::Prepared);
            refuse(state, &mut gate, "expired").unwrap()
        });
        wait_for(|| {
            Record::read(state, &guard.operation)
                .unwrap()
                .unwrap()
                .state
                == Phase::OutcomeUnknown
        });
        assert!(state.launch_gate.try_lock().is_err());
        assert_eq!(
            runtime::read_json(&marker(&root.0)).unwrap()["session_id"],
            id
        );
        thread::sleep(guard.deadline.remaining().unwrap_or_default() + Duration::from_millis(3));
        release.recv_timeout(Duration::from_secs(3)).unwrap();
        worker.join().unwrap()
    });
    assert_eq!(outcome, Outcome::Refused("expired".into()));
    assert!(!effect.exists());
    assert!(!root.0.join(id).exists());
    assert!(state.sessions.read().unwrap().is_empty());
    assert_eq!(runtime::read_json(&marker(&root.0)).unwrap(), prior);
    replay(state, &guard, "", outcome);
    recover(&root.0, "fixture").unwrap();
    replay(
        &root.state(),
        &guard,
        "",
        Outcome::Refused("expired".into()),
    );
    let mut gate = state.claim_launch().unwrap();
    *gate = Some(prepared(&root.0, Some(prior), 3));
    let mut shim = Command::new("/usr/bin/touch");
    shim.arg(effect);
    let SpawnAttempt::Attempted(child) =
        spawn_guarded(&state.root, &mut gate.as_mut().unwrap().record, &mut shim).unwrap()
    else {
        panic!("fresh launch unexpectedly expired");
    };
    assert!(child.unwrap().wait().unwrap().success());
    assert!(effect.exists());
}

#[test]
fn unusable_log_refuses_before_consuming_approval_or_publishing_the_session() {
    let temp = Root::new();
    let root = &temp.0;
    let (_lease, _listener, generation) = install(root);
    let (state, _lock, _daemon) = owner(root);
    let guard = actual_guard(root, &generation, 1, None);
    let prompt = "literal";
    journal(root, &guard, prompt);
    executable(&root.join("agy"), "#!/bin/sh\necho 1.1.0\n");
    let plan = Session::prepare(
        &json!({"launch":{"agent":"agy","cwd":root.join("project"),"initial_prompt":prompt,
        "env":[format!("PATH={}",root.display()),format!("HOME={}",root.display())]}}),
    )
    .unwrap();
    let request = Reservation::new(
        &state.root,
        guard.clone(),
        guard.fingerprint(prompt, "").unwrap(),
    )
    .unwrap();
    let id = request.record.session_id.clone();
    assert_eq!(
        crate::clean::DiagnosticLog::path(root),
        root.join("daemon.log")
    );
    runtime::private_dir(&root.join("daemon.log")).unwrap();
    let result = reserve_and_start(&state, request, Ok((plan, None))).unwrap();
    assert_eq!(result, Outcome::Refused("unavailable".into()));
    assert!(state.sessions.read().unwrap().is_empty());
    assert!(!state.root.join(id).exists());
    replay(&state, &guard, prompt, result);
}

#[test]
fn stopped_go_neither_negotiates_nor_accepts_guarded_launches() {
    let root = Root::new();
    let mut state = root.state();
    state.stopped_go = Some(super::super::stopped_go::Store::open_cutover(&root.0).unwrap());
    let state = Arc::new(state);
    let socket = runtime::bind(&state.socket).unwrap();
    let server = {
        let state = state.clone();
        thread::spawn(move || {
            let stream = socket.accept().unwrap().0;
            let _ = super::super::connection(stream, &state);
        })
    };
    let mut client = Client::dial(&state.socket, CAPS).unwrap();
    assert!(!client.supports(CAP));
    let (_local, stream) = peer(&root.0);
    for (guard, prompt) in [
        (Guard::fixture("agy", None), "literal"),
        (Guard::fixture("codex", Some(voice())), ""),
    ] {
        for status in [false, true] {
            let body = request(&guard, status, prompt);
            assert!(handle(&state, &stream, &body, CAPS).is_err());
            assert!(
                client
                    .request_body(body, if status { STATUS } else { LAUNCH })
                    .is_err()
            );
        }
        assert!(Record::read(&state, &guard.operation).unwrap().is_none());
    }
    drop(client);
    server.join().unwrap();
    assert!(state.sessions.read().unwrap().is_empty());
    assert_eq!(
        fs::read_dir(state.root.join("operations")).unwrap().count(),
        0
    );
}
