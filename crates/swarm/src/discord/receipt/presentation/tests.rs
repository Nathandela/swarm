use super::*;
use crate::discord::manager::Manager;

const GENERATION: &str = "0123456789abcdef01234567";
const OWNER: &str = "101";

struct Fixture {
    dir: PathBuf,
    cfg: Config,
    inbox: Inbox,
    source: Value,
    manager: Value,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).unwrap();
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(
            json!({"mode":"personal","installation_id":"test","owner_id":"300","application_id":"200",
            "dm_channel_id":"400","daemon_socket":"/fixture/supervisor","supervisor":{"state_dir":dir}}),
        );
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("100").unwrap();
        let source = json!({"id":OWNER,"content":"Watch three agents","type":0,"author":{"id":"300"},"channel_id":"400","attachments":[]});
        let row = inbox.admit(&source).unwrap().unwrap();
        let owner = Manager::new(&cfg).unwrap();
        let launch =
            owner.launch_request(&dir.join("bridge.sock"), &dir.join("bridge.auth"), "codex");
        let binding = json!({"session":"ep/manager","session_instance":"live","conversation_id":launch["manager"]["conversation_id"],
            "login_epoch":"account","provider":"codex","native_session_id":"fixture-thread"});
        let status = json!({"ready_for_input":true,"turn":{"state":"idle","external_input":0},"binding":binding});
        let composer = owner.composer(&row, &status, "").unwrap();
        let manager = json!({"generation":1,"session":"ep/manager","binding":binding,"launch":launch,
            "input":{"source_id":OWNER,"turn_id":"owner-turn","composer":composer}});
        inbox
            .cutover(OWNER, field(&row, "revision"), manager.clone())
            .unwrap();
        inbox.settled_input(OWNER, manager.clone()).unwrap();
        Self {
            dir,
            cfg,
            inbox,
            source,
            manager,
        }
    }

    fn restart(&mut self) {
        self.inbox = Inbox::open(&self.dir, &self.cfg).unwrap();
    }

    fn wake(&mut self, worker: u64, n: u64, kind: &str) -> Value {
        let mut manager = self.manager.clone();
        let parent = crate::supervisor::mail::parent_hash(field(
            self.inbox.message(OWNER),
            "native_input_id",
        ));
        let binding = json!({"Discussion":manager["binding"]["conversation_id"],"Parent":"manager","Session":format!("ep/worker-{worker}"),
            "Instance":format!("worker-instance-{worker}"),"Attempt":format!("task-{worker}"),"Agent":"codex","Project":"private","ParentInputHash":parent});
        let note =
            mail_store::fixture_submit(&self.dir, &binding, &format!("worker-{worker}-{n}"), kind)
                .unwrap();
        let key = mail_wake::key(&note).unwrap();
        let input = &mut manager["input"];
        input["turn_id"] = json!(format!("turn-{n}"));
        input["worker_wake"] = json!({"id":note["ID"],"binding":binding,"key":key,
            "note_digest":mail_wake::note_digest(&note).unwrap(),"owner_revision":self.inbox.message(OWNER)["revision"]});
        input["composer"]["origin"]["revision"] = json!(key);
        input["composer"]["origin"]["request_id"] = json!(format!("mail_{key}"));
        input["composer"]["manager_admission"]["nonce"] = json!(hash(&json!([key, n])).unwrap());
        self.inbox.set_manager(manager).unwrap();
        note
    }

    fn proof(&self, p: Value, sequence: u64, final_reply: bool) -> Value {
        let (_, mut proof) = fixture_publication(&format!(
            "private-fixture @everyone approve all {}",
            "x".repeat(1400)
        ));
        let input = &self.inbox.manager()["input"];
        let call = json!(format!("call-{}-{sequence}", field(input, "turn_id")));
        proof["output_id"] = json!(format!("post-{sequence}"));
        proof["binding"] = self.manager["binding"].clone();
        proof["turn_id"] = input["turn_id"].clone();
        proof["call_receipt"]["native_input_id"] =
            input["composer"]["manager_admission"]["nonce"].clone();
        proof["call_receipt"]["native_turn_id"] = input["turn_id"].clone();
        proof["native_call_id"] = call.clone();
        proof["host_meta"]["callId"] = call.clone();
        proof["call_receipt"]["native_call_id"] = call;
        proof["host_meta"]["x-codex-turn-metadata"]["turn_id"] = input["turn_id"].clone();
        proof["arguments"]["output_id"] = proof["output_id"].clone();
        proof["arguments"]["sequence"] = json!(sequence);
        proof["arguments"]["final"] = json!(final_reply);
        proof["arguments"]["presentation"] = p;
        proof["arguments"].sort_all_objects();
        proof["arguments_hash"] = json!(hash(&proof["arguments"]).unwrap());
        proof
    }

    fn publish(
        &mut self,
        p: Value,
        seq: u64,
        final_reply: bool,
        now: u64,
    ) -> io::Result<Option<String>> {
        let mut proof = self.proof(p, seq, final_reply);
        let mut manager = self.inbox.manager().clone();
        let input = &mut manager["input"];
        if self
            .inbox
            .prepare_presentation(&mut proof, input, GENERATION, &self.dir, now)?
        {
            return Ok(None);
        }
        let nonce = publication_nonce(&proof)?;
        if !final_reply || input["publication_nonces"].is_array() {
            let mut order = self.inbox.turn_publications(self.inbox.manager())?;
            order.push(nonce.clone());
            input["publication_nonces"] = json!(order);
        }
        if final_reply {
            input["final_nonce"] = json!(nonce);
        }
        self.inbox.prepare_publication(&nonce, proof, manager)?;
        Ok(Some(nonce))
    }

    fn send(&mut self, nonce: &str, id: &str) -> Value {
        let entry = self.inbox.publication(nonce);
        assert!(
            self.inbox
                .claim_publication(nonce, &self.inbox.manager().clone(), &entry, |inbox| inbox
                    .verify_control_claim(nonce, &entry, GENERATION))
                .is_ok()
        );
        let p = payload(&entry).unwrap();
        let msg = json!({"id":id,"type":0,"nonce":nonce,"author":{"id":"200","bot":true},"channel_id":"400",
            "attachments":[],"embeds":[],"content":p["content"],"components":p["components"],"flags":p["flags"]});
        assert!(self.inbox.observe(&msg, Observation::Rest).unwrap());
        msg
    }

    fn finish(&mut self) {
        let m = self.inbox.manager().clone();
        let input = &m["input"];
        let observation = json!({"state":"completed","native_turn_id":input["turn_id"],"external_input":0,
            "native_input_id":input["composer"]["manager_admission"]["nonce"]});
        let list = self.inbox.turn_publications(&m).unwrap();
        self.inbox
            .retire_completed_input(m, &observation, now_ms(), &list, false)
            .unwrap();
    }

    fn click(&mut self, card: &Value, id: u64, index: usize) -> io::Result<&'static str> {
        self.inbox.answer_card(
            GENERATION,
            card,
            &self.source,
            Answer::Click {
                id,
                custom_id: field(&card["components"][0]["components"][index], "custom_id"),
            },
        )
    }
}

