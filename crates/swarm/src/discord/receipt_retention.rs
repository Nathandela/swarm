//! Retirement of settled publications from a connector ledger near its storage limit.
use super::*;
use crate::ipc::field;

/// Removes outbox rows no reader can still need. Messages and the manager stay byte-identical,
/// so callers that compare their manager snapshot with the ledger still match.
pub(super) fn retire_settled_publications(next: &mut Value, now: u64) {
    let mut outbox = next["outbox"].take();
    if let Some(rows) = outbox.as_object_mut() {
        // A worker can answer after the original turn ended without any publications.
        // Keep at most one such final until Recover moves on or its window closes.
        let later_reply = quiet_reply::silent_primary(next, now).and_then(|source| {
            rows.iter().find_map(|(nonce, entry)| {
                (entry["proof"]["source_id"] == source
                    && entry["proof"]["arguments"]["final"] == true
                    && (confirmed(entry) || entry["state"] == "aggregated"))
                    .then(|| nonce.clone())
            })
        });
        let unsent_notices: Vec<Value> = rows
            .values()
            .filter(|entry| {
                entry["proof"]["kind"] == "unverified_reply" && entry["state"] != "sent"
            })
            .map(|entry| entry["proof"]["source_id"].clone())
            .collect();
        rows.retain(|nonce, entry| {
            later_reply.as_ref() == Some(nonce)
                || !settled(next, nonce, entry, now, &unsent_notices)
                || !replies::remember_publication(next, nonce, entry)
        });
    }
    next["outbox"] = outbox;
}

pub(super) fn confirmed(entry: &Value) -> bool {
    entry["state"] == "sent"
        && snowflake(field(entry, "message_id"))
        && entry["retry_at"].is_null()
        && ["gateway_seen", "history_seen", "rest_acknowledged"]
            .iter()
            .any(|kind| entry[*kind] == true)
}

