//! Gateway-to-receipt tests with a real private enrollment, reader and HTTP transport.
use super::*;
mod pressure;
mod voice;
use crate::discord::{
    call_room::Continuity,
    call_runtime,
    controls::{Personal, callbacks::Handler, schema},
    gateway,
    receipt::Inbox,
};
use crate::ipc::{field, spawn};
use std::os::unix::net::UnixListener;
use tungstenite::WebSocket;

const WAIT: Duration = Duration::from_secs(5);
#[track_caller]
fn eventually(mut condition: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !condition() {
        assert!(
            Instant::now() < end,
            "timed out waiting for the private control"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

struct Harness {
    driver: call_runtime::Driver,
    controls: Personal,
    gateway: WebSocket<TcpStream>,
    sequence: u64,
    cfg: Config,
    _leases: (fs::File, fs::File, UnixListener),
    bot: Bot,
}
impl Harness {
    fn new() -> io::Result<Self> {
        let bot = Bot::new();
        let mut cfg = bot.place.load()?;
        cfg.0.as_object_mut().unwrap().shift_remove("calls");
        runtime::write_json(&bot.place.dir.join(config::CONFIG), &cfg.0)?;
        bot.cmd("install")?;
        Self::installed(bot)
    }

    fn installed(bot: Bot) -> io::Result<Self> {
        let cfg = bot.place.load()?;
        let leases = bot.place.claim(&cfg)?;
        let api = Discord::connect(&cfg)?;
        let grant = verified(&bot.place, &cfg, &api)?.unwrap();
        let continuity = Continuity::default();
        let mut controls = Personal::start(&bot.place, &cfg, &api, grant, &continuity, &leases.0)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let peer = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(WAIT)).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            gateway::send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":60000}})).unwrap();
            let request: Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(request["op"], 2);
            gateway::send(&mut ws,json!({"op":0,"s":1,"t":"READY","d":{"application":{"id":"122"},"user":{"id":"122","bot":true}}})).unwrap();
            ws
        });
        let (socket, cursor) = call_runtime::tests::fixture_gateway(address, &cfg);
        let gateway = peer.join().unwrap();
        let (voice, callbacks) = controls.connect(true)?;
        let driver = call_runtime::Driver::start_with_controls(
            socket,
            cursor,
            &cfg,
            &bot.place.dir,
            None,
            &continuity,
            voice,
            Some(callbacks),
        );
        Ok(Self {
            driver,
            controls,
            gateway,
            sequence: 1,
            cfg,
            _leases: leases,
            bot,
        })
    }

    fn dispatch(&mut self, id: u64, verb: &str, args: Value) {
        let mut event = schema::tests::frame(id, verb, args);
        self.sequence += 1;
        event["s"] = json!(self.sequence);
        event["d"]["data"]["id"] = json!("41");
        event["d"]["application_id"] = json!("122");
        event["d"]["channel_id"] = json!("344");
        event["d"]["channel"]["id"] = json!("344");
        event["d"]["user"]["id"] = json!("233");
        gateway::send(&mut self.gateway, event).unwrap();
    }

    fn command(&mut self, verb: &str, args: Value) -> String {
        let nr = self.bot.remote.lock().unwrap().acknowledgements.len();
        let id = ((spawn::now_ms() - 1_420_070_400_000) << 22) + self.sequence;
        self.dispatch(id, verb, args);
        eventually(|| self.bot.remote.lock().unwrap().acknowledgements.len() > nr);
        self.bot.remote.lock().unwrap().acknowledgements[nr]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn heartbeat(&mut self) {
        gateway::send(&mut self.gateway, json!({"op":1})).unwrap();
        let ack: Value =
            serde_json::from_str(self.gateway.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(ack, json!({"op":1,"d":self.sequence}));
        assert!(!self.driver.disconnected());
    }
}

#[test]
fn independent_reads_and_cancel_cross_a_single_live_gateway() -> io::Result<()> {
    let mut h = Harness::new()?;
    let cold = h.command("status", json!([]));
    assert!(cold.contains("Refreshing") && cold.contains("Connected"));
    let mut inbox = Inbox::open(&h.bot.place.dir, &h.cfg)?;
    inbox.enable_replies("100")?;
    let source = json!({"id":"101","type":0,"author":{"id":"233"},"channel_id":"344","content":"PRIVATE prompt","attachments":[]});
    h.bot.remote.lock().unwrap().source = source.clone();
    inbox.admit(&source)?.unwrap();
    h.controls.ready();
    h.controls.tick(&mut inbox, None, true)?;
    let hold = inbox.late_writer()?;
    let status = h.command("status", json!([]));
    assert!(status.contains("1 waiting") && !status.contains("PRIVATE"));
    let queue = h.command("queue", json!([]));
    assert!(!queue.contains("PRIVATE") && !queue.contains("token"));
    let code = queue.split('`').nth(1).unwrap();
    h.heartbeat();
    drop(hold);
    let args = json!([{"type":3,"name":"code","value":code}]);
    h.bot.remote.lock().unwrap().failed_callback = true;
    h.command("cancel", args.clone());
    eventually(|| h.controls.status()["missed"] == 1);
    h.controls.tick(&mut inbox, None, true)?;
    assert_eq!(inbox.pending_count(), 1);
    let receipt = h.command("cancel", args);
    assert!(receipt.starts_with("Received."));
    eventually(|| {
        h.controls.tick(&mut inbox, None, true).unwrap();
        inbox.pending_count() == 0
    });
    eventually(|| !h.bot.remote.lock().unwrap().notices.is_empty());
    assert_eq!(h.bot.remote.lock().unwrap().notices.len(), 1);
    let mut reopened = Inbox::open(&h.bot.place.dir, &h.cfg)?;
    assert_eq!(reopened.message("101")["state"], "cancelled");
    assert!(reopened.admit(&source)?.is_none());
    assert_eq!(reopened.pending_count(), 0);
    assert!(h.command("queue", json!([])).contains("None"));
    h.heartbeat();
    Ok(())
}

#[test]
fn malformed_and_duplicate_commands_cannot_reserve_work() -> io::Result<()> {
    let mut h = Harness::new()?;
    let id = ((spawn::now_ms() - 1_420_070_400_000) << 22) + 100;
    h.dispatch(id, "status", json!([]));
    h.dispatch(id, "status", json!([]));
    h.dispatch(
        id + 1,
        "spawn",
        json!([{"type":3,"name":"prompt","value":"--help"}]),
    );
    h.heartbeat();
    eventually(|| h.bot.remote.lock().unwrap().acknowledgements.len() == 1);
    assert!(h.bot.remote.lock().unwrap().notices.is_empty());
    assert!(
        !h.bot
            .place
            .dir
            .join("rust-control-launches-v1.json")
            .try_exists()?
    );
    Ok(())
}

#[test]
#[ignore = "set SWARM_TEST_BIN to the candidate binary; loopback Gateway, REST, isolated PTY"]
fn installed_guarded_launch_from_the_gateway_while_the_manager_is_absent() -> io::Result<()> {
    use std::process::{Child, Command, Stdio};
    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut h = Harness::new()?;
    let root = h.bot.place.dir.clone();
    runtime::write_atomic(&root.join("agy"), |file| {
        file.write_all(
            br#"#!/bin/sh
if [ "$1" = --version ]; then echo 1.1.0; exit 0; fi
test "$1" = --prompt-interactive && test "$#" = 2 || exit 1
test -z "$DISCORD_TOKEN$SWARM_SPEECH_KEY" || exit 2
printf "%s" "$2" >> "$HOME/observed"
sleep 1
"#,
        )
    })?;
    fs::set_permissions(root.join("agy"), fs::Permissions::from_mode(0o700))?;
    let _daemon = Daemon(
        Command::new(std::env::var_os("SWARM_TEST_BIN").unwrap())
            .arg("daemon")
            .env_clear()
            .env("HOME", &root)
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("SWARM_DAEMON_STATE", &root)
            .env("SWARM_DAEMON_SOCK", root.join("daemon.sock"))
            .env("DISCORD_TOKEN", "synthetic-bot")
            .env("SWARM_SPEECH_KEY", "synthetic-key")
            .stdin(Stdio::null())
            .spawn()?,
    );
    let connect = || crate::discord::controls::launch::connect(&h.bot.place, &h.cfg, false);
    eventually(|| connect().is_ok());
    let mut client = connect()?;
    let mut inbox = Inbox::open(&root, &h.cfg)?;
    inbox.enable_replies("100")?;
    h.controls.ready();
    h.controls.tick(&mut inbox, None, true)?;
    let writer = inbox.late_writer()?;
    let prompt = "one request $(touch should_not_exist) 東京";
    let args =
        json!([{"type":3,"name":"cli","value":"agy"},{"type":3,"name":"prompt","value":prompt}]);
    let id = ((spawn::now_ms() - 1_420_070_400_000) << 22) + 123;
    h.dispatch(id, "spawn", args.clone());
    h.dispatch(id, "spawn", args);
    h.heartbeat();
    eventually(|| !h.bot.remote.lock().unwrap().notices.is_empty());
    assert_eq!(h.bot.remote.lock().unwrap().acknowledgements.len(), 1);
    let notice = h.bot.remote.lock().unwrap().notices[0].clone();
    assert!(
        field(&notice, "content").contains("agy started"),
        "{notice}"
    );
    eventually(|| root.join("observed").is_file());
    assert_eq!(fs::read_to_string(root.join("observed"))?, prompt);
    assert!(!root.join("should_not_exist").exists());
    let sessions = client.sessions()?;
    assert_eq!(sessions.len(), 1);
    let local = field(&sessions[0], "id").split_once('/').unwrap().1;
    assert!(h.command("status", json!([])).contains(&local[..8]));
    assert!(!fs::read_to_string(root.join("rust-control-launches-v1.json"))?.contains(prompt));
    drop(writer);
    eventually(|| root.join("rust-v1").join(local).join("exit.json").is_file());
    Ok(())
}

#[test]
fn permit_is_single_use_and_lost_on_disconnect() -> io::Result<()> {
    use crate::{discord::authorize_control_start, ipc::guarded::Guard};
    let mut h = Harness::new()?;
    let dir = &h.bot.place.dir;
    let mut guard = Guard::fixture("agy", None);
    guard.generation = h.controls.endpoint.state.registration.generation.clone();
    let hash = "a".repeat(64);
    let authorize = |hash: &str| authorize_control_start(dir, &guard, hash);
    let peer = crate::discord::connect_available(&dir.join("bridge.sock"))?;
    let state = h.controls.endpoint.state.clone();
    let issue = || state.permit.issue(1, &guard, &hash, &peer);
    assert!(authorize(&hash).is_err());
    issue()?;
    assert!(authorize(&"b".repeat(64)).is_err());
    authorize(&hash)?;
    assert!(authorize(&hash).is_err());
    issue()?;
    h.controls.disconnect();
    assert!(authorize(&hash).is_err());
    let _new = h.controls.connect(true)?;
    assert!(authorize(&hash).is_err());
    state.permit.clear();
    Ok(())
}

#[test]
fn changed_remote_version_blocks_a_confirmed_action_and_revokes_presentation() -> io::Result<()> {
    let mut h = Harness::new()?;
    let mut inbox = Inbox::open(&h.bot.place.dir, &h.cfg)?;
    inbox.enable_replies("100")?;
    let source = json!({"id":"101","type":0,"author":{"id":"233"},"channel_id":"344","content":"private","attachments":[]});
    h.bot.remote.lock().unwrap().source = source.clone();
    inbox.admit(&source)?.unwrap();
    h.controls.ready();
    h.controls.tick(&mut inbox, None, false)?;
    let code = h
        .command("queue", json!([]))
        .split('`')
        .nth(1)
        .unwrap()
        .to_owned();
    h.bot.remote.lock().unwrap().command["version"] = json!("999");
    assert!(
        h.command("cancel", json!([{"type":3,"name":"code","value":code}]))
            .starts_with("Received.")
    );
    eventually(|| {
        h.controls.tick(&mut inbox, None, false).unwrap();
        h.controls.status()["active"] == false
    });
    assert_eq!(inbox.pending_count(), 1);
    assert_eq!(
        presentation_generation(&h.bot.place.dir, &h.cfg)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(h.command("status", json!([])).contains("paused"));
    h.heartbeat();
    Ok(())
}

#[test]
fn a_plain_dm_enrollment_sends_one_quiet_hint_on_an_unverifiable_reply() -> io::Result<()> {
    let bot = Bot::new();
    let cfg = bot.place.load()?;
    let _leases = bot.place.claim(&cfg)?;
    let api = Discord::connect(&cfg)?;
    let mut inbox = Inbox::open(&bot.place.dir, &cfg)?;
    inbox.enable_replies("100")?;
    let source = json!({"type":19,"id":"105","channel_id":"344","author":{"id":"233"},
        "message_reference":{"message_id":"101","channel_id":"344"},"content":"private fallback","attachments":[]});
    for _ in 0..2 {
        assert!(inbox.admit_personal(&source, |_| Ok(None))?.is_none());
        crate::discord::service::text_reply_notice(&bot.place, &cfg, &api, &mut inbox)?;
    }
    let remote = bot.remote.lock().unwrap();
    assert_eq!(remote.notices.len(), 1);
    assert_eq!(
        remote.notices[0]["content"],
        crate::discord::controls::REPLY_GUIDANCE
    );
    assert_eq!(inbox.pending_count(), 0);
    Ok(())
}

#[test]
fn late_epoch_updates_cannot_reopen_or_revoke_a_new_connection() -> io::Result<()> {
    let mut h = Harness::new()?;
    h.controls.ready();
    let state = h.controls.endpoint.state.clone();
    let first = h.controls.epoch;
    let (release, wait) = std::sync::mpsc::channel();
    let past = state.clone();
    let delayed = thread::spawn(move || {
        wait.recv().unwrap();
        past.restore(first);
        past.gateway
            .repaired
            .fetch_max(first, std::sync::atomic::Ordering::Release);
        past.unverified(first);
    });
    h.controls.disconnect();
    assert!(!state.gateway.ready());
    let _next = h.controls.connect(false)?;
    release.send(()).unwrap();
    delayed.join().unwrap();
    assert!(!state.gateway.ready());
    state.restore(h.controls.epoch);
    assert!(
        !state.gateway.ready(),
        "old history repair must not make the new session ready"
    );
    h.controls.ready();
    assert!(state.gateway.ready());
    state.unverified(first);
    h.controls.endpoint.disconnected(first);
    assert!(state.gateway.ready());
    assert_eq!(state.voice.epoch(), h.controls.epoch);
    Ok(())
}