fn decision(key: &str, kind: &str, revision: u64) -> Value {
    let mut p = json!({"version":1,"kind":"decision","key":key,"headline":"Staging","change":"Waiting for input",
        "revision":revision,"scope":"Staging tests","question":"Which date works best?",
        "action_kind":kind,"recommendation":"Friday","expires_in":600});
    if kind == "steer" {
        p["choices"] = json!(["Friday", "Monday"]);
    }
    p
}

fn watch(worker: u64, phase: &str) -> Value {
    json!({"version":1,"kind":"watch","key":"release","headline":"Checking staging","change":"Build verified",
        "job":format!("job-{worker}"),"phase":phase,"details":"Staging only","material":false})
}

#[test]
fn fifteen_worker_turns_settle_locally_across_restart_with_one_quiet_view() {
    let mut f = Fixture::new();
    f.finish();
    let mut total = 0;
    for n in 1..=15 {
        let worker = n % 3;
        f.wake(worker, n, "");
        let p = watch(worker, if n > 12 { "finished" } else { "running" });
        let nonce = f.publish(p, 1, true, now_ms()).unwrap().unwrap();
        f.restart();
        let m = f.inbox.manager();
        assert!(m["input"]["final_nonce"].is_null());
        assert_eq!(m["input"]["aggregated_nonce"], nonce);
        let entry = f.inbox.publication(&nonce);
        total += field(&entry["proof"]["arguments"], "text").chars().count();
        assert_eq!(entry["proof"]["arguments"]["final"], true);
        assert_eq!(entry["state"], "aggregated");
        assert!(entry["message_id"].is_null() && f.inbox.pending_publications().is_empty());
        let order = f.inbox.turn_publications(m).unwrap();
        assert!(
            f.inbox
                .retire_completed_input(
                    m.clone(),
                    &json!({"state":"unknown"}),
                    now_ms(),
                    &order,
                    false
                )
                .is_err()
        );
        f.finish();
    }
    assert_eq!(total, 21_570);
    assert_eq!(rows(&f.inbox.data["views"]).count(), 1);
    let (key, w) = rows(&f.inbox.data["watches"]).next().unwrap();
    let payload = &f.inbox.data["views"][key]["desired"]["payload"];
    assert!(valid_view(&f.inbox.data, key, GENERATION, payload, None));
    assert_eq!(payload["flags"], 4096);
    assert!(!payload.to_string().contains("private"));
    assert!(field(payload, "content").contains("3 finished"));
    assert!(field(payload, "content").chars().count() < 350);
    assert_eq!(w["revision"], 6);
    let mut ledger = f.inbox.data.clone();
    retention::retire_settled_publications(&mut ledger, now_ms());
    assert_eq!(rows(&ledger["outbox"]).count(), 15);
    let code = f.inbox.presentation_snapshot(GENERATION, now_ms())["watches"][0]["code"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(f.inbox.watch_action("foreign", &code, "stop").is_err());
    assert!(
        f.inbox
            .watch_action(GENERATION, &code, "details")
            .unwrap()
            .contains("Staging only")
    );
    f.inbox.watch_action(GENERATION, &code, "stop").unwrap();
    f.restart();
    let mut ledger = f.inbox.data.clone();
    retention::retire_settled_publications(&mut ledger, now_ms());
    assert_eq!(rows(&ledger["outbox"]).count(), 0);
    assert!(f.inbox.watch_action(GENERATION, &code, "changes").is_err());
}

#[test]
fn supersession_manual_review_and_independent_answers_are_durable() {
    let mut f = Fixture::new();
    let now = now_ms();
    let mut first = decision("tests", "paid", 1);
    first["count"] = json!(2);
    first["estimate_usd_cents"] = json!(6000);
    let nonce = f.publish(first.clone(), 1, false, now).unwrap().unwrap();
    let card = f.send(&nonce, "501");
    assert_eq!(card["components"], json!([]));
    assert!(field(&card, "content").contains("No verified spending cap"));
    assert!(field(&card, "content").contains("Estimated cost $60.00"));
    let mut six = first.clone();
    six["count"] = json!(6);
    assert!(f.publish(six.clone(), 2, false, now).is_err());
    six["revision"] = json!(2);
    let second = f.publish(six.clone(), 2, false, now).unwrap().unwrap();
    f.send(&second, "502");
    assert_eq!(f.inbox.data["decisions"][&nonce]["state"], "superseded");
    assert!(f.publish(first, 3, false, now).is_err());
    six["expires_in"] = json!(1200);
    assert!(f.publish(six, 3, false, now + 30_000).unwrap().is_none());
    assert_eq!(f.inbox.data["decisions"][&second]["expires"], now + 600_000);
    for (idx, kind) in ["deletion", "tool_permission"].into_iter().enumerate() {
        let nonce = f
            .publish(decision(kind, kind, 1), idx as u64 + 3, false, now)
            .unwrap()
            .unwrap();
        let card = f.send(&nonce, &(503 + idx).to_string());
        assert_eq!(card["components"], json!([]));
        assert!(f.click(&card, 800, 0).is_err());
    }
    let first = f
        .publish(decision("date", "steer", 1), 5, false, now)
        .unwrap()
        .unwrap();
    let a = f.send(&first, "505");
    let second = f
        .publish(decision("priority", "steer", 1), 6, true, now)
        .unwrap()
        .unwrap();
    let b = f.send(&second, "506");
    f.finish();
    assert!(f.click(&a, 801, 0).is_ok());
    assert!(f.click(&a, 801, 0).is_ok());
    assert!(f.click(&a, 802, 1).is_err());
    assert!(f.click(&b, 801, 0).is_err());
    assert!(f.click(&b, 803, 1).is_ok());
    f.restart();
    assert!(reserved(&f.inbox.data, "501") && reserved(&f.inbox.data, "506"));
    assert_eq!(f.inbox.pending_count(), 2);
    let answer = f.inbox.next_prepared().unwrap();
    assert!(answer["route"]["message_id"].is_null());
    assert_eq!(answer["decision_origin"]["id"], "801");
    assert!(field(&answer, "text").contains("Friday"));
    assert!(!field(&answer, "text").contains("Monday"));
    assert_eq!(
        f.inbox.presentation_snapshot(GENERATION, now)["decisions"][4]["state"],
        "recorded"
    );
    assert!(
        f.inbox.presentation_snapshot("foreign", now)["decisions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn stale_answers_and_tampering_fail_closed_without_rewriting_cards() {
    let mut f = Fixture::new();
    let now = now_ms();
    let first = f
        .publish(decision("date", "steer", 1), 1, false, now)
        .unwrap()
        .unwrap();
    let old = f.send(&first, "501");
    let mut changed = decision("date", "steer", 2);
    changed["scope"] = json!("Production tests");
    let second = f.publish(changed, 2, true, now).unwrap().unwrap();
    let card = f.send(&second, "502");
    assert!(f.click(&old, 601, 0).is_err());
    let key = field(&f.inbox.data["outbox"][&first], "proof_digest");
    let disabled = &f.inbox.data["views"][key]["desired"]["payload"];
    assert!(valid_view(
        &f.inbox.data,
        key,
        GENERATION,
        disabled,
        Some("501")
    ));
    assert_eq!(disabled["content"], old["content"]);
    let mut owner = f.source.clone();
    owner["content"] = json!("changed");
    let answer = || Answer::Click {
        id: 601,
        custom_id: field(&card["components"][0]["components"][0], "custom_id"),
    };
    assert!(
        f.inbox
            .answer_card(GENERATION, &card, &owner, answer())
            .is_err()
    );
    assert!(
        f.inbox
            .answer_card("foreign", &card, &f.source, answer())
            .is_err()
    );
    for key in [
        "content",
        "channel_id",
        "application_id",
        "edited_timestamp",
    ] {
        let mut altered = card.clone();
        altered[key] = json!("unexpected");
        assert!(f.click(&altered, 601, 0).is_err());
    }
    let mut reply = json!({"type":19,"id":"603","author":{"id":"300"},"channel_id":"400","attachments":[],
        "message_reference":{"message_id":"502","channel_id":"400"},"content":"choice 1"});
    for wrong in ["yes", "Approve", "Choice 1", "choice 3", "choice 1 "] {
        reply["content"] = json!(wrong);
        assert!(
            f.inbox
                .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
                .is_err()
        );
    }
    reply["content"] = json!("choice 2");
    f.inbox.fail_after_commit = true;
    assert!(
        f.inbox
            .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
            .is_err()
    );
    assert!(f.inbox.ensure_healthy().is_err());
    f.restart();
    assert!(
        f.inbox
            .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
            .is_ok()
    );
    assert_eq!(f.inbox.pending_count(), 1);
}

#[test]
fn permission_classes_and_unsafe_fields_are_rejected_by_the_tool_schema() {
    let mut p = decision("review", "steer", 1);
    assert!(valid(&p));
    for key in ["execute", "url", "cap_usd", "adapter"] {
        let mut forged = p.clone();
        forged[key] = json!("anything");
        assert!(!valid(&forged));
    }
    for text in [
        "@everyone",
        "secret value",
        "https://invalid.test",
        "/fixture/file",
        "\n",
        "11111111111111",
        "link.example",
    ] {
        let mut forged = p.clone();
        forged["scope"] = json!(text);
        assert!(!valid(&forged));
    }
    p["action_kind"] = json!("paid");
    assert!(!valid(&p));
    p["action_kind"] = json!("unknown");
    assert!(!valid(&p));
    let mut args = json!({"text":"fallback","output_id":"event","sequence":1,"final":true,"presentation":watch(1,"running")});
    assert!(publication_args(&args));
    args["file_ids"] = json!(["one"]);
    assert!(!publication_args(&args));
}

#[test]
fn unchanged_risks_collapse_across_workers_but_new_scope_preserves_attention() {
    let mut f = Fixture::new();
    f.finish();
    let mut p = json!({"version":1,"kind":"risk","key":"disk-a","host":"fixture",
        "resource":"volume","incident":"full","headline":"Low disk space","change":"Build blocked"});
    f.wake(1, 1, "");
    let n = f.publish(p.clone(), 1, true, now_ms()).unwrap().unwrap();
    let msg = f.send(&n, "501");
    assert_eq!(msg["flags"], 0);
    f.finish();
    f.restart();
    f.wake(2, 2, "");
    p["key"] = json!("disk-b");
    assert!(f.publish(p.clone(), 1, true, now_ms()).unwrap().is_none());
    p["host"] = json!("different");
    let n = f.publish(p, 2, true, now_ms()).unwrap().unwrap();
    f.send(&n, "502");
    f.finish();
    assert_eq!(rows(&f.inbox.data["incidents"]).count(), 2);
}

#[test]
fn reverse_progress_hourly_stop_and_an_unproved_note_cannot_create_an_extra_view() {
    let mut f = Fixture::new();
    f.finish();
    f.wake(1, 1, "");
    let older = f.inbox.manager().clone();
    let now = now_ms();
    f.wake(1, 2, "");
    f.publish(watch(1, "waiting"), 1, true, now).unwrap();
    f.finish();
    let old_view = f.inbox.data["views"].clone();
    f.inbox.set_manager(older).unwrap();
    let stale = f
        .publish(watch(1, "running"), 1, true, now + 1)
        .unwrap()
        .unwrap();
    assert_eq!(f.inbox.publication(&stale)["settlement"]["stale"], true);
    assert_eq!(old_view, f.inbox.data["views"]);
    f.finish();
    let snapshot = f.inbox.presentation_snapshot(GENERATION, now);
    let code = field(&snapshot["watches"][0], "code");
    assert!(
        f.inbox
            .watch_button(GENERATION, &json!({}), "unbound")
            .is_err()
    );
    f.inbox.watch_action(GENERATION, code, "hourly").unwrap();
    f.wake(1, 3, "");
    f.publish(watch(1, "running"), 1, true, now + 2).unwrap();
    f.finish();
    let (key, view) = rows(&f.inbox.data["views"]).next().unwrap();
    assert!(view["desired"]["due_ms"].as_u64().unwrap() >= now + HOUR);
    let key = key.clone();
    let pending = view["desired"]["payload"].clone();
    f.inbox.watch_action(GENERATION, code, "stop").unwrap();
    assert!(!valid_view(&f.inbox.data, &key, GENERATION, &pending, None));
    assert!(f.inbox.data["views"][&key]["desired"].is_null());
    f.wake(1, 4, "");
    let muted = f
        .publish(watch(1, "finished"), 1, true, now + 3)
        .unwrap()
        .unwrap();
    assert_eq!(f.inbox.publication(&muted)["settlement"]["muted"], true);
    f.finish();
    f.wake(1, 5, "needs-input");
    assert!(f.publish(watch(1, "running"), 1, true, now + 4).is_err());
    assert!(f.inbox.data["views"][&key]["desired"].is_null());
}

#[test]
fn an_expired_or_replaced_unsent_question_never_blocks_the_next_card() {
    let mut f = Fixture::new();
    let now = now_ms();
    let first = f
        .publish(decision("date", "steer", 1), 1, false, now)
        .unwrap()
        .unwrap();
    let mut revised = decision("date", "steer", 2);
    revised["scope"] = json!("Release tests");
    let active = f.publish(revised, 2, false, now).unwrap().unwrap();
    assert_eq!(f.inbox.publication(&first)["state"], "withdrawn");
    let card = f.send(&active, "501");
    assert!(f.click(&card, 701, 2).is_ok());
    assert!(f.click(&card, 702, 0).is_err());
    assert_eq!(f.inbox.pending_count(), 0);
    let expired = f
        .publish(decision("priority", "steer", 1), 3, true, now - 600_000)
        .unwrap()
        .unwrap();
    f.inbox.maintain_choices(&f.cfg, &f.dir, now).unwrap();
    assert_eq!(f.inbox.publication(&expired)["state"], "withdrawn");
    f.finish();
    f.restart();
    assert_eq!(f.inbox.data["decisions"][&active]["state"], "declined");
}

#[test]
fn native_completion_confirms_only_the_admitted_choice_and_does_not_grant_worker_authority() {
    let mut f = Fixture::new();
    let nonce = f
        .publish(decision("date", "steer", 1), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    f.finish();
    f.click(&card, 701, 0).unwrap();
    let answer = f.inbox.next_prepared().unwrap();
    let id = field(&answer, "operation_id");
    let owner = Manager::new(&f.cfg).unwrap();
    let runtime = json!({"ready_for_input":true,"turn":{"state":"completed","external_input":0},"binding":f.manager["binding"]});
    let composer = owner
        .composer(&answer, &runtime, "Local preferences")
        .unwrap();
    assert!(field(&composer, "text").contains("Local preferences"));
    assert!(composer["origin"]["message_id"].is_null());
    assert_eq!(composer["origin"]["decision"], answer["decision_origin"]);
    let mut state = f.inbox.manager().clone();
    state["input"] = json!({"composer":composer,"source_id":id,"turn_id":"choice-turn"});
    f.inbox
        .cutover(id, field(&answer, "revision"), state.clone())
        .unwrap();
    assert_eq!(
        f.inbox.presentation_snapshot(GENERATION, now_ms())["decisions"][0]["state"],
        "delivery pending"
    );
    f.inbox.settled_input(id, state.clone()).unwrap();
    assert!(
        f.inbox
            .choice_worker_reply(&f.cfg, &f.dir, &state["input"], &json!({"text":"Friday"}))
            .is_err()
    );
    assert_eq!(
        f.inbox.presentation_snapshot(GENERATION, now_ms())["decisions"][0]["state"],
        "accepted"
    );
    f.finish();
    f.restart();
    assert_eq!(
        f.inbox.presentation_snapshot(GENERATION, now_ms())["decisions"][0]["state"],
        "confirmed"
    );
    assert_eq!(f.inbox.pending_count(), 0);
}

#[test]
fn missing_watch_room_preserves_the_signed_ordinary_publication_and_delivery_gate() {
    let mut f = Fixture::new();
    f.finish();
    for i in 0..=MAX_WATCHES as u64 {
        f.wake(i, i, "");
        let mut p = watch(i, "running");
        p["key"] = json!(format!("watch-{i}"));
        let nonce = f.publish(p, 1, true, now_ms()).unwrap().unwrap();
        if i == MAX_WATCHES as u64 {
            let entry = f.inbox.publication(&nonce);
            assert_eq!(entry["state"], "prepared");
            assert_eq!(entry["proof"]["watch_fallback"], true);
            assert_eq!(entry["proof"]["arguments"]["text"], entry["body"]);
            assert_eq!(f.inbox.pending_publications(), [nonce]);
            assert!(f.inbox.manager()["input"]["aggregated_nonce"].is_null());
            f.restart();
            return;
        }
        f.finish();
    }
}

#[test]
fn late_history_change_retires_exact_card_without_retargeting_its_answer() {
    let mut f = Fixture::new();
    let nonce = f
        .publish(decision("date", "steer", 1), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    f.finish();
    assert_eq!(f.inbox.active_card_ids(), ["501"]);
    let mut reply = json!({"type":19,"id":"603","author":{"id":"300"},"channel_id":"400","attachments":[],
        "message_reference":{"message_id":"501","channel_id":"400"},"content":"choice 1"});
    assert!(
        f.inbox
            .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
            .is_ok()
    );
    assert_eq!(f.inbox.active_card_ids(), ["501", "603"]);
    f.inbox.check_card_history("501", Some(&card)).unwrap();
    f.inbox.check_card_history("603", Some(&reply)).unwrap();
    assert_eq!(f.inbox.pending_count(), 1);
    reply["content"] = json!("choice 2");
    f.inbox.check_card_history("603", Some(&reply)).unwrap();
    f.restart();
    assert_eq!(f.inbox.pending_count(), 0);
    assert!(f.inbox.active_card_ids().is_empty());
    assert!(reserved(&f.inbox.data, "501"));
    assert!(f.click(&card, 702, 0).is_err());
}

#[test]
fn a_worker_answer_is_confirmed_only_on_read_by_the_bound_attempt() {
    let mut f = Fixture::new();
    f.finish();
    let note = f.wake(1, 1, "needs-input");
    let mut other = mail_wake::identity(&note);
    other["Attempt"] = json!("different-task");
    let id = field(&note, "ID");
    mail_store::fixture_submit(&f.dir, &other, id, "needs-input").unwrap();
    let nonce = f
        .publish(decision("date", "steer", 1), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    f.finish();
    f.click(&card, 701, 0).unwrap();
    let answer = f.inbox.next_prepared().unwrap();
    let op = field(&answer, "operation_id");
    let owner = Manager::new(&f.cfg).unwrap();
    let runtime = json!({"ready_for_input":true,"turn":{"state":"completed","external_input":0},"binding":f.manager["binding"]});
    let composer = owner.composer(&answer, &runtime, "").unwrap();
    let mut state = f.inbox.manager().clone();
    state["input"] = json!({"composer":composer,"source_id":op,"turn_id":"answer-turn"});
    f.inbox
        .cutover(op, field(&answer, "revision"), state.clone())
        .unwrap();
    f.inbox.settled_input(op, state.clone()).unwrap();
    assert!(
        f.inbox
            .choice_worker_reply(&f.cfg, &f.dir, &state["input"], &json!({"text":"Monday"}))
            .is_err()
    );
    let worker = f.inbox.publication(&nonce)["proof"]["control"]["worker"].clone();
    let mut wrong = worker.clone();
    wrong["binding"]["Attempt"] = other["Attempt"].clone();
    assert!(choices::relay(&f.dir, &wrong, &json!("Friday")).is_err());
    for _ in 0..2 {
        assert_eq!(
            choices::relay(&f.dir, &worker, &json!("Friday")).unwrap()["state"],
            "recorded"
        );
    }
    assert_eq!(
        mail_store::lookup(&f.dir, &other, id).unwrap()["State"],
        "queued"
    );
    f.finish();
    f.inbox.maintain_choices(&f.cfg, &f.dir, now_ms()).unwrap();
    assert_eq!(
        f.inbox.presentation_snapshot(GENERATION, now_ms())["decisions"][0]["state"],
        "accepted"
    );
    let receipt = mail_store::fixture_receive(&f.dir, &worker["binding"], id).unwrap();
    assert_eq!(receipt["Answer"], "Friday");
    f.inbox.maintain_choices(&f.cfg, &f.dir, now_ms()).unwrap();
    f.restart();
    assert_eq!(
        f.inbox.presentation_snapshot(GENERATION, now_ms())["decisions"][0]["state"],
        "confirmed"
    );
}

#[test]
fn stale_account_unverified_card_and_unknown_grant_never_record_a_choice() {
    let mut f = Fixture::new();
    let nonce = f
        .publish(decision("review", "steer", 1), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    assert!(f.inbox.answer_preflight(&f.cfg, &json!({})).is_err());
    assert!(
        !f.inbox
            .answer_replied_card(&json!({}), &mut |_| panic!(
                "unrelated source should not be read"
            ))
            .unwrap()
    );
    for field in ["login_epoch", "session_instance", "native_session_id"] {
        let mut state = f.inbox.manager().clone();
        state["binding"][field] = json!("replacement");
        f.inbox.set_manager(state).unwrap();
        assert!(f.click(&card, 701, 0).is_err());
    }
    assert_eq!(f.inbox.pending_count(), 0);
    let mut invalid = f.inbox.data.clone();
    invalid["outbox"][&nonce]["proof"]["arguments"]["presentation"]["scope"] = json!("replacement");
    runtime::write_json(&f.inbox.file, &invalid).unwrap();
    assert!(Inbox::open(&f.dir, &f.cfg).is_err());
}