fn settled(data: &Value, nonce: &str, entry: &Value, now: u64, unsent_notices: &[Value]) -> bool {
    let manager = &data["manager"];

    let proof = &entry["proof"];
    let source = &data["messages"][field(proof, "source_id")];
    let completion = &source["native_completion"];
    // A replacement retains the sent prefix until the tail is withdrawn and files unpinned.
    let pinned = [&manager["input"], &manager["retirement"]["exhausted_input"]]
        .into_iter()
        .any(|input| {
            input.is_object()
                && (input["publication_nonces"]
                    .as_array()
                    .is_some_and(|order| order.iter().any(|named| named == nonce))
                    || input["final_nonce"] == nonce
                    || proof["source_id"] == input["source_id"]
                    || !input["turn_id"].is_null() && proof["turn_id"] == input["turn_id"])
        });
    // The quiet reply readers need the confirmed partials until the watch ends.
    let quiet_watch = source["state"] == "accepted"
        && !completion["proof"]["quiet"].is_null()
        && (completion["quiet_at"].is_null() || unsent_notices.contains(&proof["source_id"]));
    if entry["state"] == "aggregated" {
        return !pinned
            && verify_publication(nonce, entry).is_ok()
            && presentation::watches::settled_locally(data, entry)
            && presentation::watches::releasable(data, entry);
    }
    let expired = match field(proof, "kind") {
        // An ordinary publication carries no kind.
        "" => proof["kind"].is_null(),
        manager_notice::KIND => true,
        // Keeps the per-conversation notice dedup window.
        "unverified_reply" => proof["completed_at"]
            .as_u64()
            .is_some_and(|at| now.saturating_sub(at) >= reply_notice::WINDOW_MS),
        ACTIVATION_HOLD_NOTICE => {
            proof["generation"] != manager["generation"]
                || proof["activation_id"] != manager["launch_operation"]
        }
        // A kind this build does not know may have readers it cannot see.
        _ => false,
    };
    confirmed(entry)
        && verify_publication(nonce, entry).is_ok()
        && !pinned
        && !presentation::pinned(data, nonce)
        && manager["activation_hold"]["notice_nonce"] != nonce
        && matches!(
            source["state"].as_str(),
            Some("accepted" | "withdrawn" | "rejected" | "cancelled")
        )
        && !quiet_watch
        && expired
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1 << 40;

    fn ledger() -> (PathBuf, Config, Inbox) {
        let dir =
            crate::test_temp::root().join(format!("retain-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(
            json!({"installation_id":"fixture","application_id":"200","owner_id":"300","dm_channel_id":"400"}),
        );
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("100").unwrap();
        (dir, cfg, inbox)
    }

    fn accepted(id: &str) -> Value {
        json!({"state":"accepted","authority":"owner_direct","author":{"id":"300"},
            "operation_id":format!("request-{id}"),"revision":format!("revision-{id}"),
            "route":{"guild_id":"","channel_id":"400","message_id":id},"text":"hello"})
    }

    fn dm(id: &str) -> Value {
        json!({"id":id,"type":0,"channel_id":"400","content":"hello","author":{"id":"300"},"attachments":[]})
    }

    fn publication(
        source: &str,
        turn: &str,
        sequence: u64,
        last: bool,
        body: &str,
    ) -> (String, Value) {
        let (_, mut proof) = fixture_publication(body);
        let call = format!("call-{source}-{turn}-{sequence}");
        let output = format!("out-{source}-{sequence}");
        proof["source_id"] = json!(source);
        proof["turn_id"] = json!(turn);
        proof["output_id"] = json!(output);
        proof["native_call_id"] = json!(call);
        proof["host_meta"]["callId"] = json!(call);
        proof["host_meta"]["x-codex-turn-metadata"]["turn_id"] = json!(turn);
        proof["call_receipt"]["native_turn_id"] = json!(turn);
        proof["call_receipt"]["native_call_id"] = json!(call);
        proof["arguments"]["output_id"] = json!(output);
        proof["arguments"]["sequence"] = json!(sequence);
        proof["arguments"]["final"] = json!(last);
        proof["arguments_hash"] = json!(hash(&proof["arguments"]).unwrap());
        (publication_nonce(&proof).unwrap(), proof)
    }

    fn row(proof: &Value, state: &str) -> Value {
        json!({"proof":proof,"proof_digest":hash(proof).unwrap(),"state":state,"body":proof["body"]})
    }

    fn mark_sent(entry: &mut Value) {
        entry["state"] = json!("sent");
        entry["message_id"] = json!("401");
        entry["rest_acknowledged"] = json!(true);
    }

    fn sent(proof: &Value) -> Value {
        let mut entry = row(proof, "prepared");
        mark_sent(&mut entry);
        entry
    }

    /// Pushes the ledger past the retention budget without touching any outbox reader.
    fn pad(data: &mut Value) {
        data["messages"]["90"] = json!({"state":"accepted","text":"x".repeat(RETAIN_ABOVE_BYTES)});
    }

    /// Sizes message 90 so the serialized ledger is exactly `size` bytes.
    fn fill(data: &mut Value, size: usize) {
        data["messages"]["90"] = json!({"state":"accepted","text":""});
        let used = serde_json::to_vec(data).unwrap().len();
        data["messages"]["90"]["text"] = json!("x".repeat(size.checked_sub(used).unwrap()));
        assert_eq!(serde_json::to_vec(data).unwrap().len(), size);
    }

    fn outbox_len(data: &Value) -> usize {
        data["outbox"].as_object().unwrap().len()
    }

    #[test]
    fn retention_preserves_the_original_publications_until_retirement_settles() {
        let (dir, cfg, mut inbox) = ledger();
        let mut next = inbox.data.clone();
        next["messages"]["101"] = accepted("101");
        let (first, proof) = publication("101", "turn-101", 1, false, "first");
        let (last, tail) = publication("101", "turn-101", 2, true, "last");
        next["outbox"][&first] = sent(&proof);
        next["outbox"][&last] = row(&tail, "prepared");
        next["outbox"][&last]["retry_at"] = json!(NOW);
        next["manager"] = json!({"retirement":{"exhausted_input":{
            "source_id":"101","turn_id":"turn-101","publication_nonces":[first,last],"final_nonce":last
        }}});
        pad(&mut next);
        inbox.save(next).unwrap();
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(inbox.publication(&first)["state"], "sent");
        assert_eq!(inbox.publication(&last)["retry_at"], NOW);
        let mut next = inbox.data.clone();
        next["manager"]["retirement"] = Value::Null;
        inbox.save(next).unwrap();
        assert!(inbox.publication(&first).is_null());
        assert_eq!(inbox.publication(&last)["retry_at"], NOW);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn incident_shaped_ledger_recovers_on_the_next_admission() {
        let (dir, cfg, inbox) = ledger();
        let file = dir.join("rust-text-v1.json");
        let mut data = inbox.data.clone();
        drop(inbox);
        let body = "r".repeat(750);
        for n in 1001..=1055_u64 {
            let id = n.to_string();
            let turn = format!("turn-{id}");
            data["messages"][&id] = accepted(&id);
            let count = if n <= 1015 { 5 } else { 4 };
            let mut first = None;
            for sequence in 1..=count {
                let (nonce, proof) = publication(&id, &turn, sequence, sequence == count, &body);
                data["outbox"][&nonce] = sent(&proof);
                first.get_or_insert(nonce);
            }
            if n <= 1052 {
                data["messages"][&id]["native_turn_id"] = json!(turn);
                data["messages"][&id]["native_completion"] = json!({"proof":{
                    "publications":[first],"quiet":null,"completed_at":n},"digest":format!("digest-{id}")});
            }
        }
        assert_eq!(outbox_len(&data), 235);
        data["messages"]["1056"] = accepted("1056");
        data["messages"]["1056"]["state"] = json!("prepared");
        let history: Vec<Value> = (0..88)
            .map(|n| json!({"binding":{"session":"ep/manager","native_session_id":format!("thread-{n}")}}))
            .collect();
        let wakes: serde_json::Map<String, Value> = (0..290)
            .map(|n| {
                (
                    format!("wake-{n}"),
                    json!({"id":n,"state":"delivered","note":"w".repeat(200)}),
                )
            })
            .collect();
        data["manager"] =
            json!({"generation":89,"input":null,"history":history,"worker_wakes":wakes});
        fill(&mut data, MAX_STORE_BYTES - 200);
        runtime::write_json(&file, &data).unwrap();

        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert!(inbox.admit(&dm("2000")).unwrap().is_some());
        assert!((std::fs::metadata(&file).unwrap().len() as usize) < RETAIN_ABOVE_BYTES);
        let saved = runtime::read_json(&file).unwrap();
        assert_eq!(saved["outbox"], json!({}));
        for (id, message) in data["messages"].as_object().unwrap() {
            assert_eq!(saved["messages"][id], *message, "{id}");
        }
        assert_eq!(saved["messages"]["2000"]["state"], "prepared");
        assert_eq!(
            serde_json::to_vec(&saved["manager"]).unwrap(),
            serde_json::to_vec(&data["manager"]).unwrap()
        );
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("2000").unwrap();
        let again = runtime::read_json(&file).unwrap();
        for key in ["messages", "outbox", "manager"] {
            assert_eq!(again[key], saved[key], "{key}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retention_keeps_every_publication_of_the_current_turn() {
        let (dir, cfg, mut inbox) = ledger();
        let binding = json!({"provider":"codex","native_session_id":"fixture-thread"});
        let composer = json!({"manager_admission":{"binding":binding,"nonce":"a".repeat(64)}});
        let mut next = inbox.data.clone();
        for id in ["101", "102", "103", "104"] {
            next["messages"][id] = accepted(id);
        }
        let (first, first_proof) = publication("101", "turn-101", 1, false, "first");
        let (second, second_proof) = publication("101", "turn-101", 2, false, "second");
        let (same_turn, same_turn_proof) = publication("102", "turn-101", 1, false, "same turn");
        let (wake, wake_proof) = publication("101", "wake-turn", 1, true, "earlier wake");
        let (settled, settled_proof) = publication("103", "turn-103", 1, true, "settled");
        for (nonce, proof) in [
            (&first, &first_proof),
            (&second, &second_proof),
            (&same_turn, &same_turn_proof),
            (&wake, &wake_proof),
            (&settled, &settled_proof),
        ] {
            next["outbox"][nonce] = sent(proof);
        }
        next["manager"] = json!({"binding":binding,"input":{"source_id":"101","turn_id":"turn-101",
            "composer":composer,"publication_nonces":[first,second]}});
        pad(&mut next);
        inbox.save(next).unwrap();
        for nonce in [&first, &second, &same_turn, &wake] {
            assert_eq!(inbox.publication(nonce)["state"], "sent", "{nonce}");
        }
        assert!(inbox.publication(&settled).is_null());
        drop(inbox);

        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(
            inbox.turn_publications(inbox.manager()).unwrap(),
            vec![first.clone(), second.clone()]
        );
        let rows = outbox_len(&inbox.data);
        inbox
            .prepare_publication(&second, second_proof, inbox.manager().clone())
            .unwrap();
        assert_eq!(outbox_len(&inbox.data), rows);

        // A legacy input names only its final reply.
        let (last, last_proof) = publication("104", "turn-104", 1, true, "legacy final");
        let (later, later_proof) = publication("103", "turn-103b", 1, true, "another settled");
        let mut next = inbox.data.clone();
        next["outbox"][&last] = sent(&last_proof);
        next["outbox"][&later] = sent(&later_proof);
        next["manager"]["input"] = json!({"source_id":"104","turn_id":"turn-104",
            "composer":composer,"final_nonce":last});
        inbox.save(next).unwrap();
        assert_eq!(inbox.publication(&last)["state"], "sent");
        assert!(inbox.publication(&later).is_null());
        drop(inbox);
        let inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(
            inbox.turn_publications(inbox.manager()).unwrap(),
            vec![last]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retention_keeps_unsettled_and_unverifiable_rows() {
        let mut data = json!({"messages":{"102":accepted("102")},"outbox":{},"manager":null});
        let mut kept = Vec::new();
        for (sequence, state) in ["prepared", "sending", "uncertain", "withdrawn"]
            .into_iter()
            .enumerate()
        {
            let (nonce, proof) = publication("102", "turn-102", sequence as u64 + 1, false, state);
            data["outbox"][&nonce] = row(&proof, state);
            kept.push(nonce);
        }
        let (unobserved, proof) = publication("102", "turn-102", 5, false, "unobserved");
        let mut entry = sent(&proof);
        entry
            .as_object_mut()
            .unwrap()
            .shift_remove("rest_acknowledged");
        data["outbox"][&unobserved] = entry;
        kept.push(unobserved);
        let (tampered, proof) = publication("102", "turn-102", 6, false, "tampered");
        data["outbox"][&tampered] = sent(&proof);
        data["outbox"][&tampered]["proof_digest"] = json!("0".repeat(64));
        kept.push(tampered);
        // Each row below differs from a retirable row in one R1 condition only.
        let (uncertain, proof) = publication("102", "turn-102", 8, false, "uncertain sent");
        let mut entry = sent(&proof);
        entry["state"] = json!("uncertain");
        data["outbox"][&uncertain] = entry;
        kept.push(uncertain);
        let (unnamed, proof) = publication("102", "turn-102", 9, false, "no snowflake");
        data["outbox"][&unnamed] = sent(&proof);
        data["outbox"][&unnamed]["message_id"] = json!("0401");
        kept.push(unnamed);
        let (retrying, proof) = publication("102", "turn-102", 10, false, "retrying");
        data["outbox"][&retrying] = sent(&proof);
        data["outbox"][&retrying]["retry_at"] = json!(1);
        kept.push(retrying);
        let (_, mut proof) = publication("102", "turn-102", 11, false, "unknown kind");
        proof["kind"] = json!("future_kind");
        let unknown = publication_nonce(&proof).unwrap();
        assert!(verify_publication(&unknown, &sent(&proof)).is_ok());
        data["outbox"][&unknown] = sent(&proof);
        kept.push(unknown);
        let (clean, proof) = publication("102", "turn-102", 7, true, "clean");
        data["outbox"][&clean] = sent(&proof);

        retire_settled_publications(&mut data, NOW);
        for nonce in &kept {
            assert!(!data["outbox"][nonce].is_null(), "{nonce}");
        }
        assert!(data["outbox"][&clean].is_null());
        assert_eq!(outbox_len(&data), kept.len());
    }

    #[test]
    fn retention_keeps_a_sent_notice_while_its_source_still_waits() {
        let (dir, _, mut inbox) = ledger();
        let mut next = inbox.data.clone();
        next["messages"]["101"] = accepted("101");
        next["messages"]["101"]["state"] = json!("prepared");
        next["manager"] =
            json!({"generation":3,"launch":{"manager":{"conversation_id":"discord-teammate-x"}}});
        inbox.save(next).unwrap();
        inbox.stage_manager_notice("101", "unavailable").unwrap();
        let (key, _) = inbox.manager_notices().pop().unwrap();
        let mut next = inbox.data.clone();
        mark_sent(&mut next["outbox"][&key]);
        pad(&mut next);
        inbox.save(next).unwrap();
        assert_eq!(inbox.publication(&key)["state"], "sent");

        inbox.stage_manager_notice("101", "unavailable").unwrap();
        assert_eq!(inbox.publication(&key)["state"], "sent");
        assert!(inbox.manager_notices().is_empty());
        assert_eq!(outbox_len(&inbox.data), 1);

        let mut next = inbox.data.clone();
        next["messages"]["101"]["state"] = json!("accepted");
        inbox.save(next).unwrap();
        assert!(inbox.publication(&key).is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retention_keeps_notices_of_the_live_activation() {
        let (dir, _, mut inbox) = ledger();
        let mut next = inbox.data.clone();
        next["messages"]["101"] = accepted("101");
        next["messages"]["102"] = accepted("102");
        next["manager"] = json!({"generation":5,"launch_operation":"launch-1",
            "launch":{"manager":{"conversation_id":"discord-teammate-x"}},"activation_hold":{}});
        inbox.save(next).unwrap();
        let mut stage = |source: &str| {
            let manager = inbox.manager().clone();
            inbox
                .stage_activation_notice(manager, source, "ep/manager", "incarnation")
                .unwrap()
                .unwrap()
        };
        let earlier = stage("101");
        let held = stage("102");
        let mut next = inbox.data.clone();
        assert_eq!(next["manager"]["activation_hold"]["notice_nonce"], held);
        for key in [&earlier, &held] {
            mark_sent(&mut next["outbox"][key]);
        }

        let mut live = next.clone();
        retire_settled_publications(&mut live, NOW);
        assert_eq!(live["outbox"], next["outbox"]);
        let mut ended = next.clone();
        ended["manager"]["generation"] = json!(6);
        retire_settled_publications(&mut ended, NOW);
        assert!(ended["outbox"][&earlier].is_null());
        assert!(!ended["outbox"][&held].is_null());
        let mut replaced = next.clone();
        replaced["manager"]["launch_operation"] = json!("launch-2");
        retire_settled_publications(&mut replaced, NOW);
        assert!(replaced["outbox"][&earlier].is_null());
        assert!(!replaced["outbox"][&held].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn retention_keeps_quiet_partials_until_the_watch_ends() {
        use super::super::reply_notice::tests::{accept_partial, advance};
        let (dir, _, mut inbox) = ledger();
        let mut next = inbox.data.clone();
        pad(&mut next);
        inbox.save(next).unwrap();
        let partial = |inbox: &Inbox, id: &str| {
            inbox.data["messages"][id]["native_completion"]["proof"]["publications"][0]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let admitted = 1000;
        let worker = accept_partial(&mut inbox, "101", admitted);
        let nonce = partial(&inbox, "101");
        assert_eq!(inbox.publication(&nonce)["state"], "sent");
        assert!(!advance(&mut inbox, admitted + 29_999, None));
        assert!(advance(&mut inbox, admitted + 30_000, None));
        assert!(inbox.keeps_manager_for_reply(admitted + 120_000));
        assert!(!advance(&mut inbox, admitted + 149_999, Some(&worker)));
        assert!(!advance(&mut inbox, admitted + 150_000, None));
        assert!(advance(&mut inbox, admitted + 150_000, Some(&worker)));
        assert_eq!(inbox.publication(&nonce)["state"], "sent");

        let (notice, entry) = inbox
            .pending_unverified_reply(admitted + 150_000, &mut None)
            .unwrap();
        assert!(
            inbox
                .claim_publication(&notice, &inbox.manager().clone(), &entry, |_| Ok(()))
                .is_ok()
        );
        assert_eq!(inbox.publication(&notice)["state"], "sending");
        assert_eq!(inbox.publication(&nonce)["state"], "sent");
        let echo = json!({"id":"402","channel_id":"400","author":{"id":"200","bot":true},
            "nonce":notice,"content":UNVERIFIED_REPLY});
        assert!(inbox.observe(&echo, Observation::Gateway).unwrap());
        assert!(inbox.publication(&nonce).is_null());

        accept_partial(&mut inbox, "102", admitted + 200_000);
        let withdrawn = partial(&inbox, "102");
        assert_eq!(inbox.publication(&withdrawn)["state"], "sent");
        inbox.withdraw("102").unwrap();
        assert!(inbox.publication(&withdrawn).is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unverified_reply_retires_exactly_at_the_window() {
        use super::super::reply_notice::WINDOW_MS;
        let (dir, _, mut inbox) = ledger();
        let mut next = inbox.data.clone();
        for (id, completed) in [("101", NOW - WINDOW_MS + 1), ("102", NOW - WINDOW_MS)] {
            next["messages"][id] = accepted(id);
            next["messages"][id]["native_completion"] = json!({"proof":{
                "binding":{"conversation_id":format!("discord-teammate-{id}")},
                "completed_at":completed,"quiet":null},"digest":format!("digest-{id}")});
        }
        inbox.save(next).unwrap();
        let worker = json!({"state":"interrupted","session":"ep/child","session_instance":"child-incarnation",
            "attempt_id":"launch:1","native_turn_id":"11111111-2222-4333-8444-555555555555"});
        let mut next = inbox.data.clone();
        for id in ["101", "102"] {
            inbox
                .stage_unverified_reply(&mut next, id, worker.clone(), NOW)
                .unwrap();
        }
        let keys: Vec<String> = next["outbox"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys.len(), 2);
        for key in &keys {
            mark_sent(&mut next["outbox"][key]);
        }
        let mut early = next.clone();
        retire_settled_publications(&mut early, 0);
        assert_eq!(early["outbox"], next["outbox"]);

        retire_settled_publications(&mut next, NOW);
        assert!(!next["outbox"][&keys[0]].is_null());
        assert!(next["outbox"][&keys[1]].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn small_ledger_keeps_its_settled_publications() {
        let (dir, _, mut inbox) = ledger();
        let mut next = inbox.data.clone();
        next["messages"]["102"] = accepted("102");
        let (nonce, proof) = publication("102", "turn-102", 1, true, "done");
        next["outbox"][&nonce] = sent(&proof);
        inbox.save(next).unwrap();
        let before = inbox.data["outbox"].clone();
        assert_eq!(before[&nonce]["state"], "sent");
        let mut budget = inbox.data.clone();
        retire_settled_publications(&mut budget, NOW);
        assert!(budget["outbox"][&nonce].is_null());

        inbox.set_manager(json!({"generation":1})).unwrap();
        assert_eq!(inbox.data["outbox"], before);
        assert_eq!(runtime::read_json(&inbox.file).unwrap()["outbox"], before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Performs one save on a copied ledger in the directory named by SWARM_RETENTION_REPLAY_DIR.
    #[test]
    #[ignore = "replays a copied production ledger"]
    fn replay_one_save_on_a_copied_ledger() {
        let dir = PathBuf::from(std::env::var("SWARM_RETENTION_REPLAY_DIR").unwrap());
        let file = dir.join("rust-text-v1.json");
        let data = runtime::read_json(&file).unwrap();
        let id = &data["identity"];
        let cfg = Config(
            json!({"installation_id":id[0],"application_id":id[1],"owner_id":id[2],
            "dm_channel_id":id[3],"daemon_socket":id[4]}),
        );
        let before = std::fs::metadata(&file).unwrap().len();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.save(data.clone()).unwrap();
        let after = runtime::read_json(&file).unwrap();
        eprintln!(
            "bytes {before} -> {}, outbox rows {} -> {}",
            std::fs::metadata(&file).unwrap().len(),
            outbox_len(&data),
            outbox_len(&after)
        );
        for key in ["messages", "manager"] {
            assert_eq!(after[key], data[key], "{key}");
        }
        Inbox::open(&dir, &cfg).unwrap();
    }

    #[test]
    fn storage_limit_error_names_section_sizes_when_nothing_is_retirable() {
        let (dir, cfg, inbox) = ledger();
        let file = dir.join("rust-text-v1.json");
        let mut data = inbox.data.clone();
        drop(inbox);
        fill(&mut data, MAX_STORE_BYTES - 200);
        runtime::write_json(&file, &data).unwrap();
        let original = std::fs::read(&file).unwrap();

        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let error = inbox.admit(&dm("101")).unwrap_err().to_string();
        assert!(
            error.contains("storage limit") && error.contains("messages"),
            "{error}"
        );
        assert_eq!(std::fs::read(&file).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
