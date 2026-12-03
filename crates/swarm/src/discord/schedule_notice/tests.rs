use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    },
};

const DUE: &str = "2026-11-30T00:00:00Z";
const TARGET: &str = r#"{"id":"555","guild_id":"10","type":5}"#;
const ACK: &str = r#"{"id":"9001","channel_id":"555","author":{"id":"99"}}"#;
const KEY: &str = "install\0abababababababab\0ready";
const WINDOW_SECONDS: i64 = WINDOW.as_secs() as i64;

fn run(state: &str) -> schedule::Occurrence {
    serde_json::from_value(json!({
        "id": "abababababababab", "job_id":"job-id", "revision_id":"revision-id", "request_hash":"hash",
        "due_at": DUE, "claimed_at": DUE, "completed_at":"2026-11-30T00:20:00Z",
        "manual":false, "state": state, "detail":"/private/example token=fixture",
        "spec":{"name":"nightly check","discord_installation":"install","discord_channel":"555"},
        "completion": {"summary":"Review output @everyone", "links":["https://example.com/ok", "file:///private"]},
    })).unwrap()
}

fn now(seconds: i64) -> Timestamp {
    DUE.parse::<Timestamp>()
        .unwrap()
        .saturating_add(jiff::SignedDuration::from_secs(3600 + seconds))
        .unwrap()
}

#[test]
fn body_only_relays_ready_summary_and_retains_utf16_footer() {
    let expected_footer =
        "\nRun abababababab, due 2026-11-30 00:00 UTC. Details: swarm schedule history job-id";
    let mut ready = run("ready");
    let body = body(&ready, "nightly check").unwrap();
    assert_eq!(
        body,
        format!(
            "Scheduled job **nightly check** finished.\nReview output @everyone\nhttps://example.com/ok{expected_footer}"
        )
    );
    for (state, text) in [
        (
            "blocked",
            "did not run: its workspace was in use by another run or session.",
        ),
        (
            "missed",
            "did not run: its scheduled time passed while Swarm was not running.",
        ),
        (
            "incomplete",
            "did not finish: the worker stopped without recording a result.",
        ),
        ("exhausted", "did not run: none of its agents could start."),
    ] {
        assert_eq!(
            super::body(&run(state), "nightly check").unwrap(),
            format!("Scheduled job **nightly check** {text}{expected_footer}"),
        );
    }
    assert!(Notice::from_run(run("attention"), "install", cutoff(now(0))).is_none());
    assert!(Notice::from_run(run("ready"), "other", cutoff(now(0))).is_none());
    assert!(Notice::from_run(run("ready"), "install", now(0)).is_none());
    let mut blocked = serde_json::to_value(run("blocked")).unwrap();
    blocked["spec"]["allow_overlap"] = json!(true);
    blocked["attempts"] = json!([{"state":"workspace_busy", "updated_at": DUE}]);
    let blocked = serde_json::from_value(blocked).unwrap();
    assert!(Notice::from_run(blocked, "install", cutoff(now(0))).is_none());
    let result = ready.completion.as_mut().unwrap();
    result.summary = "🎸x".repeat(3000);
    result.links = (0..6)
        .map(|i| format!("https://example.com/{i}/{}", "x".repeat(170)))
        .collect();
    let body = super::body(&ready, &"🎵".repeat(300)).unwrap();
    assert!(body.encode_utf16().count() <= 2000);
    assert!(body.ends_with(expected_footer));
    assert!(body.contains("https://example.com/4/"));
    assert!(!body.contains("https://example.com/5/"));
    assert!(body.contains("..."));
}

#[test]
fn web_links_require_well_formed_http_authority_and_path() {
    for link in [
        "https://example.com:wrong/x",
        "http://[broken]/",
        "https://example.com/%GG",
        "https://user|wrong@example.com/",
    ] {
        assert!(!web_link(link), "{link}");
    }
    for link in [
        "HTTPS://例.example:443/ok",
        "http://[::1]:8080/ok",
        "http://example.com/path?raw=%GG",
    ] {
        assert!(web_link(link), "{link}");
    }
}

