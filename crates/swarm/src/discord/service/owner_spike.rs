//! Test-only owner DM experiment. Loopback peers, simulated roster and inert launch handoff.
use super::*;
use crate::discord::{
    call_runtime::{Driver, Ingress},
    receipt::hash,
};
use crate::supervisor::runtime;
use std::net::{TcpListener, TcpStream};
use std::sync::{atomic::Ordering, mpsc};
use std::thread;
use tungstenite::{WebSocket, stream::MaybeTlsStream};

const EPOCH: u64 = 1_420_070_400_000;
const NOW: u64 = 1_800_000_000_000;

struct Fixture {
    dir: PathBuf,
    cfg: Config,
    inbox: Inbox,
}

impl Fixture {
    fn new() -> Self {
        let dir = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(json!({"version":1,"mode":"personal","enabled":true,
            "name":"fixture","manager_cli":"codex","installation_id":"PRIVATE",
            "application_id":"200","owner_id":"300","dm_channel_id":"400",
            "daemon_socket":dir.join("PRIVATE"),"token_file":dir.join("unused"),"work_dir":dir}));
        cfg.validate().unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("1000").unwrap();
        Self { dir, cfg, inbox }
    }

    fn gateway(&self) -> (WebSocket<TcpStream>, gateway::Connection, gateway::Cursor) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = thread::spawn(move || {
            let tcp = listener.accept().unwrap().0;
            tcp.set_read_timeout(Some(STOP_WAIT)).unwrap();
            tcp.set_nodelay(true).unwrap();
            let mut ws = tungstenite::accept(tcp).unwrap();
            gateway::send(&mut ws, json!({"op":10,"d":{"heartbeat_interval":45000}})).unwrap();
            let identify: Value =
                serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(identify["op"], 2);
            assert_eq!(identify["d"]["intents"], 1 << 12);
            gateway::send(
                &mut ws,
                json!({"op":0,"s":1,"t":"READY","d":{
                "application":{"id":"200"},"user":{"id":"200","bot":true}}}),
            )
            .unwrap();
            ws
        });
        let tcp = TcpStream::connect(address).unwrap();
        tcp.set_read_timeout(Some(STOP_WAIT)).unwrap();
        let (mut ws, _) =
            tungstenite::client(format!("ws://{address}"), MaybeTlsStream::Plain(tcp)).unwrap();
        let cursor = gateway::ready(&mut ws, &self.cfg, "fixture").unwrap();
        (peer.join().unwrap(), ws, cursor)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

fn dm() -> Value {
    json!({"id":"1001","channel_id":"400","author":{"id":"300"},"type":0,
        "content":"PRIVATE prompt @everyone","attachments":[]})
}

fn command(s: u64, name: &str) -> Value {
    json!({"op":0,"s":s,"t":"INTERACTION_CREATE","d":{
        "id":(((NOW-EPOCH)<<22)+s).to_string(),"application_id":"200","type":2,
        "channel_id":"400","channel":{"id":"400","type":1},"context":1,"user":{"id":"300"},
        "authorizing_integration_owners":{"0":"0"},"token":"PRIVATE_fixture",
        "data":{"id":"500","name":"swarm","type":1,"options":[{"type":1,"name":name}]}
    }})
}

#[test]
fn baseline_driver_skips_controls_and_checkpoints_ordinary_replies_without_admission() {
    let mut f = Fixture::new();
    let (mut peer, ws, cursor) = f.gateway();
    let driver = Driver::start(ws, cursor, &f.cfg, &f.dir, None, &Default::default());
    let mut reply = dm();
    reply["type"] = json!(19);
    reply["message_reference"] = json!({"type":0,"channel_id":"400","message_id":"1000"});
    gateway::send(&mut peer, command(2, "status")).unwrap();
    gateway::send(
        &mut peer,
        json!({"op":0,"s":3,"t":"MESSAGE_CREATE","d":reply}),
    )
    .unwrap();
    let Ok(Ok(Ingress::Discord(event))) = driver.inbound.recv_timeout(STOP_WAIT) else {
        panic!("missing ordinary reply");
    };
    assert_eq!(driver.sequence.load(Ordering::Acquire), 3);
    assert_eq!(event["t"], "MESSAGE_CREATE");
    ingest(&f.cfg, &mut f.inbox, &event, |_| Ok(Some(reply.clone()))).unwrap();
    assert_eq!(f.inbox.cursor(), Some("1001"));
    assert!(f.inbox.message("1001").is_null());
    repair(&mut f.inbox, |_| Ok(vec![reply.clone()])).unwrap();
    assert_eq!(f.inbox.pending_count(), 0);
    assert!(crate::discord::received_files::visible(&reply).is_err());
    let mut ordinary = dm();
    ordinary["id"] = json!("1002");
    ingest(
        &f.cfg,
        &mut f.inbox,
        &json!({"t":"MESSAGE_CREATE","d":ordinary}),
        |_| Ok(Some(ordinary.clone())),
    )
    .unwrap();
    assert_eq!(f.inbox.pending_count(), 1);
    drop(peer);
}

fn identity(cfg: &Config) -> Value {
    json!([
        cfg.0["installation_id"],
        cfg.0["application_id"],
        cfg.0["owner_id"],
        cfg.0["dm_channel_id"],
        cfg.0["daemon_socket"]
    ])
}

// The sole receipt owner recomputes the ticket before rejecting just that revision.
fn cancellable(cfg: &Config, inbox: &Inbox) -> Option<(String, Value, String)> {
    inbox.ensure_healthy().ok()?;
    let row = inbox.next_prepared()?;
    let id = row["route"]["message_id"].as_str()?;
    let scope = &inbox.late_data()["identity"];
    if !cfg.enabled()
        || cfg.text("mode") != "personal"
        || *scope != identity(cfg)
        || !snowflake(id)
        || inbox.message(id) != &row
        || row["authority"] != "owner_direct"
        || row["author"]["id"] != scope[2]
        || row["route"]["channel_id"] != scope[3]
        || row["route"]["guild_id"] != ""
        || !row["voice_origin"].is_null()
        || !row["native_input_id"].is_null()
        || !row["worker_operation"].is_null()
        || !row["revision"].is_string()
        || !inbox.matches_owner_admission(id, &row["revision"], "prepared")
    {
        return None;
    }
    let ticket = hash(&json!([
        "cancel",
        scope,
        row["operation_id"],
        id,
        row["revision"]
    ]))
    .ok()?;
    Some((id.to_string(), row["revision"].clone(), ticket))
}

fn cancel(cfg: &Config, inbox: &mut Inbox, ticket: &str) -> io::Result<()> {
    let (id, revision, _) = cancellable(cfg, inbox)
        .filter(|(_, _, key)| key == ticket)
        .ok_or_else(|| invalid("No matching prepared message"))?;
    inbox.reject_manager_input(&id, &revision, "owner_cancelled")
}

struct Snapshot {
    scope: Value,
    at: u64,
    route: Value,
    ticket: Option<String>,
    agents: String,
    pending: String,
}

impl Snapshot {
    // One synthetic, owner-scoped supervisor observation. No roster refresh from the callback.
    fn capture(f: &Fixture, worker: &Value, requests: &Value) -> Self {
        let mut projected = json!({});
        routes::View::from(true).project(&f.cfg, &f.inbox, &mut projected);
        let route = projected["connector"]["routes"][0].take();
        let mut agents = format!(
            "Dispatcher {}. ",
            route["provider"].as_str().unwrap_or("unknown")
        );
        let mut pending = "Native requests unknown.".to_string();
        if worker["agent"] == "opencode" && worker["status"]["Process"] == "running" {
            agents.push_str("One OpenCode worker running.");
            if worker["id"].is_string()
                && requests["session"] == worker["id"]
                && let Some(rows) = requests["requests"].as_array()
            {
                pending = format!("{} OpenCode requests. Other providers unknown.", rows.len());
            }
        } else {
            agents.push_str("Worker roster unknown.");
        }
        Self {
            at: NOW,
            scope: f.inbox.late_data()["identity"].clone(),
            route,
            ticket: cancellable(&f.cfg, &f.inbox).map(|(_, _, key)| key),
            agents,
            pending,
        }
    }

