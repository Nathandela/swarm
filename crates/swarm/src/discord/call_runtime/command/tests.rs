use super::super::{CALL_SOCKET, auth_request, authority::Endpoint, listen, stop};
use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

struct Fixture {
    dir: PathBuf,
    cfg: Config,
    continuity: Continuity,
    voice: VoiceControl,
    listener: Option<super::super::authority::Authority>,
}

impl Fixture {
    fn open() -> Self {
        let dir = crate::test_temp::root().join(format!("cmd-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let key = dir.join("openai.key");
        fs::write(&key, "fixture-key").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let cfg = Config(json!({
            "mode":"personal","project_access":"vm","owner_id":"4","application_id":"3",
            "installation_id":"local","daemon_socket":"/fixture.sock","dm_channel_id":"6",
            "calls":{"mode":"personal-command","guild_id":"1","room_id":"2","discussion_id":"6",
                "speech_state_dir":dir,"helper_path":dir.join("helper")}
        }));
        let continuity = Continuity::default();
        let listener = listen(&cfg, &dir, &continuity).unwrap();
        assert!(listener.is_some());
        fs::write(dir.join("helper"), "exit 0").unwrap();
        let voice = VoiceControl::new(&continuity);
        let fixture = Self {
            dir,
            cfg,
            continuity,
            voice,
            listener,
        };
        fixture.connect(1);
        fixture
    }

    fn connect(&self, epoch: u64) {
        self.voice.connect(epoch);
        self.voice.setup(Setup {
            cfg: self.cfg.clone(),
            pin: super::super::authority::Pin::read(&self.dir.join(CALL_SOCKET)).unwrap(),
            key: "fixture-key".into(),
            key_file: self.dir.join("openai.key"),
            helper: Arc::new(Helper::open(&self.dir.join("helper")).unwrap()),
            permissions: |_| true,
        });
        let mut room = Room::new("1", "2", "4", "3", self.continuity.connect()).unwrap();
        room.command();
        room.event(&json!({"s":1,"t":"GUILD_CREATE","d":{
            "id":"1","channels":[{"type":2,"id":"2"}],"voice_states":[]
        }}));
        self.voice.observe(&room, true);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.listener.take();
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

fn guard(fixture: &Fixture, start: &VoiceStart) -> Value {
    let pin = super::super::authority::Pin::read(&fixture.dir.join(CALL_SOCKET)).unwrap();
    json!({"interaction":start.interaction,"agent":start.agent,"generation":"registration",
        "installation_id":"local","operation":"unique","connector_pid":std::process::id(),
        "connector_birth":runtime::birth(std::process::id()).unwrap(),"listener":pin.id,"endpoint":"ep","deadline":{"boot":"test","until_ms":100},
        "voice":{"epoch":start.epoch,"slot":start.agent,"sequence":start.sequence}})
}

fn scope(agent: &str) -> Value {
    let conversation = format!("discord-teammate-{agent}");
    json!({"installation_id":"local","owner_id":"4","application_id":"3","channel_id":"6",
        "supervisor_socket":"/fixture.sock","discussion_slot":agent,"control_generation":"registration",
        "endpoint_id":"ep","session":"ep/manager","instance":"birth",
        "binding":{"session":"ep/manager","session_instance":"birth","native_session_id":"thread",
            "conversation_id":conversation,"provider":agent,"native_generation":"generation",
            "observation_generation":"observation","login_epoch":"login"},
        "launch":{"agent":agent,"manager":{"conversation_id":conversation,"native_cli":true}}})
}

#[test]
fn launch_listener_precedes_manager_and_consumes_only_one_exact_request() {
    let fixture = Fixture::open();
    let voice = &fixture.voice;
    let endpoint = Endpoint::attach(
        &fixture.cfg,
        &fixture.dir,
        &fixture.continuity,
        Some(voice.clone()),
    )
    .unwrap();
    let start = voice.reserve(1, 100, 12, "codex").unwrap();
    let packet = json!({"voice_launch":guard(&fixture,&start)});
    assert!(auth_request(&fixture.dir, &packet).is_err());
    voice
        .confirmed(&start, guard(&fixture, &start), START)
        .unwrap();
    assert_eq!(voice.status(), "agent starting");
    for field in [
        "generation",
        "operation",
        "endpoint",
        "connector_birth",
        "connector_pid",
        "installation_id",
        "agent",
        "voice",
    ] {
        let mut wrong = packet.clone();
        wrong["voice_launch"][field] = Value::Null;
        assert!(auth_request(&fixture.dir, &wrong).is_err(), "{field}");
    }
    auth_request(&fixture.dir, &packet).unwrap();
    assert!(voice.scope().is_none());
    assert!(auth_request(&fixture.dir, &packet).is_err());
    assert!(voice.hangup(1, 101, 13));
    assert!(voice.arm(&start, scope("codex")).is_err());
    assert!(voice.quiescent());
    let next = voice.reserve(1, 102, 14, "claude").unwrap();
    voice
        .confirmed(&next, guard(&fixture, &next), START)
        .unwrap();
    assert!(voice.hangup(1, 103, 15));
    assert!(auth_request(&fixture.dir, &json!({"voice_launch":guard(&fixture,&next)})).is_err());
    voice.disconnect(1);
    drop(endpoint);
    assert!(fixture.dir.join(CALL_SOCKET).exists());
    assert!(stop(&fixture.dir, "other").is_err());
    stop(&fixture.dir, "local").unwrap();
    stop(&fixture.dir, "local").unwrap();
    fixture.connect(2);
    assert_eq!(voice.status(), "suspended");
    assert!(voice.reserve(2, 200, 22, "codex").is_err());
}

#[test]
fn epoch_and_both_unsigned_watermarks_fence_callback_and_manager_races() {
    let fixture = Fixture::open();
    let voice = &fixture.voice;
    let n = u64::MAX - 100;
    let first = voice.reserve(1, n, 10, "claude").unwrap();
    assert!(voice.reserve(1, n + 2, 11, "codex").is_err());
    assert!(!voice.hangup(1, n - 1, 20));
    assert!(!voice.hangup(0, n + 1, 12));
    assert!(voice.current(&first));
    assert!(voice.hangup(1, n + 1, 13));
    assert!(!voice.hangup(1, n + 1, 25));
    assert!(
        voice
            .confirmed(&first, guard(&fixture, &first), START)
            .is_err()
    );
    assert!(!voice.hangup(1, n + 4, 12));
    assert!(!voice.hangup(1, n + 2, 14));
    assert!(voice.reserve(1, n + 3, 15, "codex").is_err());
    assert!(voice.reserve(1, n + 5, 14, "codex").is_err());
    let latest = voice.reserve(1, n + 5, 15, "codex").unwrap();
    voice.release(&first);
    assert!(voice.current(&latest));
    voice.disconnect(1);
    fixture.connect(2);
    let fresh = voice.reserve(2, n + 6, 2, "claude").unwrap();
    assert!(!voice.hangup(1, n + 7, 16));
    assert!(!voice.current(&latest));
    assert!(voice.superseded(&latest));
    assert!(voice.current(&fresh));
    voice.release(&fresh);
    assert!(!voice.superseded(&fresh));
    let following = voice.reserve(2, n + 7, 3, "codex").unwrap();
    assert!(voice.superseded(&fresh));
    assert!(voice.hangup(2, n + 8, 4));
    assert!(voice.superseded(&following));
}

#[test]
fn verifies_preflight_and_pins_scope_before_arm_then_expires_each_phase() {
    let fixture = Fixture::open();
    let voice = &fixture.voice;
    for (i, failure) in [
        "expired",
        "too_late",
        "pending",
        "launch",
        "proof",
        "slot",
        "confirmed",
        "arm",
        "stale",
        "changed",
    ]
    .iter()
    .enumerate()
    {
        let start = voice
            .reserve(1, 100 + i as u64, 3 + i as u64, "codex")
            .unwrap();
        let expire = |expected: Duration| {
            let mut state = voice.lock();
            let deadline = state.session.as_ref().unwrap().deadline.unwrap();
            assert!(deadline > Instant::now() + expected - Duration::from_secs(1));
            state.expire(deadline);
        };
        let mut proof = scope("codex");
        match *failure {
            "expired" => assert!(
                voice
                    .confirmed(&start, guard(&fixture, &start), Duration::ZERO)
                    .is_err()
            ),
            "too_late" => assert!(
                voice
                    .confirmed(&start, guard(&fixture, &start), Duration::from_nanos(1))
                    .is_err()
            ),
            "pending" => expire(START),
            failure => {
                voice
                    .confirmed(&start, guard(&fixture, &start), START)
                    .unwrap();
                if failure == "launch" {
                    assert!(voice.authorize(&json!({"voice_launch":guard(&fixture,&start)})));
                    expire(READY);
                } else if failure == "proof" {
                    assert!(voice.arm(&start, proof).is_err());
                } else {
                    if failure == "slot" {
                        proof = scope("claude");
                    }
                    assert!(voice.refresh(&start, &proof));
                    assert!(voice.scope().is_none());
                    if failure == "confirmed" {
                        proof["binding"]["native_session_id"] = json!("different");
                        assert!(!voice.refresh(&start, &proof));
                    } else if failure == "slot" {
                        assert!(voice.arm(&start, proof).is_err());
                    } else {
                        voice.arm(&start, proof.clone()).unwrap();
                        assert_eq!(voice.scope().unwrap(), proof);
                        assert!(!voice.authorize(&json!({"voice_launch":guard(&fixture,&start)})));
                        match failure {
                            "arm" => expire(ARM),
                            "stale" => voice.lock().expire(Instant::now() + BINDING),
                            _ => {
                                proof["binding"]["session_instance"] = json!("changed");
                                assert!(!voice.refresh(&start, &proof));
                            }
                        }
                    }
                }
            }
        }
        assert!(voice.quiescent(), "{failure}");
    }
    fs::write(fixture.dir.join("openai.key"), "replaced").unwrap();
    let stale = voice.reserve(1, 200, 30, "codex").unwrap();
    assert!(
        voice
            .confirmed(&stale, guard(&fixture, &stale), START)
            .is_err()
    );
}

#[test]
fn command_permissions_require_the_enrolled_ordinary_room_owner_and_bot() {
    let fixture = Fixture::open();
    for (wrong, expected) in [
        ("", true),
        ("room", false),
        ("bot", false),
        ("owner", false),
    ] {
        assert_eq!(
            verify_room(&fixture.cfg, |path| Ok(Some(match path {
                "/channels/2" =>
                    json!({"id":"2","guild_id":"1","type":if wrong=="room" {13} else {2}}),
                "/channels/2/permissions/member/3" =>
                    json!({"permissions":if wrong=="bot" {"1024"} else {"3146752"}}),
                "/channels/2/permissions/member/4" =>
                    json!({"permissions":if wrong=="owner" {"0"} else {"8"}}),
                _ => panic!("unexpected lookup"),
            })))
            .unwrap(),
            expected
        );
    }
}

use super::super::{
    Backends, Callbacks, Driver, FRAME, FRAME_BYTES, Ingress, Readout, STANDARD, call_origin,
    tests::{fixture_gateway, recv, send, voice},
    verify_live,
};
use base64::Engine;
use std::net::{TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread;
use tungstenite::{WebSocket, accept};

static MEDIA_TEST: Mutex<()> = Mutex::new(());
static RENDERING: AtomicBool = AtomicBool::new(false);

fn gateway(f: &Fixture, rekey: bool) -> (Driver, WebSocket<TcpStream>) {
    gateway_with(f, rekey, None)
}

fn gateway_with(
    f: &Fixture,
    rekey: bool,
    callbacks: Option<Arc<Callbacks>>,
) -> (Driver, WebSocket<TcpStream>) {
    let frame = json!({"type":"audio","userId":"4",
        "pcm":STANDARD.encode(1500_i16.to_le_bytes().repeat(FRAME_BYTES/2))});
    let shell = format!(
        r#"if [ "$3" = "--check" ]; then exit 0; fi
read -r start
printf 'started\n' >> "$0.trace"
printf '%s\n' '{{"type":"gateway","data":{{"op":4,"d":{{"guild_id":"1","channel_id":"2","self_deaf":false,"self_mute":false}}}}}}'
read -r first
read -r second
printf '%s\n' '{{"type":"ready"}}'
if [ '{}' = true ]; then
    read -r cue
    printf '%s\n' '{{"type":"fault","code":"dave_changed"}}'
else
    if [ -e "$0.gap" ]; then
        case "$start" in *'"inputGaps":true'*) ;; *) exit 1;; esac
        printf '%s\n' '{frame}' '{{"type":"input_gap","code":"receive_discontinuity"}}'
        for n in 1 2 3 4 5 6; do printf '%s\n' '{frame}'; done
        read -r cue
        case "$cue" in *'"type":"play"'*) ;; *) exit 1;; esac
    fi
    for n in 1 2 3 4 5; do printf '%s\n' '{}'; done
fi
while read -r frame; do
  case "$frame" in *'f39/f39/'*) : > "$0.rendered";; esac
done
"#,
        rekey, frame
    );
    fs::write(f.dir.join("helper"), shell).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let mut socket = accept(tcp).unwrap();
        send(
            &mut socket,
            json!({"op":10,"d":{"heartbeat_interval":60000}}),
        );
        assert_eq!(recv(&mut socket)["d"]["intents"], 4225);
        send(
            &mut socket,
            json!({"op":0,"t":"READY","s":1,"d":{
                "application":{"id":"3"},"user":{"id":"3","bot":true}
            }}),
        );
        send(
            &mut socket,
            json!({"op":0,"s":2,"t":"GUILD_CREATE","d":{
                "id":"1","channels":[{"type":2,"id":"2"}],
                "voice_states":[voice(2,"4",json!("2"))["d"]]
            }}),
        );
        socket
    });
    let (socket, cursor) = fixture_gateway(address, &f.cfg);
    f.voice.disconnect(1);
    f.voice.connect(2);
    let backends = Backends {
        live: false,
        personal: |_| true,
        audience: |_, _, _| panic!("no team permission checks"),
        transcribe: |_, _, pcm| {
            assert_eq!(pcm.len(), FRAME_BYTES * 5);
            Ok("synthetic turn".into())
        },
        render: |cancel, _, text| {
            if text == "Pending." {
                RENDERING.store(true, Ordering::Release);
                wait(|| cancel.canceled());
                RENDERING.store(false, Ordering::Release);
            } else {
                assert_eq!(text, "Verified.");
            }
            Ok(vec![127; FRAME_BYTES])
        },
    };
    let driver = Driver::run(
        socket,
        cursor,
        &f.cfg,
        &f.dir,
        None,
        backends,
        &f.continuity,
        Some(f.voice.clone()),
        callbacks,
    );
    let peer = peer.join().unwrap();
    wait(|| driver.status() == "waiting");
    (driver, peer)
}