struct Response {
    request_line: &'static str,
    status: u16,
    body: &'static str,
    advance_clock: i64,
    replace_lease: bool,
}

impl Response {
    fn target(status: u16, body: &'static str) -> Self {
        Self {
            request_line: "GET /api/v10/channels/555 HTTP/1.1",
            status,
            body,
            advance_clock: 0,
            replace_lease: false,
        }
    }

    fn post(status: u16, body: &'static str) -> Self {
        Self {
            request_line: "POST /api/v10/channels/555/messages HTTP/1.1",
            status,
            body,
            advance_clock: 0,
            replace_lease: false,
        }
    }
}

struct Harness {
    directory: PathBuf,
    cfg: Config,
    api: Discord,
    clock: Arc<AtomicI64>,
    server: thread::JoinHandle<Vec<Value>>,
}

impl Harness {
    fn open(responses: Vec<Response>) -> Self {
        let directory = crate::test_temp::root()
            .join(format!("schedule-notice-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&directory).unwrap();
        let token = directory.join("token");
        runtime::write_atomic(&token, |file| file.write_all(b"fixture-token\n")).unwrap();
        let cfg = Config(json!({
            "mode":"teammate", "installation_id":"install", "application_id":"99", "token_file": token,
            "guild_ids":["10"], "channel_ids":["20"],
        }));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Discord::loopback_fixture(&cfg, listener.local_addr().unwrap().port()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let clock = Arc::new(AtomicI64::new(0));
        let server_clock = clock.clone();
        let path = directory.join("discord.db");
        let server = thread::spawn(move || {
            let mut posts: Vec<Value> = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            for response in responses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(1))
                        }
                        Err(error) => panic!("missing {}: {error}", response.request_line),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), response.request_line);
                let mut len = 0;
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("Content-Length")
                    {
                        len = value.trim().parse().unwrap();
                    }
                }
                if len != 0 {
                    let mut payload = vec![0; len];
                    reader.read_exact(&mut payload).unwrap();
                    posts.push(serde_json::from_slice(&payload).unwrap());
                    let rows = Ledger(path.clone())
                        .rows("install", |_, notice| Some(notice))
                        .unwrap();
                    assert_eq!(rows[0].status, Phase::Sending);
                    assert_eq!(posts.last().unwrap()["nonce"], rows[0].nonce);
                }
                server_clock.fetch_add(response.advance_clock, Ordering::SeqCst);
                if response.replace_lease {
                    let lease = path.with_file_name("bridge.lock");
                    fs::rename(&lease, lease.with_extension("old")).unwrap();
                    drop(runtime::lock(&lease).unwrap());
                }
                write!(stream, "HTTP/1.1 {} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", response.status, response.body.len(), response.body).unwrap();
            }
            posts
        });
        Self {
            directory,
            cfg,
            api,
            clock,
            server,
        }
    }

    fn pass(&self, seconds: i64, discover: bool) -> Vec<Value> {
        self.clock.store(seconds, Ordering::SeqCst);
        let poll = Poll {
            cfg: &self.cfg,
            api: &self.api,
            now: &|| now(self.clock.load(Ordering::SeqCst)),
            stopped: &|delay| {
                thread::sleep(delay);
                false
            },
        };
        let fresh = discover
            .then(|| Notice::from_run(run("ready"), "install", cutoff(now(seconds))))
            .flatten()
            .into_iter()
            .collect();
        let ledger = Ledger::open(&self.directory.join("discord.db"), discover)
            .unwrap()
            .unwrap();
        poll.pass(&ledger, fresh).unwrap()
    }

    fn rows(&self) -> Vec<Notice> {
        Ledger(self.directory.join("discord.db"))
            .rows("install", |_, notice| Some(notice))
            .unwrap()
    }

    fn finish(self) -> Vec<Value> {
        let posts = self.server.join().unwrap();
        fs::remove_dir_all(self.directory).unwrap();
        posts
    }
}