    fn read(&self, verb: &str) -> Option<String> {
        let r = &self.route;
        Some(match verb {
            "status" => format!(
                "Dispatcher {}. {} unconfirmed publications.",
                r["state"].as_str()?,
                r["held_publications"].as_u64()?
            ),
            "agents" => self.agents.clone(),
            "queue" => format!(
                "{} prepared, {} sending. {}",
                r["prepared_admissions"].as_u64()?,
                r["sending_admissions"].as_u64()?,
                self.ticket.as_deref().unwrap_or("No cancel ticket.")
            ),
            "pending" => self.pending.clone(),
            "recover" => r["next_action"]
                .as_str()
                .unwrap_or("No recovery action indicated.")
                .into(),
            _ => return None,
        })
    }
}

#[derive(Debug, PartialEq)]
enum Handoff {
    Cancel(String),
    Launch(u64, String),
}

#[derive(Default)]
struct Controls {
    seen: std::collections::HashSet<u64>,
}

impl Controls {
    // Run on a separate callback worker. An initial defer does not mean the operation ran.
    fn handle(
        &mut self,
        cfg: &Config,
        event: &Value,
        snapshot: &Snapshot,
        now: u64,
        post: impl FnOnce(&str, &Value) -> bool,
    ) -> Option<Handoff> {
        let d = &event["d"];
        let app = &d["data"];
        let user = &d["user"];
        let owner = cfg.text("owner_id");
        let installs = d["authorizing_integration_owners"].as_object()?;
        let id = d["id"]
            .as_str()
            .filter(|id| snowflake(id))?
            .parse::<u64>()
            .ok()?;
        let token = d["token"].as_str()?;
        let created = |id: u64| EPOCH + (id >> 22);
        let [sub] = app["options"].as_array()?.as_slice() else {
            return None;
        };
        if !cfg.enabled()
            || cfg.text("mode") != "personal"
            || snapshot.scope != identity(cfg)
            || event["op"] != 0
            || event["t"] != "INTERACTION_CREATE"
            || d["type"] != 2
            || d["application_id"] != cfg.text("application_id")
            || d["context"] != 1
            || d["channel_id"] != cfg.text("dm_channel_id")
            || d["channel"]["id"] != d["channel_id"]
            || d["channel"]["type"] != 1
            || !d["guild_id"].is_null()
            || !d["channel"]["guild_id"].is_null()
            || !app["guild_id"].is_null()
            || !d["member"].is_null()
            || user["id"] != owner
            || ["bot", "system"]
                .iter()
                .any(|k| user.get(*k).is_some_and(|v| v != false))
            || installs.is_empty()
            || !installs
                .iter()
                .all(|(k, v)| k == "0" && v == "0" || k == "1" && v == owner)
            || app["type"] != 1
            || app["name"] != "swarm"
            || app["id"] != "500"
            || sub["type"] != 1
            || !(1..=256).contains(&token.len())
            || matches!(token, "." | "..")
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || now.checked_sub(created(id))? >= 3000
        {
            return None;
        }
        let verb = sub["name"].as_str()?;
        let option = |name: &str| {
            let [arg] = sub["options"].as_array()?.as_slice() else {
                return None;
            };
            (arg["name"] == name && arg["type"] == 3)
                .then(|| arg["value"].as_str())
                .flatten()
        };
        let mut job = None;
        let text = if now.checked_sub(snapshot.at)? > 1000 {
            "Snapshot stale. Check Swarm locally.".into()
        } else if verb == "cancel" && option("ticket") == Some(snapshot.ticket.as_deref()?) {
            job = Some(Handoff::Cancel(snapshot.ticket.clone()?));
            String::new()
        } else if verb == "launch" {
            let provider = option("provider").filter(|p| matches!(*p, "codex" | "claude"))?;
            job = Some(Handoff::Launch(id, provider.into()));
            String::new()
        } else if sub["options"].is_null() {
            snapshot.read(verb)?
        } else {
            return None;
        };
        self.seen
            .retain(|old| now.saturating_sub(created(*old)) < 3000);
        if self.seen.len() >= 128 || !self.seen.insert(id) {
            return None;
        }
        let body = if job.is_some() {
            json!({"type":5,"data":{"flags":64}})
        } else {
            json!({"type":4,"data":{"flags":64,"allowed_mentions":{"parse":[]},"content":text}})
        };
        if post(
            &format!("/api/v10/interactions/{id}/{token}/callback"),
            &body,
        ) {
            job
        } else {
            None
        }
    }
}

fn with_option(mut event: Value, key: &str, value: &str) -> Value {
    event["d"]["data"]["options"][0]["options"] = json!([{"type":3,"name":key,"value":value}]);
    event
}

fn callback(path: &str, body: &Value) -> bool {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}{path}", listener.local_addr().unwrap());
    let peer = thread::spawn(move || {
        let stream = listener.accept().unwrap().0;
        stream.set_read_timeout(Some(STOP_WAIT)).unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(
            line.starts_with("POST /api/v10/interactions/")
                && line.ends_with("/PRIVATE_fixture/callback HTTP/1.1\r\n")
        );
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            let (header, value) = line.split_once(':').unwrap();
            assert!(!header.eq_ignore_ascii_case("authorization"));
            if header.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        assert!((1..=2000).contains(&length));
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        let sent: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(sent["data"]["flags"], 64);
        if sent["type"] == 4 {
            assert_eq!(sent["data"]["allowed_mentions"], json!({"parse":[]}));
        }
        assert!(
            !["PRIVATE", "@everyone", "/Users/"]
                .iter()
                .any(|s| sent.to_string().contains(s))
        );
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
            .unwrap();
        sent
    });
    let ack = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(STOP_WAIT))
        .build()
        .new_agent()
        .post(url)
        .send_json(body);
    assert_eq!(peer.join().unwrap(), *body);
    ack.is_ok_and(|r| r.status() == 204)
}