fn wait(mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(4);
    while !condition() {
        assert!(Instant::now() < until, "condition not reached");
        thread::sleep(Duration::from_millis(5));
    }
}

fn arm(f: &Fixture, agent: &str, id: u64, seq: u64, launch: bool) -> VoiceStart {
    let start = f.voice.reserve(2, id, seq, agent).unwrap();
    f.voice.confirmed(&start, guard(f, &start), START).unwrap();
    if launch {
        auth_request(&f.dir, &json!({"voice_launch":guard(f,&start)})).unwrap();
    }
    let scope = scope(agent);
    assert!(f.voice.refresh(&start, &scope));
    f.voice.arm(&start, scope).unwrap();
    assert_eq!(f.voice.status(), "leave and re-enter");
    start
}

fn joined(peer: &mut WebSocket<TcpStream>, seq: u64) {
    assert_eq!(recv(peer)["d"]["channel_id"], "2");
    send(peer, voice(seq, "3", json!("2")));
    send(
        peer,
        json!({"op":0,"s":seq+1,"t":"VOICE_SERVER_UPDATE","d":{
            "guild_id":"1","endpoint":"voice.invalid","token":"synthetic"
        }}),
    );
}

#[test]
fn one_reader_switches_after_quiescence_and_rejects_old_live_and_playback_coordinates() {
    let _media = MEDIA_TEST.lock().unwrap();
    let fixture = Fixture::open();
    let f = &fixture;
    let (driver, mut peer) = gateway(f, false);
    let (tx, admitted) = std::sync::mpsc::sync_channel(1);
    f.voice
        .set_transcript_handler(Arc::new(move |agent, origin, text| {
            tx.try_send((agent.to_owned(), origin, text))
                .map_err(|_| io::ErrorKind::WouldBlock.into())
        }));
    assert!(Endpoint::attach(&f.cfg, &f.dir, &f.continuity, Some(f.voice.clone())).is_err());
    let trace = f.dir.join("helper.trace");
    driver.discussion_ready.store(true, Ordering::Release);
    thread::sleep(FRAME * 2);
    assert!(!trace.exists(), "command mode auto-joined a snapshot");
    driver.discussion_ready.store(false, Ordering::Release);
    let start = arm(f, "codex", 100, 2, true);
    send(&mut peer, voice(3, "4", Value::Null));
    let mut muted = voice(4, "4", json!("2"));
    muted["d"]["self_mute"] = json!(true);
    send(&mut peer, muted);
    send(&mut peer, voice(5, "4", json!("2")));
    wait(|| driver.sequence.load(Ordering::Acquire) == 5);
    assert!(!trace.exists(), "unmuting in place granted a join");
    send(&mut peer, voice(6, "4", Value::Null));
    send(&mut peer, voice(7, "4", json!("2")));
    joined(&mut peer, 8);
    let (agent, origin, text) = admitted.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(agent, "codex");
    assert!(driver.inbound.try_recv().is_err());
    assert_eq!(text, "synthetic turn");
    assert_eq!(driver.status(), "encrypted ready");
    let codex = scope("codex");
    assert!(f.voice.refresh(&start, &codex));
    call_origin::validate(&codex, &origin, &text).unwrap();
    assert!(call_origin::validate(&scope("claude"), &origin, &text).is_err());
    assert!(!origin.to_string().contains("fixture-session"));
    verify_live(&f.dir, &origin).unwrap();
    for path in [
        "/discussion_id",
        "/installation_id",
        "/channel_id",
        "/voice/call_id",
        "/voice/generation",
        "/voice/turn_id",
        "/voice/speaker_id",
        "/voice/body_hash",
        "/voice/supervisor_socket",
        "/voice/target/slot",
        "/voice/target/guild_id",
        "/voice/target/room_id",
        "/voice/target/instance",
        "/voice/target/manager",
        "/voice/target/binding",
        "/voice/target/endpoint",
        "/voice/target/arm_id",
        "/voice/target/registration",
        "/voice/target/voice_session",
    ] {
        let mut altered = origin.clone();
        *altered.pointer_mut(path).unwrap() = Value::Null;
        assert!(verify_live(&f.dir, &altered).is_err(), "{path}");
        assert!(
            driver
                .readout
                .try_send(Readout::Publication(
                    "wrong".into(),
                    altered,
                    "Not verified.".into()
                ))
                .is_err(),
            "{path}"
        );
    }
    driver
        .readout
        .try_send(Readout::Publication(
            "final".into(),
            origin.clone(),
            "Verified.".into(),
        ))
        .unwrap();
    wait(|| f.dir.join("helper.rendered").exists());
    assert!(!f.voice.hangup(2, 99, 998));
    assert!(f.voice.hangup(2, 101, 10));
    assert!(
        driver
            .readout
            .try_send(Readout::Acknowledge(origin.clone()))
            .is_err()
    );
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    assert!(
        f.voice.reserve(2, 102, 11, "claude").is_err(),
        "teardown still awaiting departure"
    );
    send(&mut peer, voice(10, "3", Value::Null));
    wait(|| f.voice.quiescent());
    let second = arm(f, "claude", 102, 12, false);
    send(&mut peer, voice(11, "4", Value::Null));
    send(&mut peer, voice(12, "4", json!("2")));
    joined(&mut peer, 13);
    wait(|| driver.status() == "encrypted ready");
    assert!(verify_live(&f.dir, &origin).is_err());
    assert!(
        driver
            .readout
            .try_send(Readout::Acknowledge(origin))
            .is_err()
    );
    let (agent, next, _) = admitted.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(agent, "claude");
    assert!(driver.inbound.try_recv().is_err());
    assert_eq!(next["voice"]["target"]["slot"], "claude");
    verify_live(&f.dir, &next).unwrap();
    let mut changed = scope("claude");
    changed["instance"] = json!("different");
    assert!(!f.voice.refresh(&second, &changed));
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    assert_eq!(fs::read_to_string(trace).unwrap().lines().count(), 2);
    drop(driver);
    assert_eq!(f.voice.epoch(), 0);
}

