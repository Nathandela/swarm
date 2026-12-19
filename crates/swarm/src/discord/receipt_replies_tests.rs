use super::*;
use crate::discord::{dispatcher::Audience, rest::Post, service};
use std::cell::{Cell, RefCell};

fn fixture() -> (PathBuf, Config, Inbox) {
    let dir = crate::test_temp::root().join(format!("re-{}", &runtime::random_id().unwrap()[..10]));
    runtime::private_dir(&dir).unwrap();
    let cfg = Config(json!({"mode":"personal","installation_id":"fixture",
        "application_id":"200","owner_id":"300","dm_channel_id":"400","daemon_socket":"/fixture/supervisor"}));
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    inbox.checkpoint("100").unwrap();
    (dir, cfg, inbox)
}

fn owner(id: &str, text: &str) -> Value {
    json!({"id":id,"type":0,"channel_id":"400","content":text,"author":{"id":"300"},"attachments":[]})
}

fn reply(id: &str, target: &str) -> Value {
    let mut reply = owner(id, "yes");
    reply["type"] = json!(19);
    reply["message_reference"] = json!({"channel_id":"400","message_id":target});
    reply
}

fn bot(inbox: &mut Inbox, id: &str) -> Value {
    let (nonce, mut proof) = fixture_publication("immutable answer");
    proof["source_id"] = json!("100");
    inbox
        .prepare_publication(&nonce, proof, Value::Null)
        .unwrap();
    inbox.publication_state(&nonce, "sending", None).unwrap();
    let message = json!({"type":0,"id":id,"author":{"id":"200","bot":true},"channel_id":"400",
        "content":inbox.publication(&nonce)["body"],"nonce":nonce,"attachments":[]});
    assert!(inbox.observe(&message, Observation::Rest).unwrap());
    message
}

struct Live(Value);
impl Audience for Live {
    fn current(&self, _: &Config, id: &str) -> io::Result<Option<Value>> {
        assert_eq!(id, "101");
        Ok((!self.0.is_null()).then(|| self.0.clone()))
    }
    fn verify(&self, _: &Config) -> io::Result<()> {
        Ok(())
    }
    fn post(
        &self,
        _: &Config,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &[crate::supervisor::mail_files::Captured],
    ) -> Post {
        panic!()
    }
}