#[test]
fn stalled_dispatcher_does_not_block_private_callbacks_or_a_deferred_handoff() {
    let mut f = Fixture::new();
    f.inbox.admit(&dm()).unwrap().unwrap();
    f.inbox.set_manager(json!({"generation":2,"launch_operation":"PRIVATE",
        "launch":{"agent":"codex","manager":{"conversation_id":"PRIVATE"}},
        "resume_request":{"binding":{"conversation_id":"PRIVATE","session":"ep/PRIVATE","session_instance":"PRIVATE"}},
        "session":"ep/PRIVATE-next","pending_manager_session":"ep/PRIVATE-next","pending_manager_instance":"PRIVATE",
        "activation_hold":{"cause":"direct_input","source_id":"1001"}})).unwrap();
    let native = native_manager_status(&f.inbox).unwrap();
    assert_eq!(native["native"]["state"], "parked");
    assert!(native["native"]["pending_manager_session"].is_string());
    assert!(native["native"]["pending_manager_instance"].is_null());
    let snapshot = Snapshot::capture(
        &f,
        &json!({"id":"PRIVATE","agent":"opencode","status":{"Process":"running"}}),
        &json!({"session":"PRIVATE","requests":[{"kind":"permission","summary":"PRIVATE @everyone"}]}),
    );
    assert_eq!(snapshot.route["state"], "intervention");
    let (mut peer, mut ws, mut cursor) = f.gateway();
    let before = f.inbox.late_data().clone();
    let (release, wait) = mpsc::channel();
    let (out, stub) = mpsc::sync_channel(2);
    let (queue, events) = mpsc::sync_channel::<(Instant, Value)>(8);
    let (started, first) = mpsc::sync_channel(1);
    let (resume, heartbeat) = mpsc::sync_channel(1);
    let lease = f.inbox.late_writer().unwrap();
    let ticket = snapshot.ticket.clone().unwrap();
    let cfg = &f.cfg;
    thread::scope(|scope| {
        let inbox = &mut f.inbox;
        let blocked = scope.spawn(move || {
            wait.recv_timeout(Duration::from_secs(15)).unwrap();
            drop(lease);
            assert_eq!(inbox.pending_counts(), (1, 0));
        });
        let callbacks = scope.spawn(move || {
            let mut controls = Controls::default();
            let mut timings = Vec::new();
            for (start, frame) in events {
                let verb = frame["d"]["data"]["options"][0]["name"].as_str().unwrap();
                let expected = match verb {
                    "status" => "intervention",
                    "agents" => "OpenCode worker",
                    "queue" => "1 prepared, 0 sending",
                    "pending" => "1 OpenCode",
                    "recover" => "local manager draft",
                    "launch" | "cancel" => "",
                    _ => unreachable!(),
                };
                let job = controls.handle(cfg, &frame, &snapshot, NOW, |path, body| {
                    if verb == "status" {
                        started.send(()).unwrap();
                        heartbeat.recv_timeout(STOP_WAIT).unwrap();
                    }
                    if expected.is_empty() {
                        assert_eq!(*body, json!({"type":5,"data":{"flags":64}}));
                    } else {
                        assert_eq!(body["type"], 4);
                        assert!(body["data"]["content"].as_str().unwrap().contains(expected));
                    }
                    assert!(callback(path, body));
                    timings.push((verb.to_owned(), start.elapsed().as_micros()));
                    true
                });
                if let Some(job) = job {
                    out.try_send(job).unwrap();
                }
            }
            timings
        });
        for frame in [
            command(2, "status"),
            command(3, "agents"),
            command(4, "queue"),
            command(5, "pending"),
            command(6, "recover"),
            with_option(command(7, "launch"), "provider", "codex"),
            with_option(command(8, "cancel"), "ticket", &ticket),
        ] {
            let start = Instant::now();
            gateway::send(&mut peer, frame).unwrap();
            let event = cursor.event(&mut ws).unwrap().unwrap();
            queue.try_send((start, event)).unwrap();
        }
        drop(queue);
        first.recv_timeout(STOP_WAIT).unwrap();
        gateway::send(&mut peer, json!({"op":1})).unwrap();
        assert!(cursor.event(&mut ws).unwrap().is_none());
        let beat: Value = serde_json::from_str(peer.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(beat, json!({"op":1,"d":8}));
        resume.send(()).unwrap();
        let timings = callbacks.join().unwrap();
        eprintln!("Owner Gateway send to HTTP 204 in microseconds {timings:?}");
        assert_eq!(timings.len(), 7);
        assert!(timings.iter().all(|(_, us)| *us < 3_000_000));
        assert!(!blocked.is_finished());
        assert_eq!(
            stub.try_recv().unwrap(),
            Handoff::Launch(((NOW - EPOCH) << 22) + 7, "codex".into())
        );
        assert_eq!(stub.try_recv().unwrap(), Handoff::Cancel(ticket));
        assert!(stub.try_recv().is_err());
        release.send(()).unwrap();
    });
    assert_eq!(*f.inbox.late_data(), before);
    assert_eq!(cursor.sequence(), 8);
    assert_eq!(f.inbox.cursor(), Some("1000"));
}

#[test]
fn wrong_scope_stale_events_and_ambiguous_callbacks_cannot_trigger_a_handoff() {
    let f = Fixture::new();
    let snapshot = Snapshot::capture(&f, &Value::Null, &Value::Null);
    let valid = with_option(command(2, "launch"), "provider", "claude");
    let denied = |cfg: &Config, frame: &Value| {
        let post = |_: &str, _: &Value| panic!("callback to rejected interaction");
        assert_eq!(
            Controls::default().handle(cfg, frame, &snapshot, NOW, post),
            None
        );
    };
    for (path, value) in [
        ("/application_id", json!("201")),
        ("/channel_id", json!("401")),
        ("/channel/id", json!("401")),
        ("/channel/type", json!(3)),
        ("/context", json!(0)),
        ("/context", json!(2)),
        ("/user/id", json!("301")),
        ("/data/id", json!("501")),
        ("/data/type", json!(2)),
        ("/type", json!(3)),
        ("/token", json!("../PRIVATE")),
        ("/token", json!("..")),
        ("/authorizing_integration_owners", json!({"1":"301"})),
        ("/authorizing_integration_owners", json!({"0":"500"})),
        ("/authorizing_integration_owners", json!({})),
        ("/data/options/0/options/0/value", json!("codex --exec")),
        ("/id", json!(((NOW - EPOCH + 1) << 22).to_string())),
        ("/id", json!(((NOW - EPOCH - 3000) << 22).to_string())),
    ] {
        let mut forged = valid.clone();
        *forged["d"].pointer_mut(path).unwrap() = value;
        denied(&f.cfg, &forged);
    }
    for (field, value) in [
        ("guild_id", json!("600")),
        ("member", json!({"user":{"id":"300"}})),
        ("user", json!({"id":"300","bot":true})),
    ] {
        let mut forged = valid.clone();
        forged["d"][field] = value;
        denied(&f.cfg, &forged);
    }
    for (field, value) in [
        ("enabled", json!(false)),
        ("mode", json!("teammate")),
        ("installation_id", json!("other")),
    ] {
        let mut other = f.cfg.clone();
        other.0[field] = value;
        denied(&other, &valid);
    }
    let mut controls = Controls::default();
    let mut stale = Value::Null;
    let job = controls.handle(
        &f.cfg,
        &command(3, "pending"),
        &snapshot,
        NOW + 1001,
        |_, body| {
            stale = body.clone();
            true
        },
    );
    assert_eq!(job, None);
    assert!(stale["data"]["content"].as_str().unwrap().contains("stale"));
    let mut attempts = 0;
    for _ in 0..2 {
        let job = controls.handle(&f.cfg, &valid, &snapshot, NOW, |_, _| {
            attempts += 1;
            false
        });
        assert_eq!(job, None);
    }
    assert_eq!(attempts, 1);
    let mut authorized = with_option(command(4, "launch"), "provider", "claude");
    authorized["d"]["authorizing_integration_owners"] = json!({"1":"300"});
    assert!(matches!(
        controls.handle(&f.cfg, &authorized, &snapshot, NOW, |_, _| true),
        Some(Handoff::Launch(_, _))
    ));
    authorized["s"] = json!(5);
    assert!(
        controls
            .handle(&f.cfg, &authorized, &snapshot, NOW, |_, _| panic!("replay"))
            .is_none()
    );
}

#[test]
fn cancellation_rechecks_scope_and_revision_and_survives_restart() {
    let mut f = Fixture::new();
    let mut source = dm();
    f.inbox.admit(&source).unwrap().unwrap();
    let snapshot = Snapshot::capture(&f, &Value::Null, &Value::Null);
    let ticket = snapshot.ticket.as_ref().unwrap();
    let event = with_option(command(2, "cancel"), "ticket", ticket);
    let job =
        Controls::default().handle(&f.cfg, &event, &snapshot, NOW, |_, body| body["type"] == 5);
    let Some(Handoff::Cancel(key)) = job else {
        panic!("missing defer")
    };
    let mut changed = f.cfg.clone();
    changed.0["installation_id"] = json!("other");
    assert!(cancel(&changed, &mut f.inbox, &key).is_err());
    source["content"] = json!("edited");
    source["edited_timestamp"] = json!("2026-12-19T14:00:00Z");
    let row = f.inbox.admit(&source).unwrap().unwrap();
    assert!(cancel(&f.cfg, &mut f.inbox, &key).is_err());
    assert_eq!(*f.inbox.message("1001"), row);
    let (_, _, new_key) = cancellable(&f.cfg, &f.inbox).unwrap();
    cancel(&f.cfg, &mut f.inbox, &new_key).unwrap();
    assert!(cancel(&f.cfg, &mut f.inbox, &new_key).is_err());
    f.inbox = Inbox::open(&f.dir, &f.cfg).unwrap();
    assert!(f.inbox.admit(&source).unwrap().is_none());
    assert_eq!(f.inbox.message("1001")["error"], "owner_cancelled");
    assert_eq!(f.inbox.pending_count(), 0);
}

#[test]
fn cancellation_loses_to_claim_and_never_overwrites_disk() {
    let mut f = Fixture::new();
    f.inbox.admit(&dm()).unwrap().unwrap();
    let (_, revision, ticket) = cancellable(&f.cfg, &f.inbox).unwrap();
    let mut stale = Inbox::open(&f.dir, &f.cfg).unwrap();
    let mut manager = json!({"input":{"source_id":"1001","composer":{"manager_admission":{"nonce":"a".repeat(64)}}}});
    f.inbox
        .cutover("1001", revision.as_str().unwrap(), manager.clone())
        .unwrap();
    assert!(cancel(&f.cfg, &mut f.inbox, &ticket).is_err());
    assert!(cancel(&f.cfg, &mut stale, &ticket).is_err());
    assert!(stale.ensure_healthy().is_err());
    f.inbox = Inbox::open(&f.dir, &f.cfg).unwrap();
    assert_eq!(f.inbox.pending_counts(), (0, 1));
    manager["input"]["turn_id"] = json!("confirmed");
    f.inbox.settled_input("1001", manager).unwrap();
    assert!(cancel(&f.cfg, &mut f.inbox, &ticket).is_err());
    assert_eq!(f.inbox.message("1001")["state"], "accepted");
}