#[test]
fn lost_response_reopens_ledger_and_reuses_fixed_nonce_inside_window() {
    let fixture = Harness::open(vec![
        Response::target(200, TARGET),
        Response::post(502, ""),
        Response::target(200, TARGET),
        Response::post(200, ACK),
    ]);
    assert!(fixture.pass(0, true).is_empty());
    assert_eq!(fixture.rows()[0].status, Phase::Sending);
    assert!(fixture.pass(20, false).is_empty());
    assert!(fixture.pass(80, true).is_empty());
    assert_eq!(fixture.rows()[0].status, Phase::Sent);
    let posts = fixture.finish();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0], posts[1]);
    assert_eq!(posts[0]["nonce"], nonce(KEY));
    assert_eq!(posts[0]["nonce"].as_str().unwrap().len(), 25);
    assert_eq!(posts[0]["enforce_nonce"], true);
    assert_eq!(posts[0]["allowed_mentions"], json!({"parse":[]}));
}

#[test]
fn slow_target_checks_start_the_first_window_but_cannot_extend_it_on_retry() {
    let fixture = Harness::open(vec![
        Response {
            advance_clock: 75,
            ..Response::target(200, TARGET)
        },
        Response::post(502, ""),
        Response {
            advance_clock: 70,
            ..Response::target(200, TARGET)
        },
    ]);
    assert!(fixture.pass(0, true).is_empty());
    assert_eq!(fixture.rows()[0].window_start, Some(now(75)));
    let issues = fixture.pass(95, false);
    assert_eq!(issues[0]["status"], "held");
    assert_eq!(issues[0]["reason"], HELD);
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn first_definitive_refusal_fails_but_refused_retry_keeps_uncertainty() {
    let fixture = Harness::open(vec![Response::target(200, TARGET), Response::post(403, "")]);
    assert_eq!(fixture.pass(0, true)[0]["status"], "failed");
    assert_eq!(fixture.finish().len(), 1);
    let fixture = Harness::open(vec![
        Response::target(200, TARGET),
        Response::post(502, ""),
        Response::target(200, TARGET),
        Response::post(403, ""),
    ]);
    assert!(fixture.pass(0, true).is_empty());
    assert!(fixture.pass(20, false).is_empty());
    assert_eq!(fixture.rows()[0].status, Phase::Sending);
    assert_eq!(fixture.pass(WINDOW_SECONDS, false)[0]["status"], "held");
    assert_eq!(fixture.finish().len(), 2);
}

#[test]
fn ledger_settles_without_rediscovery_and_rejects_target_outside_guild() {
    let fixture = Harness::open(vec![Response::target(200, TARGET), Response::post(429, "")]);
    fixture.pass(0, true);
    assert_eq!(fixture.rows()[0].status, Phase::Pending);
    assert_eq!(fixture.pass(25 * 3600, false)[0]["status"], "expired");
    assert_eq!(fixture.finish().len(), 1);
    let wrong = r#"{"id":"555","guild_id":"11","type":0}"#;
    let fixture = Harness::open(vec![Response::target(200, wrong)]);
    assert_eq!(fixture.pass(0, true)[0]["status"], "failed");
    assert!(fixture.finish().is_empty());
    let fixture = Harness::open(vec![
        Response::target(200, TARGET),
        Response::post(
            200,
            r#"{"id":"9001","channel_id":"555","author":{"id":"77"}}"#,
        ),
        Response::target(200, wrong),
    ]);
    fixture.pass(0, true);
    let issues = fixture.pass(20, false);
    assert_eq!(issues[0]["status"], "held");
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn first_throttle_resets_to_pending_after_eight_proven_non_deliveries() {
    let fixture = Harness::open(
        [Response::target(200, TARGET)]
            .into_iter()
            .chain((0..8).map(|_| Response::post(429, r#"{"retry_after":0.001,"global":false}"#)))
            .chain([Response::target(200, TARGET), Response::post(200, ACK)])
            .collect(),
    );
    fixture.pass(0, true);
    assert_eq!(fixture.rows()[0].status, Phase::Pending);
    fixture.pass(59, false);
    fixture.pass(60, false);
    assert_eq!(fixture.rows()[0].status, Phase::Sent);
    assert_eq!(fixture.finish().len(), 9);
}

#[test]
fn corrupt_channel_and_missing_type_are_terminal_without_posting() {
    let fixture = Harness::open(vec![]);
    let path = fixture.directory.join("discord.db");
    let ledger = Ledger::open(&path, true).unwrap().unwrap();
    let mut fresh = Notice::from_run(run("ready"), "install", cutoff(now(0))).unwrap();
    fresh.1.channel = "not-a-channel".into();
    ledger.prepare(vec![fresh]).unwrap();
    assert_eq!(fixture.pass(0, false)[0]["status"], "failed");
    assert!(fixture.finish().is_empty());

    let fixture = Harness::open(vec![Response::target(
        200,
        r#"{"id":"555","guild_id":"10"}"#,
    )]);
    assert_eq!(fixture.pass(0, true)[0]["status"], "failed");
    assert!(fixture.finish().is_empty());
}

#[test]
fn contradictory_acknowledgements_and_clock_rewind_hold_the_nonce() {
    for ack in [
        r#"{"id":"9001","channel_id":"555","author":{"id":"99"},"nonce":"wrong"}"#,
        r#"{"id":"9001","channel_id":"555","author":{"id":"99"},"content":"different body"}"#,
    ] {
        let fixture = Harness::open(vec![
            Response::target(200, TARGET),
            Response::post(200, ack),
        ]);
        assert!(fixture.pass(20, true).is_empty());
        assert_eq!(fixture.rows()[0].status, Phase::Sending);
        assert_eq!(fixture.pass(0, false)[0]["status"], "held");
        assert_eq!(fixture.finish().len(), 1);
    }
}

#[test]
fn replaced_ledger_cannot_be_claimed_or_reopened_as_native() {
    let fixture = Harness::open(vec![Response::target(200, TARGET), Response::post(502, "")]);
    fixture.pass(0, true);
    let path = fixture.directory.join("discord.db");
    assert!(native_database(&path).unwrap());
    let original = path.with_extension("original");
    fs::rename(&path, &original).unwrap();
    assert!(!native_database(&path).unwrap());
    assert!(Ledger::open(&path, true).is_err());
    fs::copy(&original, &path).unwrap();
    assert!(!native_database(&path).unwrap());
    assert!(Ledger::open(&path, true).is_err());
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn staged_custody_recovers_the_original_inode_without_adopting_replacements() {
    let fixture = Harness::open(vec![]);
    let path = fixture.directory.join("discord.db");
    let ledger = Ledger::open(&path, true).unwrap().unwrap();
    let original = ledger.verify().unwrap();
    let stage = custody(&path).unwrap().unwrap().staged_path(&path).unwrap();
    fs::rename(&path, &stage).unwrap();
    assert!(native_database(&path).unwrap());
    fs::copy(&stage, &path).unwrap();
    assert!(!native_database(&path).unwrap());
    assert!(Ledger::open(&path, true).is_err());
    fs::remove_file(&path).unwrap();
    let reopened = Ledger::open(&path, false).unwrap().unwrap();
    assert_eq!(reopened.verify().unwrap(), original);
    assert!(!stage.exists());
    assert!(native_database(&path).unwrap());
    assert!(fixture.finish().is_empty());
}

#[test]
fn acknowledged_row_with_corrupted_phase_cannot_be_replayed() {
    let fixture = Harness::open(vec![
        Response::target(200, TARGET),
        Response::post(200, ACK),
    ]);
    fixture.pass(0, true);
    let ledger = Ledger(fixture.directory.join("discord.db"));
    let mut receipt = fixture.rows().pop().unwrap();
    assert_eq!(receipt.status, Phase::Sent);
    receipt.status = Phase::Pending;
    ledger
        .write(|bucket| {
            bucket
                .put(KEY, serde_json::to_vec(&receipt)?)
                .map_err(io::Error::other)?;
            Ok(true)
        })
        .unwrap();
    let poll = Poll {
        cfg: &fixture.cfg,
        api: &fixture.api,
        now: &|| now(2 * WINDOW_SECONDS),
        stopped: &|_| false,
    };
    assert!(poll.pass(&ledger, Vec::new()).is_err());
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn an_old_writer_cannot_replace_a_confirmed_notice_or_write_without_its_lease() {
    let fixture = Harness::open(vec![
        Response::target(200, TARGET),
        Response::post(200, ACK),
    ]);
    let (_, pending) = Notice::from_run(run("ready"), "install", cutoff(now(0))).unwrap();
    fixture.pass(0, true);
    let ledger = Ledger(fixture.directory.join("discord.db"));
    let confirmed = fixture.rows().pop().unwrap();
    assert_eq!(confirmed.status, Phase::Sent);
    assert!(ledger.replace(KEY, &pending, &pending, || true).is_err());
    assert!(ledger.replace(KEY, &confirmed, &pending, || false).is_err());
    assert!(fixture.rows()[0] == confirmed);
    assert_eq!(fixture.finish().len(), 1);
}

#[test]
fn transport_does_not_begin_a_retry_after_its_deadline() {
    let fixture = Harness::open(vec![Response::target(
        429,
        r#"{"retry_after":60,"global":false}"#,
    )]);
    let now = Instant::now();
    let response = fixture.api.notice_request(
        "/channels/555",
        None,
        now + Duration::from_secs(1),
        &|delay| {
            thread::sleep(delay);
            false
        },
    );
    assert!(matches!(response, NoticeResponse::Unconfirmed));
    assert!(now.elapsed() < Duration::from_secs(2));
    assert!(fixture.finish().is_empty());
}

#[test]
fn replacing_the_bridge_lease_during_target_lookup_prevents_the_post() {
    let fixture = Harness::open(vec![Response {
        replace_lease: true,
        ..Response::target(200, TARGET)
    }]);
    let lock_path = fixture.directory.join("bridge.lock");
    let lease = runtime::lock(&lock_path).unwrap();
    let identity = file_id(&lease.metadata().unwrap());
    let ledger = Ledger::open(&fixture.directory.join("discord.db"), true)
        .unwrap()
        .unwrap();
    let poll = Poll {
        cfg: &fixture.cfg,
        api: &fixture.api,
        now: &|| now(0),
        stopped: &|wait| {
            thread::sleep(wait);
            !lease_matches(&lock_path, identity)
        },
    };
    poll.pass(
        &ledger,
        vec![Notice::from_run(run("ready"), "install", cutoff(now(0))).unwrap()],
    )
    .unwrap();
    assert_eq!(fixture.rows()[0].status, Phase::Pending);
    assert!(!lease_matches(&lock_path, identity));
    assert!(fixture.finish().is_empty());
}

#[test]
fn status_surfaces_a_malformed_ledger_but_omits_an_absent_ledger() {
    let fixture = Harness::open(vec![]);
    let path = fixture.directory.join("discord.db");
    let watch = Watch {
        stop: None,
        thread: None,
        ledger: Ledger(path.clone()),
        installation: "install".into(),
    };
    assert!(watch.issues().unwrap().is_empty());
    let ledger = Ledger::open(&path, true).unwrap().unwrap();
    ledger
        .write(|bucket| {
            bucket.put(KEY, b"invalid JSON").map_err(io::Error::other)?;
            Ok(true)
        })
        .unwrap();
    assert!(watch.issues().is_err());
    assert!(fixture.finish().is_empty());
}