#[test]
fn command_rekey_waits_for_departure_once_and_retains_the_selected_manager() {
    let _media = MEDIA_TEST.lock().unwrap();
    let fixture = Fixture::open();
    let f = &fixture;
    let (driver, mut peer) = gateway(f, true);
    let start = arm(f, "claude", 200, 2, true);
    send(&mut peer, voice(3, "4", Value::Null));
    send(&mut peer, voice(4, "4", json!("2")));
    joined(&mut peer, 5);
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    assert_eq!(driver.status(), "rekeying");
    assert!(f.voice.refresh(&start, &scope("claude")));
    let starts = || {
        fs::read_to_string(f.dir.join("helper.trace"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(starts(), 1);
    send(&mut peer, voice(7, "3", Value::Null));
    joined(&mut peer, 8);
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    send(&mut peer, voice(10, "3", Value::Null));
    wait(|| f.voice.quiescent());
    assert!(!f.voice.current(&start));
    assert_eq!(starts(), 2);
}

#[test]
fn replaced_listener_and_failed_codec_block_startup_without_unlinking_the_replacement() {
    let mut fixture = Fixture::open();
    let voice = &fixture.voice;
    let first = voice.reserve(1, 100, 2, "codex").unwrap();
    fs::write(fixture.dir.join("helper"), "exit 1").unwrap();
    assert!(
        voice
            .confirmed(&first, guard(&fixture, &first), START)
            .is_err()
    );
    assert!(voice.quiescent());
    fs::write(fixture.dir.join("helper"), "exit 0").unwrap();
    let next = voice.reserve(1, 101, 3, "claude").unwrap();
    let path = fixture.dir.join(CALL_SOCKET);
    fs::rename(&path, fixture.dir.join("old.sock")).unwrap();
    let _replacement = runtime::bind(&path).unwrap();
    assert!(
        voice
            .confirmed(&next, guard(&fixture, &next), START)
            .is_err()
    );
    fixture.listener.take();
    assert!(path.exists());
}

#[test]
fn hangup_during_permission_probe_revokes_before_the_callback_worker_can_continue() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    let fixture = Fixture::open();
    let voice = fixture.voice.clone();
    {
        let mut state = voice.lock();
        let setup = Arc::get_mut(state.setup.as_mut().unwrap()).unwrap();
        setup.permissions = |_| {
            STARTED.store(true, Ordering::Release);
            wait(|| RELEASE.load(Ordering::Acquire));
            true
        };
    }
    let start = voice.reserve(1, 100, 2, "codex").unwrap();
    let challenge = guard(&fixture, &start);
    let worker = {
        let voice = voice.clone();
        let start = start.clone();
        thread::spawn(move || voice.confirmed(&start, challenge, START))
    };
    wait(|| STARTED.load(Ordering::Acquire));
    assert!(voice.hangup(1, 101, 3));
    assert!(!voice.current(&start));
    assert!(!worker.is_finished());
    RELEASE.store(true, Ordering::Release);
    assert!(worker.join().unwrap().is_err());
    assert!(voice.quiescent());
}

#[test]
fn command_drops_damaged_input_and_accepts_a_fresh_turn_after_the_cue() {
    let _media = MEDIA_TEST.lock().unwrap();
    let f = Fixture::open();
    fs::write(f.dir.join("helper.gap"), "").unwrap();
    let (driver, mut peer) = gateway(&f, false);
    let (sent, received) = mpsc::sync_channel(1);
    f.voice
        .set_transcript_handler(Arc::new(move |agent, origin, text| {
            sent.try_send((agent.to_owned(), origin, text)).unwrap();
            Ok(())
        }));
    let start = arm(&f, "codex", 100, 2, true);
    send(&mut peer, voice(3, "4", Value::Null));
    send(&mut peer, voice(4, "4", json!("2")));
    joined(&mut peer, 5);
    let (agent, origin, text) = received.recv_timeout(Duration::from_secs(4)).unwrap();
    assert_eq!(agent, "codex");
    assert_eq!(text, "synthetic turn");
    assert!(f.voice.current(&start));
    assert_eq!(driver.status(), "encrypted ready");
    verify_live(&f.dir, &origin).unwrap();
    driver
        .readout
        .try_send(Readout::Publication(
            "final".into(),
            origin,
            "Verified.".into(),
        ))
        .unwrap();
    wait(|| f.dir.join("helper.rendered").exists());
    assert!(f.voice.hangup(2, 101, 7));
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    assert!(received.try_recv().is_err());
}

#[test]
fn command_transcript_bypasses_a_full_primary_and_failed_slot_handoff_ends_media() {
    let _media = MEDIA_TEST.lock().unwrap();
    let f = Fixture::open();
    let (driver, mut peer) = gateway(&f, false);
    let (sent, observed) = mpsc::sync_channel(1);
    f.voice
        .set_transcript_handler(Arc::new(move |agent, origin, _| {
            sent.try_send((agent.to_owned(), origin)).unwrap();
            Err(io::ErrorKind::WouldBlock.into())
        }));
    let start = arm(&f, "codex", 100, 2, true);
    for seq in 3..131 {
        send(
            &mut peer,
            json!({"op":0,"s":seq,"t":"MESSAGE_CREATE","d":{"id":seq.to_string()}}),
        );
    }
    send(&mut peer, voice(131, "4", Value::Null));
    send(&mut peer, voice(132, "4", json!("2")));
    joined(&mut peer, 133);
    let (agent, origin) = observed.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(agent, "codex");
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    assert!(!f.voice.current(&start));
    assert!(verify_live(&f.dir, &origin).is_err());
    assert!(!driver.disconnected());
    for _ in 0..128 {
        assert!(matches!(
            driver.inbound.try_recv(),
            Ok(Ok(Ingress::Discord(_)))
        ));
    }
    assert!(driver.inbound.try_recv().is_err());
}

#[test]
fn gateway_hangup_fences_automatic_media_before_callback_and_requires_another_entry() {
    use crate::discord::controls::{
        callbacks::{Handler, Reservation},
        schema::Event,
    };
    let _media = MEDIA_TEST.lock().unwrap();
    struct Probe(VoiceControl, mpsc::SyncSender<(bool, bool)>);
    impl Handler for Probe {
        fn current(&self, epoch: u64, generation: &str) -> bool {
            epoch == self.0.epoch() && generation == "registered"
        }
        fn hangup(&self, event: &Event) -> bool {
            let matched = self.0.hangup(event.epoch, event.id, event.sequence);
            let fenced = self.0.readout().0.lock().unwrap().active.is_none();
            self.1.try_send((matched, fenced)).unwrap();
            matched
        }
        fn read(&self, _: &Event) -> String {
            unreachable!()
        }
        fn reserve(&self, _: &Event) -> Result<Reservation, &'static str> {
            unreachable!()
        }
    }
    let mut f = Fixture::open();
    let token = f.dir.join("fixture-token");
    fs::write(&token, "offline").unwrap();
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
    f.cfg.0["calls"]["mode"] = json!("personal");
    f.cfg.0["enabled"] = json!(true);
    f.cfg.0["token_file"] = json!(token);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = Discord::loopback_fixture(&f.cfg, listener.local_addr().unwrap().port()).unwrap();
    let (tx, results) = mpsc::sync_channel(1);
    let callbacks = Arc::new(
        Callbacks::start(
            &f.cfg,
            api,
            "500",
            "registered",
            2,
            Arc::new(Probe(f.voice.clone(), tx)),
        )
        .unwrap(),
    );
    let (driver, mut peer) = gateway_with(&f, false, Some(callbacks.clone()));
    let stale_id = (crate::ipc::spawn::now_ms() - 1_420_070_400_000 - 10_000) << 22;
    send(&mut peer, voice(3, "4", Value::Null));
    send(&mut peer, voice(4, "4", json!("2")));
    driver.discussion_ready.store(true, Ordering::Release);
    wait(|| driver.sequence.load(Ordering::Acquire) == 4);
    let mut primary = scope("codex");
    assert!(driver.adopt_personal_scope(primary.clone()).is_err());
    primary["discussion_slot"] = Value::Null;
    assert!(driver.adopt_personal_scope(primary.clone()).is_err());
    primary["launch"]["manager"]["conversation_id"] = json!(format!(
        "discord-teammate-{}",
        crate::discord::controls::slots::discussion(&f.cfg).unwrap()
    ));
    assert!(!f.dir.join("helper.trace").exists());
    driver.adopt_personal_scope(primary.clone()).unwrap();
    assert!(driver.adopt_personal_scope(primary).is_err());
    joined(&mut peer, 5);
    let Ingress::Transcript(origin, _) = driver
        .inbound
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap()
    else {
        panic!("automatic transcript did not use primary")
    };
    verify_live(&f.dir, &origin).unwrap();
    assert_eq!(f.voice.status(), "active");
    // A missing token makes HTTP acknowledgement impossible, but never delays the stop.
    let hangup = |peer: &mut WebSocket<TcpStream>, seq: u64, id: u64| {
        send(
            peer,
            json!({"op":0,"s":seq,"t":"INTERACTION_CREATE","d":{
                "id":id.to_string(),"application_id":"3","type":2,"context":1,
                "channel_id":"6","channel":{"id":"6","type":1},"user":{"id":"4"},
                "authorizing_integration_owners":{"0":"0"},
                "data":{"type":1,"id":"500","name":"swarm","options":[{"type":1,"name":"hangup","options":[]}]}
            }}),
        );
        results.recv_timeout(Duration::from_secs(2)).unwrap()
    };
    let now = || (crate::ipc::spawn::now_ms() - 1_420_070_400_000) << 22;
    assert!(!f.voice.hangup(1, now(), 7));
    assert!(!f.voice.hangup(2, now(), 4));
    assert_eq!(hangup(&mut peer, 7, stale_id), (false, false));
    driver
        .readout
        .try_send(Readout::Publication(
            "pending".into(),
            origin.clone(),
            "Pending.".into(),
        ))
        .unwrap();
    wait(|| RENDERING.load(Ordering::Acquire));
    let first = now();
    assert_eq!(hangup(&mut peer, 8, first), (true, true));
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    wait(|| !RENDERING.load(Ordering::Acquire));
    assert!(!f.dir.join("helper.rendered").exists());
    assert!(verify_live(&f.dir, &origin).is_err());
    send(&mut peer, voice(9, "3", Value::Null));
    wait(|| f.voice.quiescent());
    assert_eq!(hangup(&mut peer, 10, now() + 1), (false, true));
    send(&mut peer, voice(11, "4", json!("2")));
    wait(|| driver.sequence.load(Ordering::Acquire) == 11);
    assert_eq!(
        fs::read_to_string(f.dir.join("helper.trace"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    send(&mut peer, voice(12, "4", Value::Null));
    send(&mut peer, voice(13, "4", json!("2")));
    joined(&mut peer, 14);
    wait(|| f.voice.status() == "active");
    assert_eq!(hangup(&mut peer, 16, first + 2), (false, false));
    assert_eq!(hangup(&mut peer, 17, now() + 3), (true, true));
    assert!(recv(&mut peer)["d"]["channel_id"].is_null());
    assert_eq!(callbacks.missed(), 5);
    assert!(!driver.disconnected());
}

// Permission probes run off the Gateway on another thread. Route that thread to the same fixture.
impl VoiceControl {
    pub(in crate::discord) fn use_loopback_permissions(&self) {
        use crate::discord::rest::LOOPBACK_FIXTURE_PORT;
        let setup = &mut self.lock().setup;
        Arc::get_mut(setup.as_mut().unwrap()).unwrap().permissions = |cfg| {
            let file = std::path::Path::new(cfg.text("work_dir")).join("voice-port");
            let port = serde_json::from_value(runtime::read_json(&file).unwrap()).unwrap();
            let old = LOOPBACK_FIXTURE_PORT.replace(Some(port));
            let ok = super::permissions(cfg);
            LOOPBACK_FIXTURE_PORT.set(old);
            ok
        };
    }
}

// Use the existing synthetic room fixture only to seed a pending, unconfirmed voice reservation.
impl VoiceControl {
    pub(in crate::discord) fn setup_witness(&self) -> impl Drop {
        let mut fixture = Fixture::open();
        fixture.voice = self.clone();
        fixture.connect(self.epoch());
        fixture
    }
}
