//! One personal Gateway epoch. Only the reader fences hangups. HTTP workers never run an effect.
use super::schema::{self, Command, Event};
use crate::discord::{
    config::{Config, invalid, snowflake},
    rest::Discord,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Capture a reserved slot. Dropping the closure releases it. Calling it only queues the work.
pub(in crate::discord) type Reservation = Box<dyn FnOnce(Event) + Send>;

pub(in crate::discord) trait Handler: Send + Sync + 'static {
    // Reader methods may never wait for a lock, disk or transport.
    fn current(&self, epoch: u64, generation: &str) -> bool;
    fn hangup(&self, event: &Event) -> bool;
    fn disconnected(&self, _epoch: u64) {}
    // Bounded, redacted in-memory responses only. reserve must check the current action or card.
    fn read(&self, event: &Event) -> String;
    fn reserve(&self, event: &Event) -> Result<Reservation, &'static str>;
}

const ID_LIMIT: usize = 2048;
const RETENTION: Duration = Duration::from_secs(30);
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

impl Command {
    fn is_read(&self) -> bool {
        matches!(
            self,
            Self::Status
                | Self::Agents { .. }
                | Self::Queue { .. }
                | Self::Pending { .. }
                | Self::Recover
        )
    }
}

struct Delivery {
    event: Event,
    token: String,
    deadline: Instant,
    uncertain_clock: bool,
    revoked: bool,
}

struct Workers {
    handler: Arc<dyn Handler>,
    api: Discord,
    stopped: AtomicBool,
    missed: AtomicU64,
}

impl Workers {
    fn current(&self, event: &Event) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && self.handler.current(event.epoch, &event.generation)
    }

    fn reply(&self, job: Delivery) -> bool {
        let Delivery {
            event,
            token,
            deadline,
            uncertain_clock,
            revoked,
        } = job;
        let live = || self.current(&event) && Instant::now() < deadline;
        if !live() {
            return false;
        }
        let mut reservation = None;
        let text = match event.command {
            ref command if command.is_read() => {
                let answer = self.handler.read(&event);
                if uncertain_clock {
                    format!("Clock uncertain. {answer}")
                } else {
                    answer
                }
            }
            Command::Hangup if revoked => "Voice stopped. Check /swarm status.".into(),
            Command::Hangup => "No matching call stopped. Check /swarm status.".into(),
            _ if uncertain_clock => {
                "Clock uncertain. Check the time on the Swarm host and try again.".into()
            }
            _ => match self.handler.reserve(&event) {
                Ok(slot) => {
                    reservation = Some(slot);
                    "Received. Check /swarm status for confirmation.".into()
                }
                Err(reason) => reason.into(),
            },
        };
        if !live()
            || !self
                .api
                .interaction_callback(event.id, token, &text, deadline)
            || !live()
        {
            return false;
        }
        if let Some(handoff) = reservation {
            handoff(event);
        }
        true
    }
}

struct Lanes {
    reads: mpsc::SyncSender<Delivery>,
    actions: mpsc::SyncSender<Delivery>,
    hangups: mpsc::SyncSender<Delivery>,
}

