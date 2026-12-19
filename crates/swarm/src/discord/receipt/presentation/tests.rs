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
        Self::with_target(None)
    }

    fn with_target(target: Option<&Value>) -> Self {
        Self::build(target, false)
    }
    fn with_slot(slot: bool) -> Self {
        Self::build(None, slot)
    }
    fn build(target: Option<&Value>, slot: bool) -> Self {
        let dir = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(
            json!({"mode":"personal","installation_id":"test","owner_id":"300","application_id":"200",
            "dm_channel_id":"400","daemon_socket":"/fixture/supervisor","supervisor":{"state_dir":dir}}),
        );
        let cfg = if slot {
            let mut parent = cfg;
            parent.0["enabled"] = json!(true);
            parent.0["manager_cli"] = json!("codex");
            parent.0["project_access"] = json!("vm");
            parent.0["calls"] = json!({"mode":"personal-command"});
            crate::discord::controls::slots::select(&parent, "codex").unwrap()
        } else {
            cfg
        };
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox
            .checkpoint(if target.is_some() { "99" } else { "100" })
            .unwrap();
        let mut source = json!({"id":OWNER,"content":"Watch three agents","type":0,"author":{"id":"300"},"channel_id":"400","attachments":[]});
        if let Some(original) = target {
            inbox.admit(original).unwrap().unwrap();
            inbox.enable_replies("100").unwrap();
            source["type"] = json!(19);
            source["message_reference"] = json!({"channel_id":"400","message_id":"100"});
        }
        let row = if let Some(target) = target {
            inbox.admit_personal(&source, |_| Ok(Some(target.clone())))
        } else {
            inbox.admit(&source)
        }
        .unwrap()
        .unwrap();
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

    fn watch_action(&mut self, generation: &str, code: &str, mode: &str) -> io::Result<String> {
        self.inbox.watch_action(
            generation,
            code,
            mode,
            &self.cfg,
            |id| Ok((id == OWNER).then(|| self.source.clone())),
            || Ok(()),
        )
    }

    fn watch_button(&mut self, generation: &str, card: &Value, id: &str) -> io::Result<String> {
        self.inbox.watch_button(
            generation,
            card,
            id,
            &self.cfg,
            |id| Ok((id == OWNER).then(|| self.source.clone())),
            || Ok(()),
        )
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
    assert!(f.watch_action("foreign", &code, "stop").is_err());
    assert!(
        f.watch_action(GENERATION, &code, "details")
            .unwrap()
            .contains("Staging only")
    );
    f.watch_action(GENERATION, &code, "stop").unwrap();
    f.restart();
    let mut ledger = f.inbox.data.clone();
    retention::retire_settled_publications(&mut ledger, now_ms());
    assert_eq!(rows(&ledger["outbox"]).count(), 0);
    assert!(super::super::quiet_reply::silent_primary(&ledger, now_ms()).is_none());
    assert!(f.watch_action(GENERATION, &code, "changes").is_err());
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
    for label in ["Decline", "decline", "DECLINE", "dEcLiNe"] {
        let mut forged = p.clone();
        forged["choices"][0] = json!(label);
        assert!(!valid(&forged));
    }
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
    assert!(f.watch_button(GENERATION, &json!({}), "unbound").is_err());
    f.watch_action(GENERATION, code, "hourly").unwrap();
    f.wake(1, 3, "");
    f.publish(watch(1, "running"), 1, true, now + 2).unwrap();
    f.finish();
    let (key, view) = rows(&f.inbox.data["views"]).next().unwrap();
    assert!(view["desired"]["due_ms"].as_u64().unwrap() >= now + HOUR);
    let key = key.clone();
    let pending = view["desired"]["payload"].clone();
    f.watch_action(GENERATION, code, "stop").unwrap();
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
    let buttons = &card["components"][0]["components"];
    assert_eq!(buttons[0]["label"], "1 · Friday");
    assert_eq!(buttons[2]["label"], "Decline");
    assert_ne!(buttons[0]["style"], buttons[2]["style"]);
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
    let reply = json!({"type":19,"id":"701","author":{"id":"300"},"channel_id":"400","attachments":[],
        "message_reference":{"message_id":"501","channel_id":"400"},"content":"choice 1"});
    f.inbox
        .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
        .unwrap();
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
    let replay = recorded_reply(&f.inbox.data, &reply).unwrap().unwrap();
    assert_eq!(replay["operation_id"], id);
    assert_eq!(replay["revision"], answer["revision"]);
}

#[test]
fn missing_watch_room_preserves_the_signed_ordinary_publication_and_delivery_gate() {
    let mut f = Fixture::with_slot(true);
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
            assert_eq!(
                entry["body"],
                format!(
                    "{}\n\nDiscord voice · Codex",
                    field(&entry["proof"]["arguments"], "text")
                )
            );
            assert!(rows(&f.inbox.data["views"]).all(|(_, v)| {
                field(&v["desired"]["payload"], "content").ends_with("Discord voice · Codex")
            }));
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
            .answer_replied_card(
                &json!({}),
                &mut |_| panic!("unrelated source should not be read"),
                |_| panic!("unrelated reply")
            )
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

#[test]
fn a_valid_prior_delivery_is_not_the_current_watch_obligation() {
    let mut f = Fixture::new();
    f.finish();
    f.wake(1, 1, "");
    f.publish(watch(1, "running"), 1, true, now_ms()).unwrap();
    f.finish();
    let old = f.inbox.data["views"].clone();
    let key = rows(&old).next().unwrap().0.clone();
    let mut prior_stop = f.inbox.data.clone();
    views::stop(&mut prior_stop, &key).unwrap();
    f.wake(1, 2, "");
    let nonce = f
        .publish(watch(1, "waiting"), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let entry = f.inbox.publication(&nonce);
    assert!(watches::settled_locally(&f.inbox.data, &entry));
    let mut mixed = f.inbox.data.clone();
    mixed["views"] = old;
    assert!(views::validate(&mixed).is_ok());
    runtime::write_json(&f.inbox.file, &mixed).unwrap();
    assert!(!watches::settled_locally(&mixed, &entry));
    assert!(Inbox::open(&f.dir, &f.cfg).is_err());
    runtime::write_json(&f.inbox.file, &f.inbox.data).unwrap();
    f.finish();
    let snapshot = f.inbox.presentation_snapshot(GENERATION, now_ms());
    f.watch_action(GENERATION, field(&snapshot["watches"][0], "code"), "stop")
        .unwrap();
    f.restart();
    assert!(watches::settled_locally(&f.inbox.data, &entry));
    let mut mixed = f.inbox.data.clone();
    mixed["views"] = prior_stop["views"].take();
    assert!(views::validate(&mixed).is_ok());
    assert!(!watches::settled_locally(&mixed, &entry));
    runtime::write_json(&f.inbox.file, &mixed).unwrap();
    assert!(Inbox::open(&f.dir, &f.cfg).is_err());
}

#[test]
fn an_hourly_watch_rechecks_its_deleted_source_after_offline_restart() {
    let mut f = Fixture::new();
    f.finish();
    f.wake(1, 1, "");
    f.publish(watch(1, "running"), 1, true, now_ms()).unwrap();
    f.finish();
    let snapshot = f.inbox.presentation_snapshot(GENERATION, now_ms());
    let code = field(&snapshot["watches"][0], "code");
    f.watch_action(GENERATION, code, "hourly").unwrap();
    f.wake(1, 2, "");
    f.publish(watch(1, "waiting"), 1, true, now_ms()).unwrap();
    f.finish();
    f.restart();
    views::tests::deleted_source(&mut f.inbox, &f.cfg, OWNER);
    assert_eq!(f.inbox.message(OWNER)["state"], "accepted");
}

#[test]
fn watch_details_and_button_check_fresh_owner_attempt_and_authority() {
    let mut f = Fixture::new();
    f.finish();
    let note = f.wake(1, 1, "");
    f.publish(watch(1, "running"), 1, true, now_ms()).unwrap();
    f.finish();
    let mut next = f.inbox.data.clone();
    let key = rows(&next["watches"]).next().unwrap().0.clone();
    views::fixture_ack(&mut next, &key, "510");
    f.inbox.save(next).unwrap();
    f.restart();
    let confirmed = &views::confirmed(&f.inbox.data, &key).unwrap()["payload"];
    let card = json!({"id":"510","type":0,"channel_id":"400","author":{"id":"200","bot":true},
        "attachments":[],"embeds":[],"flags":4096,"content":confirmed["content"],"components":confirmed["components"]});
    let snapshot = f.inbox.presentation_snapshot(GENERATION, now_ms());
    let code = field(&snapshot["watches"][0], "code");
    let id = field(&card["components"][0]["components"][0], "custom_id");
    assert!(
        f.watch_button(GENERATION, &card, id)
            .unwrap()
            .contains("Staging only")
    );
    let source = f.source.clone();
    f.source["content"] = json!("changed");
    assert!(f.watch_action(GENERATION, code, "details").is_err());
    assert!(f.watch_button(GENERATION, &card, id).is_err());
    f.source = source;
    assert!(
        f.inbox
            .watch_action(
                GENERATION,
                code,
                "hourly",
                &f.cfg,
                |_| Ok(Some(f.source.clone())),
                || Err::<(), _>(bad())
            )
            .is_err()
    );
    assert_eq!(f.inbox.data["watches"][&key]["mode"], "changes");
    let other = f.dir.join("replacement");
    runtime::private_dir(&other).unwrap();
    let mut replacement = mail_wake::identity(&note);
    replacement["Attempt"] = json!("replacement");
    mail_store::fixture_submit(&other, &replacement, field(&note, "ID"), "").unwrap();
    f.cfg.0["supervisor"]["state_dir"] = json!(other);
    assert!(f.watch_button(GENERATION, &card, id).is_err());
    f.cfg.0["supervisor"]["state_dir"] = json!(f.dir);
    let binding = f.inbox.manager()["binding"].clone();
    let mut changed = f.inbox.manager().clone();
    changed["binding"]["session_instance"] = json!("successor");
    changed["history"] = json!([{"binding":binding}]);
    f.inbox.set_manager(changed).unwrap();
    assert!(f.watch_action(GENERATION, code, "details").is_err());
    f.inbox.set_manager(f.manager.clone()).unwrap();
    assert!(f.watch_action(GENERATION, code, "details").is_ok());
    f.inbox.invalidate_late(OWNER).unwrap();
    assert!(f.watch_action(GENERATION, code, "details").is_err());
    assert!(f.watch_button(GENERATION, &card, id).is_err());
    assert!(f.watch_action(GENERATION, code, "stop").is_ok());
    f.restart();
}

#[test]
fn watch_details_recheck_both_ends_of_an_owner_reply() {
    let target = json!({"id":"100","content":"Initial request","type":0,"author":{"id":"300"},"channel_id":"400","attachments":[]});
    let mut f = Fixture::with_target(Some(&target));
    f.finish();
    f.wake(1, 1, "");
    f.publish(watch(1, "running"), 1, true, now_ms()).unwrap();
    f.finish();
    f.restart();
    let snapshot = f.inbox.presentation_snapshot(GENERATION, now_ms());
    let code = field(&snapshot["watches"][0], "code");
    let mut changed = target.clone();
    changed["content"] = json!("different");
    for (original, valid) in [(None, false), (Some(changed), false), (Some(target), true)] {
        let mut ids = Vec::new();
        let result = f.inbox.watch_action(
            GENERATION,
            code,
            "details",
            &f.cfg,
            |id| {
                ids.push(id.to_owned());
                Ok(if id == OWNER {
                    Some(f.source.clone())
                } else {
                    original.clone()
                })
            },
            || Ok(()),
        );
        assert_eq!(ids, [OWNER, "100"]);
        assert_eq!(result.is_ok(), valid);
    }
}

#[test]
fn changed_or_deleted_owner_source_retires_choices_without_erasing_admission_or_blocking_intake() {
    for mutation in ["edit", "delete", "offline"] {
        let mut f = Fixture::new();
        let nonce = f
            .publish(decision("date", "steer", 1), 1, true, now_ms())
            .unwrap()
            .unwrap();
        let card = f.send(&nonce, "501");
        f.finish();
        let saved = f.inbox.message(OWNER).clone();
        let mut changed = f.source.clone();
        changed["content"] = json!("changed after admission");
        changed["edited_timestamp"] = json!("2026-12-19T00:00:00Z");
        let mut next = f.source.clone();
        next["id"] = json!("605");
        next["content"] = json!("another request");
        if mutation == "offline" {
            crate::discord::service::repair(
                &mut f.inbox,
                |_| Ok(vec![changed.clone(), card.clone(), next.clone()]),
                |_| panic!(),
                &(),
            )
            .unwrap();
        } else {
            let kind = if mutation == "edit" {
                "MESSAGE_UPDATE"
            } else {
                "MESSAGE_DELETE"
            };
            crate::discord::service::ingest(
                &f.cfg,
                &mut f.inbox,
                &json!({"t":kind,"d":f.source}),
                |_| Ok(Some(changed.clone())),
            )
            .unwrap();
            crate::discord::service::ingest(
                &f.cfg,
                &mut f.inbox,
                &json!({"t":"MESSAGE_CREATE","d":next}),
                |_| Ok(Some(next.clone())),
            )
            .unwrap();
        }
        f.restart();
        assert_eq!(*f.inbox.message(OWNER), saved);
        assert!(f.inbox.late_invalidated(OWNER, &saved["revision"]));
        assert!(f.inbox.active_card_ids().is_empty());
        assert!(f.click(&card, 704, 0).is_err());
        assert_eq!(f.inbox.message("605")["state"], "prepared");
    }
}

#[test]
fn history_expires_stale_cards_and_invalidates_an_offline_deleted_reply() {
    let mut f = Fixture::new();
    let expired = f
        .publish(decision("old", "steer", 1), 1, false, now_ms() - 601_000)
        .unwrap()
        .unwrap();
    let nonce = f
        .publish(decision("current", "steer", 1), 2, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    let reply = json!({"type":19,"id":"603","author":{"id":"300"},"channel_id":"400","attachments":[],
        "message_reference":{"message_id":"501","channel_id":"400"},"content":"choice 1"});
    f.inbox
        .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
        .unwrap();
    let answer = field(&f.inbox.data["decisions"][&nonce], "answer_id").to_owned();
    let receipt = recorded_reply(f.inbox.late_data(), &reply)
        .unwrap()
        .unwrap();
    assert_eq!(receipt["operation_id"], answer);
    assert_eq!(receipt["revision"], f.inbox.message(&answer)["revision"]);
    crate::discord::service::repair(
        &mut f.inbox,
        |_| Ok(vec![f.source.clone(), card.clone()]),
        |_| panic!(),
        &(),
    )
    .unwrap();
    assert_eq!(f.inbox.data["decisions"][&expired]["state"], "expired");
    assert_eq!(f.inbox.data["decisions"][&nonce]["state"], "invalidated");
    assert_eq!(f.inbox.message(&answer)["state"], "withdrawn");
}

#[test]
fn active_watch_rechecks_its_retained_owner_after_history_moves_ahead() {
    let mut f = Fixture::new();
    f.finish();
    f.wake(1, 1, "");
    f.publish(watch(1, "running"), 1, true, now_ms())
        .unwrap()
        .unwrap();
    f.finish();
    f.inbox.checkpoint("3000").unwrap();
    let before = f.inbox.message(OWNER).clone();
    let page = |_: &str| {
        Ok((2902..=3001)
            .rev()
            .map(|n| json!({"id":n.to_string(),"channel_id":"400","author":{"id":"999"}}))
            .collect())
    };
    assert!(
        crate::discord::service::repair(
            &mut f.inbox,
            page,
            |id| {
                assert_eq!(id, OWNER);
                Err(io::ErrorKind::TimedOut.into())
            },
            &()
        )
        .is_err()
    );
    assert_eq!(f.inbox.cursor(), Some("3000"));
    assert!(!f.inbox.late_invalidated(OWNER, &before["revision"]));
    crate::discord::service::repair(
        &mut f.inbox,
        page,
        |id| {
            assert_eq!(id, OWNER);
            Ok(None)
        },
        &(),
    )
    .unwrap();
    assert_eq!(f.inbox.cursor(), Some("3001"));
    assert!(f.inbox.late_invalidated(OWNER, &before["revision"]));
    assert_eq!(*f.inbox.message(OWNER), before);
}

#[test]
fn the_confirmed_stop_survives_a_pending_hourly_revision_but_positive_buttons_do_not() {
    let mut f = Fixture::new();
    f.finish();
    f.wake(1, 1, "");
    f.publish(watch(1, "running"), 1, true, now_ms()).unwrap();
    f.finish();
    let key = rows(&f.inbox.data["watches"]).next().unwrap().0.clone();
    let mut data = f.inbox.data.clone();
    views::fixture_ack(&mut data, &key, "501");
    f.inbox.save(data).unwrap();
    let current = f.inbox.presentation_snapshot(GENERATION, now_ms());
    let first = &current["watches"][0];
    let payload = &views::confirmed(&f.inbox.data, &key).unwrap()["payload"];
    let card = json!({"id":"501","author":{"bot":true,"id":"200"},"channel_id":"400","type":0,
        "content":payload["content"],"flags":payload["flags"],"components":payload["components"],
        "attachments":[],"embeds":[],"mentions":[],"mention_roles":[]});
    let positive = field(&first["controls"][2], "custom_id");
    let stop = field(&first["controls"][3], "custom_id");
    assert_eq!(first["controls"][3]["mode"], "stop");
    f.watch_button(GENERATION, &card, positive).unwrap();
    let mut data = f.inbox.data.clone();
    views::fixture_ack(&mut data, &key, "501");
    f.inbox.save(data).unwrap();
    let p = &views::confirmed(&f.inbox.data, &key).unwrap()["payload"];
    let mut card = card;
    card["components"] = p["components"].clone();
    card["content"] = p["content"].clone();
    let latest_stop = field(&card["components"][0]["components"][3], "custom_id");
    assert_ne!(stop, latest_stop);
    f.wake(1, 2, "");
    f.publish(watch(1, "waiting"), 1, true, now_ms()).unwrap();
    f.finish();
    f.restart();
    let latest = f.inbox.presentation_snapshot(GENERATION, now_ms());
    assert_eq!(
        latest["watches"][0]["controls"],
        json!([{"mode":"stop","custom_id":latest_stop}])
    );
    let stale = field(&card["components"][0]["components"][1], "custom_id");
    assert!(f.watch_button(GENERATION, &card, stale).is_err());
    f.watch_button(GENERATION, &card, latest_stop).unwrap();
    assert!(f.inbox.data["views"][&key]["desired"].is_null());
    assert_eq!(f.inbox.data["views"][&key]["stopped"], true);
}

#[test]
fn more_than_sixty_four_withdrawn_questions_compact_without_inventing_discord_ids() {
    let mut f = Fixture::new();
    f.finish();
    let now = now_ms();
    let mut earliest = String::new();
    for i in 1..=MAX_CARDS + 1 {
        f.wake(1, i as u64, "needs-input");
        let mut p = decision("due", "steer", i as u64);
        p["scope"] = json!(format!("Stage {i}"));
        let nonce = f.publish(p, 1, true, now).unwrap().unwrap();
        if i == 1 {
            earliest = nonce;
        }
        f.inbox.expire_choices(now + 600_000).unwrap();
        f.finish();
    }
    f.restart();
    let tombstone = &f.inbox.data["decisions"][&earliest];
    assert_eq!(tombstone["state"], "retired");
    assert_eq!(tombstone["never_posted"], true);
    assert_eq!(tombstone["generation"], GENERATION);
    assert!(tombstone.get("message_id").is_none());
    assert!(f.inbox.publication(&earliest).is_null());
    f.wake(1, 999, "needs-input");
    assert!(
        f.publish(decision("due", "steer", 1), 1, true, now)
            .is_err()
    );
}

#[test]
fn recorded_reply_is_exact_after_restart_and_withdrawn_with_its_owner_anchor() {
    let mut f = Fixture::new();
    let nonce = f
        .publish(decision("date", "steer", 1), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    f.finish();
    let mut msg = json!({"type":19,"id":"602","author":{"id":"300"},"channel_id":"400","attachments":[],
        "message_reference":{"message_id":"501","channel_id":"400"},"content":"choice 1"});
    f.inbox
        .answer_card(GENERATION, &card, &f.source, Answer::Reply(&msg))
        .unwrap();
    f.restart();
    let evidence = recorded_reply(&f.inbox.data, &msg).unwrap().unwrap();
    assert_eq!(
        evidence["revision"],
        f.inbox.next_prepared().unwrap()["revision"]
    );
    msg["content"] = json!("choice 2");
    assert!(recorded_reply(&f.inbox.data, &msg).unwrap().is_none());
    msg["content"] = json!("choice 1");
    f.inbox.invalidate_cards_for_source(OWNER).unwrap();
    f.restart();
    assert!(recorded_reply(&f.inbox.data, &msg).unwrap().is_none());
    assert_eq!(f.inbox.pending_count(), 0);
    assert_eq!(f.inbox.message(OWNER)["state"], "accepted");
}

#[test]
fn only_the_exact_pre_effect_worker_refusal_releases_a_choice() {
    use crate::providers::codex_receipt;
    let mut f = Fixture::new();
    f.finish();
    f.wake(1, 1, "needs-input");
    let nonce = f
        .publish(decision("date", "steer", 1), 1, true, now_ms())
        .unwrap()
        .unwrap();
    let card = f.send(&nonce, "501");
    f.finish();
    f.click(&card, 701, 0).unwrap();
    let worker = f.inbox.publication(&nonce)["proof"]["control"]["worker"].clone();
    let b = &worker["binding"];
    let active = json!({"id":b["Session"],"agent":b["Agent"],"role":"worker","endpoint_id":"ep",
        "status":{"Process":"running"},"worker_instance":b["Instance"],"worker_attempt":b["Attempt"],
        "worker_discussion":b["Discussion"]});
    assert!(crate::discord::live_choice_worker(
        "ep",
        std::slice::from_ref(&active),
        b
    ));
    for key in [
        "worker_instance",
        "worker_attempt",
        "id",
        "agent",
        "worker_discussion",
        "endpoint_id",
        "status",
    ] {
        let mut changed = active.clone();
        changed[key] = if key == "status" {
            json!({"Process":"exited"})
        } else {
            json!("replaced")
        };
        assert!(!crate::discord::live_choice_worker("ep", &[changed], b));
        assert!(
            choices::check_worker(&f.dir, &worker).is_ok(),
            "the old note still exists"
        );
    }
    let row = f.inbox.next_prepared().unwrap();
    let id = field(&row, "operation_id");
    let owner = Manager::new(&f.cfg).unwrap();
    let status = json!({"ready_for_input":true,"turn":{"state":"completed","external_input":0},"binding":f.manager["binding"]});
    let composer = owner.composer(&row, &status, "").unwrap();
    let operation = codex_receipt::operation().unwrap();
    let mut state = f.inbox.manager().clone();
    state["input"] = json!({"composer":composer,"operation":operation,"source_id":id});
    f.inbox
        .cutover(id, field(&row, "revision"), state.clone())
        .unwrap();
    let dir = f.dir.join("session");
    runtime::private_dir(&dir).unwrap();
    let target = field(&composer, "session");
    let instance = field(&composer, "session_instance");
    let possible = codex_receipt::operation().unwrap();
    codex_receipt::bind(
        &f.dir,
        &possible,
        target,
        instance,
        field(&composer, "text"),
    )
    .unwrap();
    assert!(
        codex_receipt::reject_choice(&f.dir, &dir, &possible, target, instance, &composer).is_err()
    );
    assert!(
        codex_receipt::unadmitted_rejection(&f.dir, &possible, target)
            .unwrap()
            .is_none()
    );
    let exact = codex_receipt::reject_choice(&f.dir, &dir, &operation, target, instance, &composer)
        .unwrap();
    assert!(
        codex_receipt::bind(
            &f.dir,
            &operation,
            target,
            instance,
            field(&composer, "text")
        )
        .is_err()
    );
    assert_eq!(
        choices::relay(&f.dir, &worker, &json!("Friday")).unwrap()["state"],
        "recorded"
    );
    let stale = choices::check_worker(&f.dir, &worker).unwrap_err();
    assert!(
        stale
            .get_ref()
            .is_some_and(|e| e.is::<codex_receipt::StaleChoice>())
    );
    f.restart();
    for key in [
        "operation_id",
        "composer_hash",
        "session",
        "session_instance",
        "state",
        "native_turn_id",
        "rejection_code",
    ] {
        let mut uncertain = exact.clone();
        uncertain[key] = json!("unknown");
        assert!(!f.inbox.consume_choice_refusal(&uncertain).unwrap());
        assert_eq!(f.inbox.manager(), &state);
    }
    assert!(f.inbox.consume_choice_refusal(&exact).unwrap());
    f.restart();
    assert_eq!(f.inbox.message(id)["state"], "rejected");
    assert!(f.inbox.manager()["input"].is_null());
    assert!(f.inbox.next_prepared().is_none());
}

#[test]
fn primary_reply_notice_is_claimed_once_across_replay_and_never_inferred_for_an_old_answer() {
    for case in ["normal", "legacy", "deleted", "uncertain"] {
        let mut f = Fixture::new();
        f.inbox.enable_replies("100").unwrap();
        let nonce = f
            .publish(decision("date", "steer", 1), 1, true, now_ms())
            .unwrap()
            .unwrap();
        let card = f.send(&nonce, "501");
        f.finish();
        let reply = json!({"type":19,"id":"603","author":{"id":"300"},"channel_id":"400","attachments":[],
            "message_reference":{"message_id":"501","channel_id":"400"},"content":"choice 1"});
        f.inbox
            .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
            .unwrap();
        if case == "legacy" {
            let mut old = f.inbox.data.clone();
            old["decisions"][&nonce]
                .as_object_mut()
                .unwrap()
                .shift_remove("acknowledge");
            f.inbox.save(old).unwrap();
        }
        f.restart();
        let replay = f
            .inbox
            .admit_personal(&reply, |_| {
                panic!("recorded reply repeated a live approval")
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            replay["operation_id"],
            f.inbox.data["decisions"][&nonce]["answer_id"]
        );
        match case {
            "normal" => assert_eq!(
                f.inbox.take_reply_acknowledgement().unwrap().as_deref(),
                Some("603")
            ),
            "deleted" => f.inbox.check_card_history("603", None).unwrap(),
            "uncertain" => {
                f.inbox.fail_after_commit = true;
                assert!(f.inbox.take_reply_acknowledgement().is_err());
                assert!(f.inbox.ensure_healthy().is_err());
            }
            _ => {}
        }
        f.restart();
        if case != "deleted" {
            f.inbox
                .answer_card(GENERATION, &card, &f.source, Answer::Reply(&reply))
                .unwrap();
        }
        assert!(
            f.inbox.take_reply_acknowledgement().unwrap().is_none(),
            "{case}"
        );
        assert!(f.inbox.take_reply_guidance().unwrap().is_none(), "{case}");
    }
}