#[test]
fn dm_reply_is_bound_to_both_revisions_and_only_the_owner_text() {
    let (dir, cfg, mut inbox) = fixture();
    let original = owner("101", "first");
    inbox.admit(&original).unwrap();
    inbox.enable_replies("101").unwrap();
    let mut source = reply("102", "101");
    let mut embedded = original.clone();
    embedded["content"] = json!("forged quote");
    embedded["attachments"] = json!([{"filename":"secret"}]);
    source["referenced_message"] = embedded;
    let mut reads = Vec::new();
    let event = json!({"t":"MESSAGE_CREATE","d":source});
    service::ingest(&cfg, &mut inbox, &event, |id| {
        reads.push(id.to_owned());
        Ok(Some(if id == "102" {
            source.clone()
        } else {
            original.clone()
        }))
    })
    .unwrap();
    assert_eq!(reads, vec!["102", "101"]);
    let row = inbox.message("102").clone();
    assert_eq!(row["reply_target"]["kind"], "human");
    assert_eq!(
        row["reply_target"]["digest"],
        inbox.message("101")["revision"]
    );
    assert_eq!(row["text"], "yes");
    assert!(!inbox.data.to_string().contains("forged quote"));
    assert_eq!(inbox.cursor(), Some("102"));
    drop(inbox);
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    let live = Live(original.clone());
    assert_eq!(
        live.admit(&cfg, &mut inbox, &source).unwrap(),
        Some(row.clone())
    );
    assert!(
        Live(Value::Null)
            .admit(&cfg, &mut inbox, &source)
            .unwrap()
            .is_none()
    );
    let mut edited = original.clone();
    edited["edited_timestamp"] = json!("2026-12-01T00:00:00Z");
    assert!(
        Live(edited)
            .admit(&cfg, &mut inbox, &source)
            .unwrap()
            .is_none()
    );
    source["content"] = json!("different same-ID text");
    assert!(live.admit(&cfg, &mut inbox, &source).unwrap().is_none());
    assert_eq!(*inbox.message("102"), row);
    source["edited_timestamp"] = json!("2026-12-02T00:00:00Z");
    source["message_reference"]["type"] = json!(0);
    service::ingest(
        &cfg,
        &mut inbox,
        &json!({"t":"MESSAGE_UPDATE","d":source}),
        |id| {
            Ok(Some(if id == "102" {
                source.clone()
            } else {
                original.clone()
            }))
        },
    )
    .unwrap();
    assert_ne!(inbox.message("102")["revision"], row["revision"]);
    assert_eq!(inbox.message("102")["operation_id"], row["operation_id"]);
    assert!(
        inbox
            .admit_personal(&reply("103", "102"), |_| panic!())
            .unwrap()
            .is_none()
    );
    let mut worker = reply("104", "101");
    worker["content"] = json!("ep-12345678/123456781234567812345678 unrelated destination");
    inbox
        .admit_personal(&worker, |_| Ok(Some(original.clone())))
        .unwrap()
        .unwrap();
    assert!(inbox.next_worker().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn activation_floor_uses_the_verified_high_water_mark_and_never_downgrades() {
    for (latest, frontier, floor) in [("115", "110", "115"), ("110", "115", "115")] {
        let (dir, cfg, mut inbox) = fixture();
        let original = owner("101", "first");
        inbox.admit(&original).unwrap();
        inbox.checkpoint(frontier).unwrap();
        inbox.enable_replies(latest).unwrap();
        inbox.enable_replies("300").unwrap();
        assert_eq!(inbox.replies_floor(), Some(floor));
        assert_eq!(inbox.cursor(), Some(frontier));
        let historical = reply(floor, "101");
        assert!(
            inbox
                .admit_personal(&historical, |_| panic!())
                .unwrap()
                .is_none()
        );
        let scope = json!({"installation_id":"fixture","owner_id":"300","application_id":"200","channel_id":"400",
            "supervisor_socket":"/fixture/supervisor","launch":{"manager":{"conversation_id":"discord-teammate-dt_fixture"}}});
        let voice = crate::discord::call_origin::origin(
            &scope,
            "0123456789abcdef0123456789abcdef",
            1,
            1,
            "hello",
        )
        .unwrap();
        inbox.admit_voice(&scope, voice, "hello").unwrap();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(inbox.data["version"], 4);
        assert!(
            inbox
                .admit_personal(&reply("116", "101"), |_| Ok(Some(original.clone())))
                .unwrap()
                .is_some()
        );
        let mut damaged = inbox.data.clone();
        damaged["version"] = json!(3);
        assert!(inbox.save(damaged.clone()).is_err());
        runtime::write_json(&inbox.file, &damaged).unwrap();
        assert!(Inbox::open(&dir, &cfg).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    let (dir, _, mut inbox) = fixture();
    inbox.enable_replies("").unwrap();
    assert!(boundary(&inbox.data[FLOOR]) > 100);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn live_and_retired_approval_cards_are_exclusive_even_at_the_upgrade_floor() {
    let (dir, _, mut inbox) = fixture();
    inbox.enable_replies("105").unwrap();
    let proposal =
        json!({"id":"late","request":{},"card":"101","state":"awaiting owner","deadline":0});
    inbox.late_operation(&proposal, 2).unwrap();
    for text in [
        "Approve",
        "approve",
        "yes",
        "choice 1",
        "arbitrary ordinary text",
    ] {
        let mut source = reply("106", "101");
        source["content"] = json!(text);
        assert!(
            inbox
                .route_personal(&source, |_| panic!(), &())
                .unwrap()
                .is_none()
        );
    }
    let mut expired = proposal;
    expired["terminal_at"] = json!(1);
    {
        let _writer = inbox.late_writer().unwrap();
        inbox.write_late_operation(expired).unwrap();
    }
    inbox
        .late_operation(&json!({"id":"new","request":{}}), 2)
        .unwrap();
    assert!(inbox.late_operations()["late"].is_null());
    assert_eq!(
        inbox.reply_original("101").unwrap().unwrap()["kind"],
        "reserved"
    );
    assert!(
        inbox
            .admit_personal(&reply("107", "101"), |_| panic!())
            .unwrap()
            .is_none()
    );
    assert!(
        inbox
            .admit_personal(&reply("104", "101"), |_| panic!())
            .unwrap()
            .is_none()
    );
    assert_eq!(inbox.pending_count(), 0);
    assert_eq!(inbox.take_reply_guidance().unwrap(), Some("107".into()));
    assert_eq!(inbox.take_reply_guidance().unwrap(), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn malformed_owners_forwarded_or_edited_originals_and_unknown_bots_cannot_route() {
    let (dir, cfg, mut inbox) = fixture();
    inbox.enable_replies("100").unwrap();
    let target = bot(&mut inbox, "101");
    let source = reply("102", "101");
    let fresh = |_: &str| Ok(Some(target.clone()));
    for (key, value) in [
        ("author", json!({"id":"300","bot":true})),
        ("author", json!({"id":"301"})),
        ("author", json!({"id":"300","system":true})),
        ("channel_id", json!("401")),
        ("webhook_id", json!("123")),
        ("guild_id", json!("500")),
        ("message_snapshots", json!([])),
        (
            "message_reference",
            json!({"channel_id":"401","message_id":"101"}),
        ),
        (
            "message_reference",
            json!({"channel_id":"400","message_id":"101","type":1}),
        ),
        (
            "message_reference",
            json!({"channel_id":"400","message_id":"101","type":null}),
        ),
        (
            "message_reference",
            json!({"channel_id":"400","message_id":"101","guild_id":"9"}),
        ),
        ("referenced_message", Value::Null),
    ] {
        let mut bad = source.clone();
        bad[key] = value;
        assert!(
            inbox.admit_personal(&bad, |_| panic!()).unwrap().is_none(),
            "{bad}"
        );
    }
    for (key, value) in [
        ("content", json!("changed")),
        ("author", json!({"id":"200","bot":false})),
        ("author", json!({"id":"202","bot":true})),
        ("channel_id", json!("401")),
        ("message_reference", json!({"message_id":"99"})),
        ("type", json!(19)),
        ("components", json!([{"type":1}])),
        ("webhook_id", json!("42")),
        ("edited_timestamp", json!("2026-01-01T00:00:00Z")),
        ("guild_id", json!("500")),
    ] {
        let mut bad = target.clone();
        bad[key] = value;
        assert!(
            inbox
                .admit_personal(&source, |_| Ok(Some(bad.clone())))
                .unwrap()
                .is_none(),
            "{bad}"
        );
    }
    assert!(
        inbox
            .admit_personal(&reply("103", "102"), |_| panic!())
            .unwrap()
            .is_none()
    );
    assert!(
        inbox
            .admit_personal(&source, |_| Err(io::ErrorKind::TimedOut.into()))
            .is_err()
    );
    let admitted = inbox.admit_personal(&source, fresh).unwrap().unwrap();
    let mut next = inbox.data.clone();
    next["messages"]["101"] = json!({"state":"accepted","text":"ambiguous"});
    assert!(reply_original(&next, "101").is_err());
    let key = field(&target, "nonce");
    next["messages"]
        .as_object_mut()
        .unwrap()
        .shift_remove("101");
    next["messages"]["100"] = json!({"state":"accepted","text":"x".repeat(RETAIN_ABOVE_BYTES)});
    inbox.save(next).unwrap();
    assert!(inbox.publication(key).is_null());
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    assert_eq!(
        inbox.admit_personal(&source, fresh).unwrap(),
        Some(admitted)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn history_repair_finds_and_rechecks_a_reply_offline_and_withdraws_a_deleted_target() {
    let (dir, cfg, mut inbox) = fixture();
    inbox.enable_replies("100").unwrap();
    let original = owner("101", "first");
    let source = reply("102", "101");
    let page = |_: &str| Ok(vec![source.clone(), original.clone()]);
    service::repair(
        &mut inbox,
        page,
        |id| {
            Ok(Some(if id == "102" {
                source.clone()
            } else {
                original.clone()
            }))
        },
        &(),
    )
    .unwrap();
    assert_eq!(inbox.pending_count(), 2);
    assert_eq!(inbox.cursor(), Some("102"));
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    service::repair(
        &mut inbox,
        |_| Ok(vec![source.clone()]),
        |id| Ok((id == "102").then(|| source.clone())),
        &(),
    )
    .unwrap();
    assert_eq!(inbox.pending_count(), 0);
    assert_eq!(inbox.message("102")["state"], "withdrawn");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_direct_reply_files_reach_native_cutover_and_each_read_requires_both_live_sources() {
    let (dir, cfg, mut inbox) = fixture();
    let original = owner("101", "first");
    inbox.admit(&original).unwrap();
    inbox.enable_replies("101").unwrap();
    let mut source = reply("102", "101");
    source["content"] = json!("");
    source["attachments"] = json!([{"id":"22","filename":"data.csv","size":4,
        "url":"https://cdn.discordapp.com/attachments/400/22/data.csv?sig=fixture"}]);
    let mut embedded = original.clone();
    embedded["attachments"] = json!([{"id":"30","filename":"private.bin","size":1024}]);
    source["referenced_message"] = embedded;
    received_files::fixture_capture_bytes(&dir, &source, "400", b"a,b\n").unwrap();
    let receipt = inbox
        .admit_personal(&source, |_| Ok(Some(original.clone())))
        .unwrap()
        .unwrap();
    assert_eq!(receipt["received_files"].as_array().unwrap().len(), 1);
    assert!(!receipt["text"].as_str().unwrap().contains("private.bin"));
    let scope = json!({"installation_id":"fixture","application_id":"200","owner_id":"300",
        "channel_id":"400","supervisor_socket":"/fixture/supervisor",
        "launch":{"manager":{"auth_file":dir.join("manager-v1/bridge.auth")}}});
    let binding = json!({"provider":"codex"});
    let composer = json!({"session":"s","text":receipt["text"],
        "origin":{"message_id":"102","revision":receipt["revision"],"request_id":receipt["operation_id"]},
        "manager_admission":{"binding":binding,"nonce":"a".repeat(64)}});
    let mut state = json!({"generation":1,"launch":scope["launch"],"session":"s","binding":binding,
        "input":{"operation":"fixture","source_id":"102","composer":composer}});
    inbox
        .cutover("102", field(&receipt, "revision"), state.clone())
        .unwrap();
    crate::discord::verify_connector_input(&scope, "fixture", &composer, None).unwrap();
    state["input"]["turn_id"] = json!("turn");
    inbox.settled_input("102", state.clone()).unwrap();
    let digest = field(&receipt["received_files"][0], "sha256");
    let read = |fresh: &Value, target: Option<&Value>| {
        inbox.read_active_attachment(&cfg, &state["input"], "22", digest, 0, |id| match id {
            "102" => Ok(Some(fresh.clone())),
            "101" => Ok(target.cloned()),
            _ => panic!(),
        })
    };
    assert_eq!(read(&source, Some(&original)).unwrap()["data"], "YSxiCg==");
    assert!(read(&source, None).is_err());
    assert!(read(&source, Some(&owner("101", "edited"))).is_err());
    let mut wrong = source.clone();
    wrong["attachments"][0]["url"] =
        json!("https://cdn.discordapp.com/attachments/401/22/data.csv");
    assert!(read(&wrong, Some(&original)).is_err());
    source["message_reference"]["message_id"] = json!("100");
    assert!(read(&source, Some(&original)).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

struct Other {
    inbox: RefCell<Inbox>,
    original: Value,
    unavailable: Cell<bool>,
    lose_receipt: Cell<bool>,
}

impl PersonalTargets for Other {
    fn locate(&self, _: &Inbox, id: &str) -> io::Result<Option<(String, Value)>> {
        Ok(self
            .inbox
            .borrow()
            .reply_original(id)?
            .map(|target| ("codex".to_owned(), target)))
    }
    fn admit(&self, slot: &str, source: &Value, target: &Value) -> io::Result<Option<Value>> {
        assert_eq!(slot, "codex");
        if self.unavailable.get() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let receipt = self.inbox.borrow_mut().admit_routed(
            source,
            target,
            |id| {
                Ok(Some(if id == source["id"] {
                    source.clone()
                } else {
                    self.original.clone()
                }))
            },
            |_| false,
        )?;
        if self.lose_receipt.replace(false) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(receipt)
    }
    fn withdraw(&self, slot: &str, id: &str) -> io::Result<()> {
        assert_eq!(slot, "codex");
        self.inbox.borrow_mut().withdraw(id)
    }
    fn observe(&self, _: &mut Inbox, msg: &Value, via: Observation) -> io::Result<()> {
        self.inbox.borrow_mut().observe(msg, via).map(drop)
    }
}

#[test]
fn cross_slot_handoff_is_exact_across_a_crash_on_either_side_and_repeated_delete() {
    let (dir, cfg, mut primary) = fixture();
    primary.enable_replies("100").unwrap();
    let slot_dir = dir.join("v-c");
    runtime::private_dir(&slot_dir).unwrap();
    let mut chosen = cfg.clone();
    chosen.0["discussion_slot"] = json!("codex");
    let mut slot = Inbox::open(&slot_dir, &chosen).unwrap();
    slot.enable_replies(primary.replies_floor().unwrap())
        .unwrap();
    let original = bot(&mut slot, "101");
    let other = Other {
        inbox: RefCell::new(slot),
        original,
        unavailable: Cell::new(true),
        lose_receipt: Cell::new(true),
    };
    let source = reply("102", "101");
    let event = json!({"t":"MESSAGE_CREATE","d":source});
    let ingest = |inbox: &mut Inbox| {
        service::ingest_routed(
            &cfg,
            inbox,
            &event,
            |id| {
                assert_eq!(id, "102");
                Ok(Some(source.clone()))
            },
            &other,
        )
    };
    ingest(&mut primary).unwrap();
    assert_eq!(primary.cursor(), Some("102"));
    assert_eq!(primary.pending_routes(), ["102"]);
    assert_eq!(primary.pending_count(), 0);
    assert_eq!(other.inbox.borrow().pending_count(), 0);
    other.unavailable.set(false);
    let mut primary = Inbox::open(&dir, &cfg).unwrap();
    ingest(&mut primary).unwrap();
    assert_eq!(primary.pending_routes(), ["102"]);
    assert_eq!(other.inbox.borrow().pending_count(), 1);
    let prior = other.inbox.borrow().message("102").clone();
    assert_ne!(
        prior["operation_id"],
        primary.admission_operation("102").unwrap()
    );
    let mut primary = Inbox::open(&dir, &cfg).unwrap();
    *other.inbox.borrow_mut() = Inbox::open(&slot_dir, &chosen).unwrap();
    service::repair(
        &mut primary,
        |_| Ok(vec![source.clone()]),
        |_| panic!(),
        &other,
    )
    .unwrap();
    ingest(&mut primary).unwrap();
    assert_eq!(primary.cursor(), Some("102"));
    assert!(primary.message("102").is_null());
    assert!(primary.pending_routes().is_empty());
    assert_eq!(other.inbox.borrow().message("102"), &prior);
    assert_eq!(
        primary.data["reply_routes"]["102"]["revision"],
        prior["revision"]
    );
    let deletion = json!({"t":"MESSAGE_DELETE","d":{"channel_id":"400","id":"102"}});
    for _ in 0..2 {
        service::ingest_routed(&cfg, &mut primary, &deletion, |_| panic!(), &other).unwrap()
    }
    ingest(&mut primary).unwrap();
    assert_eq!(other.inbox.borrow().message("102")["state"], "withdrawn");
    assert_eq!(primary.data["reply_routes"]["102"]["state"], "withdrawn");
    std::fs::remove_dir_all(dir).unwrap();
}

struct MissingIndex;
impl PersonalTargets for MissingIndex {
    fn locate(&self, _: &Inbox, _: &str) -> io::Result<Option<(String, Value)>> {
        Err(io::ErrorKind::TimedOut.into())
    }
    fn admit(&self, _: &str, _: &Value, _: &Value) -> io::Result<Option<Value>> {
        panic!()
    }
    fn withdraw(&self, _: &str, _: &str) -> io::Result<()> {
        panic!()
    }
    fn observe(&self, _: &mut Inbox, _: &Value, _: Observation) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn unresolved_index_survives_restart_and_holds_the_cursor_before_exhaustion() {
    let (dir, cfg, mut inbox) = fixture();
    let original = owner("101", "prior");
    inbox.admit(&original).unwrap();
    inbox.enable_replies("101").unwrap();
    let ingest = |inbox: &mut Inbox, id: u64| {
        let source = reply(&id.to_string(), "101");
        service::ingest_routed(
            &cfg,
            inbox,
            &json!({"t":"MESSAGE_CREATE","d":source}),
            |_| Ok(Some(source.clone())),
            &MissingIndex,
        )
    };
    ingest(&mut inbox, 102).unwrap();
    assert_eq!(inbox.cursor(), Some("102"));
    assert!(inbox.message("102").is_null());
    assert_eq!(inbox.pending_routes(), ["102"]);
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    inbox
        .retry_personal(
            |id| {
                Ok(Some(if id == "102" {
                    reply("102", "101")
                } else {
                    original.clone()
                }))
            },
            &(),
            &mut None,
        )
        .unwrap();
    assert_eq!(inbox.message("102")["text"], "yes");
    assert!(inbox.pending_routes().is_empty());
    let mut next = inbox.data.clone();
    for n in 103..103 + MAX_UNRESOLVED {
        next["reply_routes"][n.to_string()] = json!({"state":"locating","source_digest":"b".repeat(64),"target":{"message_id":"101"}});
    }
    inbox.save(next).unwrap();
    assert!(ingest(&mut inbox, 500).is_err());
    assert_eq!(inbox.cursor(), Some("102"));
    assert_eq!(inbox.pending_routes().len(), MAX_UNRESOLVED);
    assert!(inbox.message("500").is_null());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn uncertain_primary_pin_stops_handoff_before_the_target_writer() {
    let (dir, cfg, mut inbox) = fixture();
    inbox.enable_replies("100").unwrap();
    let slot_dir = dir.join("v-c");
    runtime::private_dir(&slot_dir).unwrap();
    let mut chosen = cfg.clone();
    chosen.0["discussion_slot"] = json!("codex");
    let mut slot = Inbox::open(&slot_dir, &chosen).unwrap();
    slot.enable_replies("100").unwrap();
    let original = bot(&mut slot, "101");
    let other = Other {
        inbox: RefCell::new(slot),
        original,
        unavailable: Cell::new(false),
        lose_receipt: Cell::new(false),
    };
    let source = reply("102", "101");
    inbox.fail_after_commit = true;
    assert!(inbox.route_personal(&source, |_| panic!(), &other).is_err());
    assert!(inbox.ensure_healthy().is_err());
    assert_eq!(other.inbox.borrow().pending_count(), 0);
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    assert_eq!(inbox.pending_routes(), ["102"]);
    inbox
        .retry_personal(|_| Ok(Some(source.clone())), &other, &mut None)
        .unwrap();
    assert_eq!(other.inbox.borrow().pending_count(), 1);
    assert!(inbox.pending_routes().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn old_pending_replies_use_exact_reads_after_a_single_page_covers_the_frontier() {
    let (dir, cfg, mut inbox) = fixture();
    inbox.enable_replies("100").unwrap();
    let original = bot(&mut inbox, "101");
    let source = reply("102", "101");
    inbox
        .admit_personal(&source, |_| Ok(Some(original.clone())))
        .unwrap()
        .unwrap();
    inbox.checkpoint("2000").unwrap();
    let page = |before: &str| {
        assert_eq!(before, "");
        Ok((1902..=2001)
            .rev()
            .map(|n| json!({"id":n.to_string(),"author":{"id":"777"},"channel_id":"400"}))
            .collect())
    };
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    assert!(
        service::repair(
            &mut inbox,
            page,
            |id| {
                if id == "102" {
                    Ok(Some(source.clone()))
                } else {
                    Err(io::ErrorKind::TimedOut.into())
                }
            },
            &()
        )
        .is_err()
    );
    assert_eq!(inbox.cursor(), Some("2000"));
    assert_eq!(inbox.pending_count(), 1);
    let mut reads = Vec::new();
    service::repair(
        &mut inbox,
        page,
        |id| {
            reads.push(id.to_owned());
            Ok(Some(if id == "102" {
                source.clone()
            } else {
                original.clone()
            }))
        },
        &(),
    )
    .unwrap();
    assert_eq!(reads, ["102", "101"]);
    assert_eq!(inbox.cursor(), Some("2001"));
    assert_eq!(inbox.pending_count(), 1);
    service::repair(
        &mut inbox,
        page,
        |id| {
            assert_eq!(id, "102");
            Ok(None)
        },
        &(),
    )
    .unwrap();
    assert_eq!(inbox.message("102")["state"], "withdrawn");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn live_reply_can_recover_exact_outbox_evidence_before_gateway_echo() {
    let (dir, cfg, mut inbox) = fixture();
    inbox.enable_replies("100").unwrap();
    let (nonce, proof) = fixture_publication("posted first");
    inbox
        .prepare_publication(&nonce, proof, Value::Null)
        .unwrap();
    inbox.publication_state(&nonce, "sending", None).unwrap();
    let original = json!({"id":"101","type":0,"channel_id":"400","author":{"id":"200","bot":true},
        "content":"posted first","attachments":[],"nonce":nonce});
    let source = reply("102", "101");
    service::ingest(
        &cfg,
        &mut inbox,
        &json!({"t":"MESSAGE_CREATE","d":source}),
        |id| {
            Ok(Some(if id == "102" {
                source.clone()
            } else {
                original.clone()
            }))
        },
    )
    .unwrap();
    assert_eq!(inbox.message("102")["reply_target"]["kind"], "publication");
    assert_eq!(inbox.publication(&nonce)["state"], "sent");
    service::ingest(
        &cfg,
        &mut inbox,
        &json!({"t":"MESSAGE_CREATE","d":original}),
        |_| panic!(),
    )
    .unwrap();
    assert_eq!(inbox.pending_count(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

fn selected_fixture() -> (PathBuf, Config, Inbox, Other) {
    use std::os::unix::fs::MetadataExt;
    let (dir, mut cfg, mut primary) = fixture();
    primary.enable_replies("100").unwrap();
    let child = dir.join("v-c");
    runtime::private_dir(&child).unwrap();
    cfg.0["discussion_slot"] = json!("codex");
    cfg.0["enabled"] = json!(true);
    let mut selected = Inbox::open(&child, &cfg).unwrap();
    selected.enable_replies("100").unwrap();
    let p = std::fs::metadata(&dir).unwrap();
    let d = std::fs::metadata(&child).unwrap();
    runtime::write_json(
        &dir.join("v-c.id"),
        &json!({"version":1,"identity":selected.data["identity"],
        "parent":[p.dev(),p.ino()],"directory":[d.dev(),d.ino()]}),
    )
    .unwrap();
    let original = bot(&mut selected, "101");
    let other = Other {
        inbox: RefCell::new(selected),
        original,
        unavailable: Cell::new(false),
        lose_receipt: Cell::new(false),
    };
    (dir, cfg, primary, other)
}

#[test]
fn selected_history_checks_old_reply_and_original_and_distinguishes_missing_from_offline() {
    let (dir, cfg, mut primary, other) = selected_fixture();
    let source = reply("102", "101");
    primary
        .route_personal(&source, |_| panic!(), &other)
        .unwrap()
        .unwrap();
    primary.checkpoint("2000").unwrap();
    let mut selected = Inbox::open(&dir.join("v-c"), &cfg).unwrap();
    let reads = RefCell::new(Vec::new());
    assert!(
        selected
            .repair_selected(|id| {
                reads.borrow_mut().push(id.to_owned());
                match id {
                    "102" => Ok(Some(source.clone())),
                    "101" => Err(io::ErrorKind::TimedOut.into()),
                    _ => panic!(),
                }
            })
            .is_err()
    );
    assert_eq!(reads.borrow().as_slice(), ["102", "101"]);
    assert_eq!(selected.message("102")["state"], "prepared");
    selected
        .repair_selected(|id| Ok((id == "102").then(|| source.clone())))
        .unwrap();
    assert_eq!(selected.message("102")["state"], "withdrawn");
    assert_eq!(primary.cursor(), Some("2000"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn changed_cancelled_edit_is_repaired_only_after_primary_repins_it() {
    use crate::discord::receipt::queue::{Outcome, Tickets};
    let (dir, cfg, mut primary, other) = selected_fixture();
    let mut source = reply("102", "101");
    let old = primary
        .route_personal(&source, |_| panic!(), &other)
        .unwrap()
        .unwrap();
    let mut tickets = Tickets::default();
    let view = tickets
        .snapshot(&other.inbox.borrow(), &cfg, "codex", "grant")
        .unwrap();
    let code = view.items[0].code.as_ref().unwrap();
    assert_eq!(
        tickets
            .cancel(
                &mut other.inbox.borrow_mut(),
                &cfg,
                ("codex", "grant"),
                code,
                |id| Ok(Some(if id == "102" {
                    source.clone()
                } else {
                    other.original.clone()
                })),
                || Ok(())
            )
            .unwrap(),
        Outcome::Cancelled
    );
    primary.checkpoint("2000").unwrap();
    let targets: Option<crate::discord::controls::Personal> = None;
    assert_eq!(targets.pending(&primary).unwrap(), ["102"]);
    source["edited_timestamp"] = json!("2026-12-19T19:35:22Z");
    source["content"] = json!("new revision");
    let current = |id: &str| {
        Ok(Some(if id == "102" {
            source.clone()
        } else {
            other.original.clone()
        }))
    };
    assert_eq!(
        other
            .inbox
            .borrow_mut()
            .repair_selected(current)
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(other.inbox.borrow().message("102")["state"], "cancelled");
    let recent = owner("2001", "other work");
    service::repair(
        &mut primary,
        |_| Ok(vec![recent.clone()]),
        current,
        &targets,
    )
    .unwrap();
    assert_eq!(primary.pending_routes(), ["102"]);
    assert_eq!(primary.message("2001")["state"], "prepared");
    primary.retry_personal(current, &other, &mut None).unwrap();
    other.inbox.borrow_mut().repair_selected(current).unwrap();
    let selected = other.inbox.borrow();
    assert_eq!(selected.message("102")["state"], "prepared");
    assert_eq!(
        selected.message("102")["last_cancelled"]["revision"],
        old["revision"]
    );
    assert_eq!(
        selected.message("102")["revision"],
        primary.data["reply_routes"]["102"]["revision"]
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unavailable_slot_never_withdraws_a_committed_but_unacknowledged_reply() {
    let (dir, _, mut primary, other) = selected_fixture();
    let source = reply("102", "101");
    other.lose_receipt.set(true);
    primary
        .route_personal(&source, |_| panic!(), &other)
        .unwrap();
    let exact = other.inbox.borrow().message("102").clone();
    let targets: Option<crate::discord::controls::Personal> = None;
    let current = |id: &str| {
        Ok(Some(if id == "102" {
            source.clone()
        } else {
            other.original.clone()
        }))
    };
    primary
        .retry_personal(current, &targets, &mut None)
        .unwrap();
    assert_eq!(primary.pending_routes(), ["102"]);
    std::fs::rename(dir.join("v-c"), dir.join("held")).unwrap();
    primary
        .retry_personal(current, &targets, &mut None)
        .unwrap();
    assert_eq!(primary.pending_routes(), ["102"]);
    std::fs::rename(dir.join("held"), dir.join("v-c")).unwrap();
    primary.retry_personal(current, &other, &mut None).unwrap();
    assert_eq!(primary.data["reply_routes"]["102"]["state"], "admitted");
    assert_eq!(*other.inbox.borrow().message("102"), exact);
    assert!(primary.message("102").is_null());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn only_matching_nonces_pin_a_selected_echo_until_the_writer_confirms_it() {
    for gateway_delete in [false, true] {
        let (dir, _, mut primary, other) = selected_fixture();
        let mut next = other.inbox.borrow().data.clone();
        let nonce = field(&other.original, "nonce");
        let row = next["outbox"][nonce].as_object_mut().unwrap();
        row.shift_remove("message_id");
        row.shift_remove("rest_acknowledged");
        row.shift_remove("reply_digest");
        row.insert("state".into(), json!("uncertain"));
        other.inbox.borrow_mut().save(next).unwrap();
        let targets: Option<crate::discord::controls::Personal> = None;
        let mut unrelated = other.original.clone();
        unrelated["nonce"] = json!("f".repeat(24));
        targets
            .observe(&mut primary, &unrelated, Observation::Gateway)
            .unwrap();
        assert!(primary.pending_routes().is_empty());
        targets
            .observe(&mut primary, &other.original, Observation::Gateway)
            .unwrap();
        assert_eq!(primary.pending_routes(), ["101"]);
        assert_eq!(primary.data["reply_routes"]["101"]["slot"], "codex");
        assert_eq!(primary.data["reply_routes"]["101"]["nonce"], nonce);
        let mut fresh = other.original.clone();
        fresh.as_object_mut().unwrap().shift_remove("nonce");
        primary
            .retry_personal(|_| Ok(Some(fresh.clone())), &targets, &mut None)
            .unwrap();
        primary
            .retry_personal(|_| Ok(None), &targets, &mut None)
            .unwrap();
        primary.withdraw_personal("101", &targets).unwrap();
        assert_eq!(primary.pending_routes(), ["101"]);
        assert!(
            other
                .inbox
                .borrow_mut()
                .observe(&other.original, Observation::History)
                .unwrap()
        );
        if gateway_delete {
            primary.withdraw_personal("101", &targets).unwrap();
        } else {
            let mut reads = 0;
            primary
                .retry_personal(
                    |_| {
                        reads += 1;
                        Ok(None)
                    },
                    &targets,
                    &mut None,
                )
                .unwrap();
            assert_eq!(reads, 0);
        }
        assert!(primary.pending_routes().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn secondary_steering_reply_preserves_the_choice_operation_and_reports_once_after_lost_ack() {
    struct Choice {
        target: Value,
        receipt: Value,
        lost: Cell<bool>,
    }
    impl PersonalTargets for Choice {
        fn locate(&self, _: &Inbox, id: &str) -> io::Result<Option<(String, Value)>> {
            assert_eq!(id, "501");
            Ok(Some(("codex".to_owned(), self.target.clone())))
        }
        fn admit(&self, slot: &str, source: &Value, target: &Value) -> io::Result<Option<Value>> {
            assert_eq!(slot, "codex");
            assert_eq!(target, &self.target);
            if source["content"] != "choice 1" {
                return Ok(None);
            }
            if self.lost.replace(false) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(Some(self.receipt.clone()))
        }
        fn withdraw(&self, _: &str, _: &str) -> io::Result<()> {
            panic!()
        }
        fn observe(&self, _: &mut Inbox, _: &Value, _: Observation) -> io::Result<()> {
            panic!()
        }
    }
    for edited in [false, true] {
        let (dir, mut cfg, mut primary, other) = selected_fixture();
        cfg.0
            .as_object_mut()
            .unwrap()
            .shift_remove("discussion_slot");
        let target = json!({"message_id":"501","kind":"reserved","identity":other.inbox.borrow().data["identity"],"digest":null});
        let answer = json!({"version":1,"source":"reply","id":"603","card":"501","option":1,"nonce":"a".repeat(24),"proof_digest":"b".repeat(64)});
        let revision = hash(&answer).unwrap();
        let op = format!("choice_{revision}");
        let receipt = json!({"operation_id":op,"revision":revision,"decision_origin":answer});
        {
            let mut writer = other.inbox.borrow_mut();
            let mut next = writer.data.clone();
            next["decisions"][field(&answer, "nonce")] =
                json!({"state":"recorded","answer":answer,"answer_id":op});
            next["messages"][&op] = receipt.clone();
            next["messages"][&op]["state"] = json!("prepared");
            writer.save(next).unwrap();
        }
        let other = Choice {
            target,
            receipt,
            lost: Cell::new(true),
        };
        let mut source = reply("603", "501");
        source["content"] = json!("choice 1");
        primary
            .route_personal(&source, |_| panic!(), &other)
            .unwrap();
        assert_eq!(primary.pending_routes(), ["603"]);
        let mut primary = Inbox::open(&dir, &cfg).unwrap();
        primary
            .retry_personal(|_| Ok(Some(source.clone())), &other, &mut None)
            .unwrap();
        let mut primary = Inbox::open(&dir, &cfg).unwrap();
        let pin = &primary.data["reply_routes"]["603"];
        assert_eq!(pin["state"], "answered");
        assert_eq!(pin["operation_id"], op);
        assert_eq!(pin["revision"], revision);
        assert_eq!(pin["decision_origin"], answer);
        if edited {
            let mut changed = source.clone();
            changed["content"] = json!("choice 2");
            changed["edited_timestamp"] = json!("2026-12-19T20:33:00Z");
            primary
                .route_personal(&changed, |_| panic!(), &other)
                .unwrap();
        }
        assert_eq!(
            primary.take_reply_acknowledgement().unwrap().as_deref(),
            (!edited).then_some("603")
        );
        primary
            .route_personal(&source, |_| panic!(), &other)
            .unwrap();
        assert!(primary.take_reply_acknowledgement().unwrap().is_none());
        let wrong = reply("604", "501");
        primary
            .route_personal(&wrong, |_| panic!(), &other)
            .unwrap();
        assert_eq!(
            primary.take_reply_guidance().unwrap().as_deref(),
            Some("604")
        );
        primary
            .route_personal(&wrong, |_| panic!(), &other)
            .unwrap();
        assert!(primary.take_reply_guidance().unwrap().is_none());
        assert_eq!(primary.pending_count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn refused_primary_card_reply_is_terminal_before_the_grant_recovers() {
    let (dir, mut cfg, mut inbox) = fixture();
    let root = dir.canonicalize().unwrap();
    let enrollment = json!({"version":1,"enabled":true,"name":"Fixture","manager_cli":"codex",
        "token_file":root.join("unused"),"work_dir":root,"supervisor":{"state_dir":root,"lock":root.join("lock"),"log":root.join("log")}});
    cfg.0
        .as_object_mut()
        .unwrap()
        .extend(enrollment.as_object().unwrap().clone());
    runtime::write_json(&dir.join("config.json"), &cfg.0).unwrap();
    runtime::write_json(&dir.join(".rust-offline-owner.json"), &json!("fixture")).unwrap();
    runtime::write_json(
        &dir.join("discord-enrollments-v1.json"),
        &json!({"fixture":{"directory":root,
        "application_id":"200","owner_id":"300","supervisor_socket":"/fixture/supervisor"}}),
    )
    .unwrap();
    assert!(
        crate::discord::controls::registration::presentation_generation(&dir, &cfg)
            .unwrap()
            .is_none()
    );
    inbox.enable_replies("100").unwrap();
    let mut next = inbox.data.clone();
    next["decisions"]["retained"] = json!({"state":"retired","message_id":"101","revision":1,
        "task":"a".repeat(64),"scope":"b".repeat(64)});
    inbox.save(next).unwrap();
    let card = json!({"id":"101","channel_id":"400","type":0,"author":{"id":"200","bot":true},"attachments":[],"content":"choose"});
    let mut source = reply("102", "101");
    source["content"] = json!("choice 1");
    let current = |id: &str| {
        Ok(Some(if id == "102" {
            source.clone()
        } else {
            card.clone()
        }))
    };
    assert!(
        inbox
            .route_personal(&source, current, &())
            .unwrap()
            .is_none()
    );
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    let pin = &inbox.data["reply_routes"]["102"];
    assert_eq!(pin["state"], "refused");
    assert_eq!(pin["source_digest"], source_digest(&source).unwrap());
    assert_eq!(pin["target"]["message_id"], "101");
    assert_eq!(inbox.take_reply_guidance().unwrap().as_deref(), Some("102"));
    let mut inbox = Inbox::open(&dir, &cfg).unwrap();
    let replay = |_: &str| panic!("a refused choice must not attempt authorization again");
    inbox.admit_personal(&source, replay).unwrap();
    let new = owner("103", "new work");
    service::repair(
        &mut inbox,
        |_| Ok(vec![source.clone(), new.clone()]),
        replay,
        &(),
    )
    .unwrap();
    assert_eq!(inbox.cursor(), Some("103"));
    assert!(inbox.message("102").is_null());
    assert!(inbox.take_reply_guidance().unwrap().is_none());
    assert!(inbox.take_reply_acknowledgement().unwrap().is_none());
    assert_eq!(inbox.message("103")["state"], "prepared");
    let mut later = source.clone();
    later["id"] = json!("104");
    inbox
        .route_personal(
            &later,
            |id| {
                Ok(Some(if id == "104" {
                    later.clone()
                } else {
                    card.clone()
                }))
            },
            &(),
        )
        .unwrap();
    assert_eq!(inbox.take_reply_guidance().unwrap().as_deref(), Some("104"));
    std::fs::remove_dir_all(dir).unwrap();
}
