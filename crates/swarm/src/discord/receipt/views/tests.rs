use super::*;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;

const GENERATION: &str = "0123456789abcdeffedcba98";
const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const CARD: &str = "123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0";

fn payload(content: &str) -> Value {
    json!({"content":content, "flags":4096, "allowed_mentions":{"parse":[]},
        "components":[{"type":1, "components":[{"type":2, "style":2, "custom_id":"a1209", "label":"Details","disabled":false}]}]})
}

fn message(id: &str, payload: &Value) -> Value {
    json!({"id":id,"channel_id":"400","author":{"id":"200","bot":true},"type":0,
        "content":payload["content"],"flags":payload["flags"],"components":payload["components"],
        "attachments":[],"embeds":[],"mentions":[],"mention_roles":[],"mention_everyone":false})
}

struct Fixture {
    dir: PathBuf,
    cfg: Config,
    inbox: Inbox,
    api: Discord,
    listener: TcpListener,
    now: u64,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = crate::test_temp::root().join(format!("views-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let token = dir.join("fixture.token");
        runtime::write_atomic(&token, |file| file.write_all(b"fixture-private-token")).unwrap();
        let cfg = Config(
            json!({"installation_id":"fixture", "application_id":"200", "owner_id":"300",
            "dm_channel_id":"400", "daemon_socket":"/fixture/supervisor", "mode":"personal","token_file":token}),
        );
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("100").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let api = Discord::loopback_fixture(&cfg, listener.local_addr().unwrap().port()).unwrap();
        Self {
            dir,
            cfg,
            inbox,
            api,
            listener,
            now: 1_000_000,
        }
    }

    fn save(&mut self, change: impl FnOnce(&mut Value) -> io::Result<()>) {
        let mut next = self.inbox.data.clone();
        change(&mut next).unwrap();
        self.inbox.save(next).unwrap();
    }

    fn watch(&mut self, body: &str) {
        self.save(|data| stage(data, KEY, GENERATION, None, &payload(body), 0));
    }

    fn stop(&mut self) {
        self.save(|data| stop(data, KEY));
    }

    fn restart(&mut self) {
        self.inbox = Inbox::open(&self.dir, &self.cfg).unwrap();
        self.api = Discord::loopback_fixture(&self.cfg, self.listener.local_addr().unwrap().port())
            .unwrap();
    }

    fn poll(&mut self, allow: bool) -> io::Result<()> {
        self.inbox.view_worker.wait();
        self.inbox.advance_views(
            &self.cfg,
            &self.api,
            Some(GENERATION),
            self.now,
            |_, _, _, _| allow.then_some(()),
        )
    }

    fn tick(&mut self) {
        self.poll(true).unwrap();
    }

    fn no_http(&self) {
        self.inbox.view_worker.wait();
        assert_eq!(
            self.listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    fn reply(&self, path: &str, status: u16, response: &Value) -> Value {
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(err) => panic!("missing request {path}: {err}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line, format!("{path} HTTP/1.1\r\n"));
        let mut authorized = false;
        let mut length = 0;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                match key.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.trim().parse().unwrap(),
                    "authorization" => authorized = value.trim() == "Bot fixture-private-token",
                    _ => {}
                }
            }
        }
        assert!(authorized);
        let request = if length == 0 {
            Value::Null
        } else {
            serde_json::from_reader(reader.take(length)).unwrap()
        };
        assert!(!request.to_string().contains("fixture-private-token"));
        if status != 0 {
            let body = if status == 204 {
                String::new()
            } else {
                response.to_string()
            };
            write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
        request
    }

    fn dm(&self) {
        self.reply(
            "GET /api/v10/channels/400",
            200,
            &json!({"id":"400","type":1,"recipients":[{"id":"300"}]}),
        );
    }

    fn start_post(&mut self) -> Value {
        self.tick();
        self.dm();
        self.tick();
        let disk = runtime::read_json(&self.inbox.file).unwrap();
        let sending = &disk["views"][KEY]["sending"];
        assert!(runtime::valid_id(field(sending, "nonce")));
        let mut receipt = message("501", &sending["payload"]);
        receipt["nonce"] = sending["nonce"].clone();
        receipt
    }

    fn post(&mut self) -> Value {
        let receipt = self.start_post();
        let request = self.reply("POST /api/v10/channels/400/messages", 200, &receipt);
        assert_eq!(request["nonce"], receipt["nonce"]);
        assert_eq!(request["enforce_nonce"], true);
        assert_eq!(request["flags"], 4096);
        assert_eq!(request["allowed_mentions"], json!({"parse":[]}));
        assert_eq!(request["components"], receipt["components"]);
        self.tick();
        assert_eq!(
            confirmed(&self.inbox.data, KEY).unwrap()["message_id"],
            "501"
        );
        receipt
    }

    fn read(&mut self, message: &Value) {
        self.tick();
        self.dm();
        self.reply("GET /api/v10/channels/400/messages/501", 200, message);
        self.tick();
    }
}

#[test]
fn post_is_claimed_before_io_and_unknown_is_recovered_only_by_exact_nonce() {
    let mut f = Fixture::new();
    f.watch("Watching three agents.");
    let mut receipt = f.start_post();
    let body = f.reply("POST /api/v10/channels/400/messages", 204, &Value::Null);
    assert_eq!(body["content"], "Watching three agents.");
    f.tick();
    f.restart();
    assert!(confirmed(&f.inbox.data, KEY).is_none());
    assert!(!retire(&mut f.inbox.data, KEY));
    for (key, bad) in [
        ("id", json!("100")),
        ("id", json!("0501")),
        ("nonce", json!("another")),
        ("author", json!({"id":"301","bot":true})),
        ("author", json!({"id":"200","bot":false})),
        ("application_id", json!("302")),
        ("channel_id", json!("401")),
        ("guild_id", json!("402")),
        ("webhook_id", json!("403")),
        ("flags", json!(64)),
        ("content", json!("Stale")),
        ("message_reference", json!({"message_id":"401"})),
        ("mentions", json!([{"id":"300"}])),
        ("attachments", json!([{"id":"500"}])),
        ("components", json!([])),
        ("embeds", json!([{}])),
    ] {
        let mut wrong = receipt.clone();
        wrong[key] = bad;
        assert!(
            !f.inbox.observe(&wrong, Observation::Gateway).unwrap(),
            "{key}"
        );
    }
    f.tick();
    f.dm();
    f.reply(
        "GET /api/v10/channels/400/messages?limit=100",
        200,
        &json!([]),
    );
    f.tick();
    f.tick();
    f.no_http();
    receipt["components"][0]["id"] = json!(0);
    receipt["components"][0]["components"][0]["id"] = json!(0);
    receipt["components"][0]["components"][0]
        .as_object_mut()
        .unwrap()
        .remove("disabled");
    assert!(f.inbox.observe(&receipt, Observation::History).unwrap());
    assert!(!f.inbox.observe(&receipt, Observation::Gateway).unwrap());
    f.restart();
    assert_eq!(confirmed(&f.inbox.data, KEY).unwrap()["message_id"], "501");
    assert!(reserved(&f.inbox.data, "501"));
    f.tick();
    f.no_http();
}

#[test]
fn stale_preflight_stop_revocation_and_failed_commit_never_post() {
    let mut f = Fixture::new();
    f.watch("First");
    f.tick();
    f.dm();
    f.watch("Second");
    f.tick();
    f.no_http();
    f.tick();
    f.dm();
    f.poll(false).unwrap();
    f.no_http();
    f.now += 60_001;
    f.tick();
    f.dm();
    f.stop();
    f.tick();
    f.restart();
    f.tick();
    f.no_http();
    assert!(
        stage(
            &mut f.inbox.data,
            KEY,
            GENERATION,
            None,
            &payload("Third"),
            0
        )
        .is_err()
    );
    assert!(retire(&mut f.inbox.data, KEY));

    for after in [false, true] {
        let mut f = Fixture::new();
        f.watch("First");
        f.tick();
        f.dm();
        f.inbox.fail_before_rename = !after;
        f.inbox.fail_after_commit = after;
        assert!(f.poll(true).is_err());
        assert!(f.inbox.ensure_healthy().is_err());
        f.no_http();
        f.restart();
        assert_eq!(f.inbox.data["views"][KEY]["sending"].is_object(), after);
    }
}

#[test]
fn lost_edit_is_read_back_before_newer_progress_and_stop_fences_late_receipts() {
    let mut f = Fixture::new();
    f.watch("One");
    let initial = f.post();
    f.watch("Two");
    f.read(&initial);
    let edit = f.reply("PATCH /api/v10/channels/400/messages/501", 0, &Value::Null);
    assert_eq!(edit["content"], "Two");
    assert_eq!(edit["allowed_mentions"], json!({"parse":[]}));
    assert!(edit.get("flags").is_none() && edit.get("nonce").is_none());
    f.tick();
    f.watch("Three");
    f.restart();
    f.read(&initial);
    f.tick();
    f.no_http();
    assert_eq!(
        confirmed(&f.inbox.data, KEY).unwrap()["payload"]["content"],
        "One"
    );
    f.now += 60_001;
    let two = message("501", &payload("Two"));
    f.read(&two);
    assert_eq!(
        confirmed(&f.inbox.data, KEY).unwrap()["payload"]["content"],
        "Two"
    );
    f.watch("Four");
    f.read(&two);
    f.watch("Five");
    f.stop();
    let edit = f.reply(
        "PATCH /api/v10/channels/400/messages/501",
        200,
        &message("501", &payload("Four")),
    );
    assert_eq!(edit["content"], "Four");
    f.tick();
    f.restart();
    assert_eq!(
        confirmed(&f.inbox.data, KEY).unwrap()["payload"]["content"],
        "Four"
    );
    assert_eq!(f.inbox.data["views"][KEY]["stopped"], true);
    assert!(f.inbox.data["views"][KEY]["desired"].is_null());
    f.tick();
    f.no_http();
}

#[test]
fn decision_retirement_only_disables_the_exact_immutable_card() {
    let mut f = Fixture::new();
    let mut original = payload("Which safe direction?");
    original["flags"] = json!(0);
    let mut disabled = original.clone();
    disabled["components"][0]["components"][0]["disabled"] = json!(true);
    assert!(
        stage(
            &mut f.inbox.data,
            CARD,
            GENERATION,
            Some("501"),
            &original,
            0
        )
        .is_err()
    );
    f.save(|data| stage(data, CARD, GENERATION, Some("501"), &disabled, 0));
    f.watch("Routine");
    assert!(reserved(&f.inbox.data, "501"));
    let mut wrong = message("501", &original);
    wrong["components"][0]["components"][0]["custom_id"] = json!("tampered");
    f.read(&wrong);
    f.no_http();
    f.now += 60_001;
    f.read(&message("501", &original));
    let edit = f.reply(
        "PATCH /api/v10/channels/400/messages/501",
        200,
        &message("501", &disabled),
    );
    assert_eq!(
        edit,
        json!({"components":disabled["components"],"allowed_mentions":{"parse":[]}})
    );
    f.tick();
    f.restart();
    assert_eq!(confirmed(&f.inbox.data, CARD).unwrap()["payload"], disabled);
    let before = f.inbox.data.clone();
    stage(
        &mut f.inbox.data,
        CARD,
        GENERATION,
        Some("501"),
        &disabled,
        0,
    )
    .unwrap();
    assert_eq!(f.inbox.data, before);
    disabled["content"] = json!("Different question");
    assert!(
        stage(
            &mut f.inbox.data,
            CARD,
            GENERATION,
            Some("501"),
            &disabled,
            0
        )
        .is_err()
    );
    assert_eq!(f.inbox.data, before);
    assert!(retire(&mut f.inbox.data, CARD));
}

#[test]
fn hourly_due_and_429_retry_preserve_latest_order_without_duplicate_writes() {
    let mut f = Fixture::new();
    let due = f.now + 3_600_000;
    for n in 1..=15 {
        f.save(|data| {
            stage(
                data,
                KEY,
                GENERATION,
                None,
                &payload(&format!("Update {n}")),
                due,
            )
        });
    }
    f.restart();
    f.tick();
    f.no_http();
    f.now = due;
    let first = f.start_post();
    assert_eq!(first["content"], "Update 15");
    f.reply(
        "POST /api/v10/channels/400/messages",
        429,
        &json!({"retry_after":2.1}),
    );
    f.tick();
    f.restart();
    assert_eq!(f.inbox.data["views"][KEY]["retry_at"], due + 2100);
    f.now += 2099;
    f.tick();
    f.no_http();
    f.now += 1;
    let observed = f.post();
    assert_eq!(first["nonce"], observed["nonce"]);
    f.watch("Update 15");
    f.read(&observed);
    f.no_http();
    assert_eq!(confirmed(&f.inbox.data, KEY).unwrap()["number"], 16);
}

#[test]
fn stale_target_or_foreign_audience_cannot_authorize_a_write() {
    let mut f = Fixture::new();
    f.watch("One");
    f.tick();
    f.reply(
        "GET /api/v10/channels/400",
        200,
        &json!({"id":"400","type":1,"recipients":[{"id":"301"}]}),
    );
    f.tick();
    f.no_http();
    f.now += 60_001;
    f.post();
    f.watch("Two");
    let mut wrong = message("501", &payload("One"));
    wrong["author"]["id"] = json!("999");
    for read in [
        message("501", &payload("Other")),
        wrong,
        message("777", &payload("Two")),
    ] {
        f.read(&read);
        f.no_http();
        f.now += 60_001;
    }
    f.tick();
    f.dm();
    f.reply(
        "GET /api/v10/channels/400/messages/501",
        404,
        &json!({"code":10008}),
    );
    f.tick();
    f.no_http();
    f.restart();
    assert_eq!(
        confirmed(&f.inbox.data, KEY).unwrap()["payload"]["content"],
        "One"
    );
    assert_eq!(
        f.inbox.data["views"][KEY]["desired"]["payload"]["content"],
        "Two"
    );
}

#[test]
fn wrong_grant_invalid_controls_or_secret_never_cross_the_wire() {
    let mut f = Fixture::new();
    f.watch("One");
    f.inbox
        .advance_views(&f.cfg, &f.api, Some("different"), f.now, |_, _, _, _| {
            Some(())
        })
        .unwrap();
    f.no_http();
    let mut invalid = Vec::new();
    for content in [
        "@everyone",
        "<@123>",
        "[bait](hidden)",
        "http://example.invalid",
        "\r",
        &"🦀".repeat(951),
    ] {
        invalid.push(payload(content));
    }
    let mut bad = payload("Test");
    bad["allowed_mentions"]["users"] = json!(["201"]);
    invalid.push(bad);
    let mut bad = payload("Test");
    bad["flags"] = json!(64);
    invalid.push(bad);
    let mut bad = payload("Test");
    bad["components"] = json!(vec![bad["components"][0].clone(); 6]);
    invalid.push(bad);
    for (field, value) in [
        ("custom_id", json!("x".repeat(101))),
        ("custom_id", json!("bad text")),
        ("url", json!("unsafe")),
        ("style", json!(5)),
        ("label", json!("x".repeat(81))),
        ("disabled", json!(1)),
    ] {
        let mut bad = payload("Test");
        bad["components"][0]["components"][0][field] = value;
        invalid.push(bad);
    }
    let mut duplicate = payload("Test");
    let cloned = duplicate["components"][0]["components"][0].clone();
    duplicate["components"][0]["components"]
        .as_array_mut()
        .unwrap()
        .push(cloned);
    invalid.push(duplicate);
    for bad in invalid {
        assert!(!valid_payload(&bad));
        assert!(stage(&mut f.inbox.data, KEY, GENERATION, None, &bad, 0).is_err());
        assert!(matches!(
            f.api.post_view(&f.cfg, GENERATION, &bad),
            Post::Unconfirmed
        ));
    }
    assert!(matches!(
        f.api
            .post_view(&f.cfg, GENERATION, &payload("fixture-private-token")),
        Post::Unconfirmed
    ));
    f.no_http();
    assert!(!f.inbox.data.to_string().contains("fixture-private-token"));
}

#[test]
fn tampering_and_overflow_do_not_change_valid_evidence() {
    let mut f = Fixture::new();
    f.watch("One");
    let original = f.inbox.data.clone();
    for path in [
        "/desired/payload/content",
        "/desired/nonce",
        "/generation",
        "/digest",
    ] {
        let mut damaged = original.clone();
        *damaged["views"][KEY].pointer_mut(path).unwrap() = json!("tampered");
        runtime::write_json(&f.inbox.file, &damaged).unwrap();
        assert!(Inbox::open(&f.dir, &f.cfg).is_err());
    }
    let mut damaged = original.clone();
    damaged["views"][KEY]["extra"] = json!(true);
    assert!(validate(&damaged).is_err());
    damaged = original.clone();
    damaged["version"] = json!(2);
    assert!(validate(&damaged).is_err());
    let mut data = original;
    let large = payload(&"a".repeat(1900));
    for i in 0..MAX_VIEWS {
        let before = data.clone();
        if stage(&mut data, &format!("{i:064x}"), GENERATION, None, &large, 0).is_err() {
            assert_eq!(data, before);
            return;
        }
    }
    panic!("failed to enforce view storage budget");
}

#[test]
fn a_claim_reserves_the_final_receipt_even_when_the_ledger_fills() {
    let mut f = Fixture::new();
    f.watch("One");
    let mut next = f.inbox.data.clone();
    next["messages"]["99"] = json!({"state":"accepted","text":""});
    let available =
        MAX_STORE_BYTES - reserve(&next["views"]) - serde_json::to_vec(&next).unwrap().len();
    next["messages"]["99"]["text"] = json!("x".repeat(available));
    assert!(f.inbox.save(next.clone()).is_err());
    next["messages"]["99"]["text"] = json!("x".repeat(available - 1));
    f.inbox.save(next).unwrap();
    let mut receipt = f.start_post();
    let max_id = u64::MAX.to_string();
    receipt["id"] = json!(max_id);
    f.reply("POST /api/v10/channels/400/messages", 200, &receipt);
    f.tick();
    f.restart();
    assert_eq!(confirmed(&f.inbox.data, KEY).unwrap()["message_id"], max_id);
}

#[test]
fn quiet_and_manual_posts_reject_http_errors_and_mismatched_acknowledgements() {
    let f = Fixture::new();
    for status in [200, 201, 204, 302, 401, 403, 500, 0] {
        let mut proposal = payload("Review scope locally");
        proposal["flags"] = json!(0);
        proposal["components"] = json!([]);
        let mut response = message("501", &proposal);
        response["nonce"] = json!(GENERATION);
        if status == 200 {
            response["channel_id"] = json!("499");
        }
        let (api, cfg) = (f.api.clone(), f.cfg.clone());
        let thread = std::thread::spawn(move || api.post_view(&cfg, GENERATION, &proposal));
        let request = f.reply("POST /api/v10/channels/400/messages", status, &response);
        assert_eq!(request["allowed_mentions"], json!({"parse":[]}));
        assert_eq!(request["flags"], 0);
        assert_eq!(request["components"], json!([]));
        assert!(matches!(thread.join().unwrap(), Post::Unconfirmed));
    }
    f.no_http();
}

#[test]
fn a_throttled_revision_cannot_override_a_concurrent_stop_or_changed_slot() {
    let mut f = Fixture::new();
    f.watch("One");
    f.cfg.0["discussion_slot"] = json!("codex");
    assert!(f.poll(true).is_err());
    f.no_http();
    f.cfg.0.as_object_mut().unwrap().remove("discussion_slot");
    f.start_post();
    f.watch("Two");
    f.stop();
    f.reply(
        "POST /api/v10/channels/400/messages",
        429,
        &json!({"retry_after":1}),
    );
    f.tick();
    f.restart();
    f.now += 60_000;
    f.tick();
    f.no_http();
    assert_eq!(f.inbox.data["views"][KEY]["stopped"], true);
    assert!(retire(&mut f.inbox.data, KEY));
}

#[test]
fn an_invalid_due_watch_cannot_starve_a_second_view() {
    let mut f = Fixture::new();
    f.watch("Invalid");
    f.save(|data| stage(data, CARD, GENERATION, None, &payload("Second"), 0));
    f.tick();
    f.dm();
    f.poll(false).unwrap();
    f.tick();
    f.dm();
    f.tick();
    let disk = runtime::read_json(&f.inbox.file).unwrap();
    assert_eq!(
        disk["views"][CARD]["sending"]["payload"]["content"],
        "Second"
    );
    let mut receipt = message("502", &payload("Second"));
    receipt["nonce"] = disk["views"][CARD]["sending"]["nonce"].clone();
    let body = f.reply("POST /api/v10/channels/400/messages", 200, &receipt);
    assert_eq!(body["content"], "Second");
    f.tick();
    assert_eq!(confirmed(&f.inbox.data, CARD).unwrap()["message_id"], "502");
    assert!(f.inbox.data["views"][KEY]["retry_at"].as_u64().unwrap() > f.now);
}

pub(in crate::discord::receipt) fn deleted_source(inbox: &mut Inbox, cfg: &Config, owner: &str) {
    let peer = Fixture::new();
    let mut cfg = cfg.clone();
    cfg.0["token_file"] = peer.cfg.0["token_file"].clone();
    let key = inbox.data["watches"]
        .as_object()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    let generation = field(&inbox.data["watches"][&key], "generation").to_owned();
    let due = inbox.data["views"][&key]["desired"]["due_ms"]
        .as_u64()
        .unwrap();
    let tick = |inbox: &mut Inbox| {
        inbox.view_worker.wait();
        inbox
            .advance_views(
                &cfg,
                &peer.api,
                Some(&generation),
                due,
                |data, key, row, rev| {
                    presentation::valid_view(
                        data,
                        key,
                        &generation,
                        &rev.payload,
                        row.card.as_deref(),
                    )
                    .then_some(())
                },
            )
            .unwrap();
    };
    tick(inbox);
    peer.dm();
    peer.reply(
        &format!("GET /api/v10/channels/400/messages/{owner}"),
        404,
        &json!({"code":10008}),
    );
    tick(inbox);
    assert!(inbox.data["views"][&key]["sending"].is_null());
    assert!(inbox.data["views"][&key]["retry_at"].as_u64().unwrap() > due);
    tick(inbox);
    peer.no_http();
}