pub(in crate::discord) struct Callbacks {
    cfg: Config,
    command_id: String,
    generation: String,
    epoch: u64,
    seen: Mutex<HashMap<u64, Instant>>,
    lanes: Option<Lanes>,
    workers: Arc<Workers>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Callbacks {
    pub(in crate::discord) fn start(
        cfg: &Config,
        api: Discord,
        command_id: &str,
        generation: &str,
        epoch: u64,
        handler: Arc<dyn Handler>,
    ) -> io::Result<Self> {
        if !cfg.enabled()
            || cfg.text("mode") != "personal"
            || !snowflake(command_id)
            || generation.is_empty()
            || generation.len() > 128
            || generation.chars().any(char::is_control)
            || !["application_id", "owner_id", "dm_channel_id"]
                .iter()
                .all(|k| snowflake(cfg.text(k)))
            || cfg.text("owner_id") == cfg.text("application_id")
        {
            return Err(invalid("invalid Discord controls identity"));
        }
        let (reads, read_rx) = mpsc::sync_channel(32);
        let (actions, action_rx) = mpsc::sync_channel(16);
        let (hangups, hangup_rx) = mpsc::sync_channel(4);
        let mut callbacks = Self {
            cfg: cfg.clone(),
            command_id: command_id.into(),
            generation: generation.into(),
            epoch,
            seen: Mutex::new(HashMap::new()),
            lanes: Some(Lanes {
                reads,
                actions,
                hangups,
            }),
            workers: Arc::new(Workers {
                handler,
                api,
                stopped: AtomicBool::new(false),
                missed: AtomicU64::new(0),
            }),
            threads: Vec::new(),
        };
        for (rx, count) in [(read_rx, 2), (action_rx, 2), (hangup_rx, 1)] {
            let rx = Arc::new(Mutex::new(rx));
            for _ in 0..count {
                let rx = rx.clone();
                let workers = callbacks.workers.clone();
                callbacks
                    .threads
                    .push(thread::Builder::new().spawn(move || {
                        while !workers.stopped.load(Ordering::Acquire) {
                            // Release the receiver guard before doing HTTP so peers can drain in parallel.
                            let job = rx.lock().unwrap().recv();
                            let Ok(job) = job else { break };
                            if !workers.reply(job) {
                                workers.missed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    })?);
            }
        }
        Ok(callbacks)
    }

    pub(in crate::discord) fn cancel(&self) {
        if !self.workers.stopped.swap(true, Ordering::AcqRel) {
            self.workers.handler.disconnected(self.epoch);
        }
    }

    /// Unserved callbacks on this Gateway epoch, including saturation and deadline misses.
    pub(in crate::discord) fn missed(&self) -> u64 {
        self.workers.missed.load(Ordering::Relaxed)
    }

    /// Called only by the verified Gateway reader, after sequence validation.
    pub(in crate::discord) fn dispatch(&self, frame: &Value) {
        self.dispatch_at(frame, Instant::now(), SystemTime::now());
    }

    fn dispatch_at(&self, frame: &Value, received: Instant, wall: SystemTime) {
        let Some(event) = schema::parse(
            &self.cfg,
            &self.command_id,
            &self.generation,
            self.epoch,
            frame,
            received,
        ) else {
            return;
        };
        if !self.workers.current(&event) {
            return;
        }
        let record = if let Ok(mut seen) = self.seen.try_lock() {
            if seen
                .get(&event.id)
                .is_some_and(|at| received.saturating_duration_since(*at) < RETENTION)
            {
                return;
            }
            if seen.len() >= ID_LIMIT {
                seen.retain(|_, at| received.saturating_duration_since(*at) < RETENTION);
            }
            if seen.len() < ID_LIMIT {
                seen.insert(event.id, received);
                true
            } else {
                false
            }
        } else {
            false
        };
        // Even a saturated cache, unusable token or stalled callback cannot block a causal stop.
        let revoked =
            matches!(event.command, Command::Hangup) && self.workers.handler.hangup(&event);
        let Some(token) = frame["d"]["token"]
            .as_str()
            .filter(|s| record && (1..=512).contains(&s.len()))
        else {
            self.workers.missed.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let created = UNIX_EPOCH + Duration::from_millis(DISCORD_EPOCH_MS + (event.id >> 22));
        let skew = wall
            .duration_since(created)
            .unwrap_or_else(|e| e.duration());
        let uncertain_clock = skew > Duration::from_secs(2);
        let cap = Duration::from_millis(2500);
        let remaining = match (created + Duration::from_secs(3)).duration_since(wall) {
            Ok(window) => window.min(cap),
            Err(_) if event.command.is_read() => cap,
            Err(_) => {
                self.workers.missed.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let delivery = Delivery {
            event,
            token: token.into(),
            deadline: received + remaining,
            uncertain_clock,
            revoked,
        };
        let lanes = self.lanes.as_ref().unwrap();
        let sender = match delivery.event.command {
            ref command if command.is_read() => &lanes.reads,
            Command::Hangup => &lanes.hangups,
            _ => &lanes.actions,
        };
        if sender.try_send(delivery).is_err() {
            self.workers.missed.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Callbacks {
    fn drop(&mut self) {
        self.cancel();
        self.lanes.take();
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        discord::{
            controls::schema::tests::{cfg, frame},
            gateway,
        },
        supervisor::runtime,
    };
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        os::unix::net::UnixStream,
    };

    const WAIT: Duration = Duration::from_secs(2);

    struct Owner {
        authorized: AtomicBool,
        busy: AtomicBool,
        fence: AtomicU64,
        disconnects: AtomicU64,
        slots: Arc<AtomicU64>,
        effects: mpsc::Sender<Event>,
    }

    struct Permit(Arc<AtomicU64>);
    impl Drop for Permit {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl Handler for Owner {
        fn current(&self, epoch: u64, generation: &str) -> bool {
            self.authorized.load(Ordering::Acquire) && epoch == 4 && generation == "opt-in"
        }
        fn hangup(&self, event: &Event) -> bool {
            self.fence.fetch_max(event.id, Ordering::AcqRel) < event.id
        }
        fn disconnected(&self, epoch: u64) {
            assert_eq!(epoch, 4);
            self.disconnects.fetch_add(1, Ordering::Relaxed);
        }
        fn read(&self, event: &Event) -> String {
            assert!(event.sequence > 0 && event.received_at <= Instant::now());
            "Local observation.".into()
        }
        fn reserve(&self, _: &Event) -> Result<Reservation, &'static str> {
            if self.busy.load(Ordering::Acquire) {
                return Err("Busy. Try again.");
            }
            self.slots.fetch_add(1, Ordering::AcqRel);
            let permit = Permit(self.slots.clone());
            let effects = self.effects.clone();
            Ok(Box::new(move |event| {
                drop(permit);
                effects.send(event).unwrap();
            }))
        }
    }

    struct Fixture {
        callbacks: Callbacks,
        owner: Arc<Owner>,
        effects: mpsc::Receiver<Event>,
        server: TcpListener,
    }

    impl Fixture {
        fn new() -> Self {
            let server = TcpListener::bind("127.0.0.1:0").unwrap();
            server.set_nonblocking(true).unwrap();
            let dir = crate::test_temp::root().join(runtime::random_id().unwrap());
            runtime::private_dir(&dir).unwrap();
            let token = dir.join("test");
            runtime::write_atomic(&token, |f| f.write_all(b"PRIVATE_bot")).unwrap();
            let mut cfg = cfg();
            cfg.0["token_file"] = json!(token);
            let api = Discord::loopback_fixture(&cfg, server.local_addr().unwrap().port()).unwrap();
            std::fs::remove_dir_all(dir).unwrap();
            let (tx, effects) = mpsc::channel();
            let owner = Arc::new(Owner {
                authorized: AtomicBool::new(true),
                busy: AtomicBool::new(false),
                fence: AtomicU64::new(0),
                disconnects: AtomicU64::new(0),
                slots: Arc::default(),
                effects: tx,
            });
            let callbacks = Callbacks::start(&cfg, api, "500", "opt-in", 4, owner.clone()).unwrap();
            Self {
                callbacks,
                owner,
                effects,
                server,
            }
        }

        fn missed(&self) -> u64 {
            self.callbacks.missed()
        }

        fn request(&self, id: u64) -> (TcpStream, String) {
            let end = Instant::now() + WAIT;
            let stream = loop {
                match self.server.accept() {
                    Ok((tcp, _)) => break tcp,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                        thread::sleep(Duration::from_millis(1))
                    }
                    _ => panic!("missing callback"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(WAIT)).unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(
                line,
                format!("POST /api/v10/interactions/{id}/PRIVATE_fixture/callback HTTP/1.1\r\n")
            );
            let mut size = 0;
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (key, value) = line.split_once(':').unwrap();
                assert!(!key.eq_ignore_ascii_case("authorization"));
                if key.eq_ignore_ascii_case("content-length") {
                    size = value.trim().parse().unwrap();
                }
            }
            assert!((1..8192).contains(&size));
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(!body.to_string().contains("PRIVATE"));
            let text = body["data"]["content"].as_str().unwrap().to_owned();
            assert_eq!(
                body,
                json!({"type":4,"data":{"flags":64,"content":text,
                "allowed_mentions":{"parse":[],"replied_user":false}}})
            );
            (reader.into_inner(), text)
        }
    }

    fn respond(mut stream: TcpStream, status: u16) {
        if status != 0 {
            write!(stream,"HTTP/1.1 {status} fixture\r\nContent-Length: 0\r\nLocation: /redirect\r\nRetry-After: 1\r\nConnection: close\r\n\r\n").unwrap();
        }
    }

    fn until(condition: impl Fn() -> bool) {
        let end = Instant::now() + WAIT;
        while !condition() {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn snowflake_id(n: u64) -> u64 {
        ((crate::ipc::spawn::now_ms() - DISCORD_EPOCH_MS) << 22) | n
    }

    fn spawn(id: u64) -> Value {
        frame(
            id,
            "spawn",
            json!([{"type":3,"name":"cli","value":"codex"},
            {"type":3,"name":"prompt","value":"PRIVATE @everyone"}]),
        )
    }

    #[test]
    fn only_a_confirmed_callback_releases_the_reserved_action_once() {
        let f = Fixture::new();
        for (index, status) in [200, 202, 302, 401, 403, 429, 500, 0, 204]
            .into_iter()
            .enumerate()
        {
            let id = snowflake_id(index as u64);
            let mut event = spawn(id);
            f.callbacks.dispatch(&event);
            let (stream, text) = f.request(id);
            assert_eq!(text, "Received. Check /swarm status for confirmation.");
            assert_eq!(f.owner.slots.load(Ordering::Acquire), 1);
            assert!(f.effects.try_recv().is_err());
            respond(stream, status);
            event["s"] = json!(10);
            f.callbacks.dispatch(&event);
            if status == 204 {
                let job = f.effects.recv_timeout(WAIT).unwrap();
                assert_eq!((job.id, job.epoch, job.sequence), (id, 4, 9));
                assert_eq!(job.generation, "opt-in");
                assert!(
                    matches!(job.command,Command::Spawn{prompt,..} if prompt=="PRIVATE @everyone")
                );
            } else {
                until(|| f.missed() == index as u64 + 1);
            }
            assert_eq!(f.owner.slots.load(Ordering::Acquire), 0);
            assert!(f.effects.try_recv().is_err());
        }
        f.owner.busy.store(true, Ordering::Release);
        let id = snowflake_id(10);
        f.callbacks.dispatch(&spawn(id));
        let (stream, text) = f.request(id);
        assert!(text.contains("Busy"));
        assert_eq!(f.owner.slots.load(Ordering::Acquire), 0);
        respond(stream, 204);
    }

    #[test]
    fn clock_uncertainty_expired_budget_and_revocation_do_not_release_work() {
        let f = Fixture::new();
        for (i, verb) in ["status", "spawn", "spawn"].into_iter().enumerate() {
            let id = snowflake_id(i as u64);
            let event = if verb == "status" {
                frame(id, verb, json!([]))
            } else {
                spawn(id)
            };
            let created = UNIX_EPOCH + Duration::from_millis(DISCORD_EPOCH_MS + (id >> 22));
            let clock = if i == 2 {
                created - Duration::from_millis(2001)
            } else {
                created + Duration::from_millis(2001)
            };
            f.callbacks.dispatch_at(&event, Instant::now(), clock);
            let (stream, text) = f.request(id);
            assert!(text.contains("Clock uncertain"));
            assert_eq!(f.owner.slots.load(Ordering::Acquire), 0);
            respond(stream, 204);
        }
        let id = snowflake_id(4);
        let created = UNIX_EPOCH + Duration::from_millis(DISCORD_EPOCH_MS + (id >> 22));
        f.callbacks.dispatch_at(
            &spawn(id),
            Instant::now() - Duration::from_millis(1001),
            created + WAIT,
        );
        until(|| f.missed() == 1);
        let id = snowflake_id(5);
        f.callbacks.dispatch_at(
            &spawn(id),
            Instant::now() - Duration::from_secs(2),
            SystemTime::now(),
        );
        let (stalled, _) = f.request(id);
        until(|| f.missed() == 2);
        drop(stalled);
        let id = snowflake_id(6);
        f.callbacks.dispatch(&spawn(id));
        let (stream, _) = f.request(id);
        f.owner.authorized.store(false, Ordering::Release);
        respond(stream, 204);
        until(|| f.missed() == 3);
        assert_eq!(f.owner.slots.load(Ordering::Acquire), 0);
        assert!(f.effects.try_recv().is_err());
    }

    #[test]
    fn bounded_cache_refuses_overflow_but_cannot_suppress_hangup() {
        let f = Fixture::new();
        let start = Instant::now();
        f.callbacks
            .seen
            .lock()
            .unwrap()
            .extend((1..=ID_LIMIT as u64).map(|id| (id, start)));
        let id = snowflake_id(1);
        f.callbacks.dispatch(&spawn(id));
        f.callbacks.dispatch(&frame(id + 1, "hangup", json!([])));
        assert_eq!(f.owner.fence.load(Ordering::Acquire), id + 1);
        assert_eq!(f.missed(), 2);
        assert_eq!(f.callbacks.seen.lock().unwrap().len(), ID_LIMIT);
        for seen in f.callbacks.seen.lock().unwrap().values_mut() {
            *seen -= RETENTION;
        }
        let mut forged = frame(id + 2, "hangup", json!([]));
        forged["d"]["user"]["id"] = json!("other");
        f.callbacks.dispatch(&forged);
        assert_eq!(f.owner.fence.load(Ordering::Acquire), id + 1);
        let mut invalid = frame(id + 3, "hangup", json!([]));
        invalid["d"]["token"] = Value::Null;
        f.callbacks.dispatch(&invalid);
        assert_eq!(f.owner.fence.load(Ordering::Acquire), id + 3);
        assert_eq!(f.callbacks.seen.lock().unwrap().len(), 1);
        invalid["d"]["token"] = json!("PRIVATE_fixture");
        f.callbacks.dispatch(&invalid);
        let mut bad_path = spawn(id + 4);
        bad_path["d"]["token"] = json!("../private");
        f.callbacks.dispatch(&bad_path);
        until(|| f.missed() == 4);
        assert!(f.effects.try_recv().is_err());
        assert!(f.server.accept().is_err());
    }

    #[test]
    fn blocked_http_lanes_do_not_starve_reads_heartbeat_or_revocation() {
        let f = Fixture::new();
        let (client, server) = UnixStream::pair().unwrap();
        for stream in [&client, &server] {
            stream.set_read_timeout(Some(WAIT)).unwrap();
        }
        let server = thread::spawn(move || {
            let mut ws = tungstenite::accept(server).unwrap();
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
        let (mut socket, _) = tungstenite::client("ws://localhost", client).unwrap();
        let mut cursor = gateway::ready(&mut socket, &cfg(), "fixture").unwrap();
        let mut peer = server.join().unwrap();
        let mut send = |mut event: Value| {
            event["s"] = json!(cursor.sequence() + 1);
            gateway::send(&mut peer, event).unwrap();
            let received = cursor.event(&mut socket).unwrap().unwrap();
            f.callbacks.dispatch(&received);
        };
        let mut blocked = Vec::new();
        for i in 1..=19 {
            let id = snowflake_id(i);
            send(spawn(id));
            if i <= 2 {
                blocked.push(f.request(id).0);
            }
        }
        assert_eq!(f.missed(), 1);
        let mut samples = Vec::new();
        for (i, verb) in ["status", "agents", "queue", "pending", "recover"]
            .into_iter()
            .enumerate()
        {
            let id = snowflake_id(20 + i as u64);
            let start = Instant::now();
            send(frame(id, verb, json!([])));
            let (stream, text) = f.request(id);
            assert_eq!(text, "Local observation.");
            respond(stream, 204);
            samples.push((verb, start.elapsed().as_micros()));
        }
        assert!(samples.iter().all(|(_, us)| *us < 2_000_000));
        for i in 25..=59 {
            let id = snowflake_id(i);
            send(frame(id, "status", json!([])));
            if i <= 26 {
                blocked.push(f.request(id).0);
            }
        }
        assert_eq!(f.missed(), 2);
        let mut slowest = Duration::ZERO;
        for i in 60..=65 {
            let id = snowflake_id(i);
            let start = Instant::now();
            send(frame(id, "hangup", json!([])));
            assert_eq!(f.owner.fence.load(Ordering::Acquire), id);
            slowest = slowest.max(start.elapsed());
            if i == 60 {
                blocked.push(f.request(id).0);
            }
        }
        assert_eq!(f.missed(), 3);
        let sample = json!({"latency_us":samples.into_iter().collect::<std::collections::BTreeMap<_,_>>(),
            "slowest_hangup_us":slowest.as_micros(),"overflow_rejections":f.missed()});
        eprintln!("DISCORD_SAMPLE {sample}");
        assert_eq!(f.owner.slots.load(Ordering::Acquire), 2);
        gateway::send(&mut peer, json!({"op":1})).unwrap();
        assert!(cursor.event(&mut socket).unwrap().is_none());
        let beat: Value = serde_json::from_str(peer.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(beat, json!({"op":1,"d":66}));
        f.callbacks.cancel();
        assert_eq!(f.owner.disconnects.load(Ordering::Relaxed), 1);
        for stream in blocked {
            respond(stream, 204);
        }
        drop(f.callbacks);
        assert_eq!(f.owner.disconnects.load(Ordering::Relaxed), 1);
        assert_eq!(f.owner.slots.load(Ordering::Acquire), 0);
        assert!(f.effects.try_recv().is_err());
    }
}
