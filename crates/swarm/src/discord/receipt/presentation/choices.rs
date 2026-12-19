//! A choice is a scoped informational answer, never a terminal action or a tool approval.
use super::*;

pub(in crate::discord) enum Answer<'a> {
    Click { id: u64, custom_id: &'a str },
    Reply(&'a Value),
}

pub(in crate::discord) fn answer_id(id: &str) -> bool {
    id.strip_prefix("choice_")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn scope(proof: &Value) -> io::Result<String> {
    let c = &proof["control"];
    let mut p = event(proof).clone();
    let obj = p.as_object_mut().ok_or_else(bad)?;
    obj.shift_remove("revision");
    obj.shift_remove("expires_in");
    hash(&json!([
        "question-v1",
        task(proof)?,
        p,
        proof["source_id"],
        proof["binding"],
        c["owner_revision"],
        c["worker"]
    ]))
}

fn latest<'a>(data: &'a Value, key: &str) -> Option<(&'a String, &'a Value)> {
    rows(&data["decisions"])
        .filter(|(_, d)| d["task"] == key)
        .max_by_key(|(_, d)| d["revision"].as_u64())
}

pub(super) fn duplicate(data: &Value, proof: &Value) -> io::Result<bool> {
    let Some((_, d)) = latest(data, &task(proof)?) else {
        return Ok(false);
    };
    if d["scope"] == scope(proof)? {
        return Ok(true);
    }
    if event(proof)["revision"].as_u64() <= d["revision"].as_u64() {
        return Err(bad());
    }
    Ok(false)
}

pub(super) fn payload(entry: &Value, disabled: bool) -> io::Result<Value> {
    let key = field(entry, "proof_digest");
    let p = event(&entry["proof"]);
    let mut buttons = Vec::new();
    if p["action_kind"] == "steer" {
        for (i, choice) in p["choices"].as_array().ok_or_else(bad)?.iter().enumerate() {
            buttons.push(button(
                key,
                &format!("{} · {}", i + 1, choice.as_str().ok_or_else(bad)?),
                &(i + 1).to_string(),
                disabled,
            )?);
        }
        let mut decline = button(key, "Decline", "decline", disabled)?;
        decline["style"] = json!(4);
        buttons.push(decline);
    }
    Ok(message(
        field(entry, "body"),
        buttons,
        p["kind"] == "answer" && entry["proof"]["arguments"]["final"] == false,
    ))
}

pub(super) fn disable(next: &mut Value, nonce: &str, now: u64) -> io::Result<()> {
    let entry = &next["outbox"][nonce];
    if entry["state"] == "prepared" {
        next["outbox"][nonce]["state"] = json!("withdrawn");
        next["outbox"][nonce]["retry_at"] = Value::Null;
        return Ok(());
    }
    if event(&entry["proof"])["action_kind"] != "steer" || entry["state"] != "sent" {
        return Ok(());
    }
    let id = field(entry, "message_id").to_owned();
    let key = field(entry, "proof_digest").to_owned();
    let generation = field(&entry["proof"]["control"], "generation").to_owned();
    let disabled = payload(entry, true)?;
    views::stage(next, &key, &generation, Some(&id), &disabled, now)
}

fn deadline(proof: &Value) -> io::Result<u64> {
    let now = proof["control"]["created"].as_u64().ok_or_else(bad)?;
    let seconds = event(proof)["expires_in"].as_u64().ok_or_else(bad)?;
    now.checked_add(seconds.checked_mul(1000).ok_or_else(bad)?)
        .ok_or_else(bad)
}

pub(super) fn stage(data: &mut Value, nonce: &str, key: &str) -> io::Result<()> {
    let proof = &data["outbox"][nonce]["proof"];
    if duplicate(data, proof)? {
        return Err(bad());
    }
    let now = proof["control"]["created"].as_u64().ok_or_else(bad)?;
    let p = event(proof);
    let status = if p["action_kind"] == "steer" {
        "open"
    } else {
        "manual"
    };
    let decision = json!({"version":1,"task":key,"revision":p["revision"],"scope":scope(proof)?,
        "state":status,"expires":deadline(proof)?});
    if let Some((old, prior)) = latest(data, key) {
        let old = old.clone();
        let previous = field(prior, "state");
        if matches!(previous, "open" | "manual" | "recorded") {
            let id = field(prior, "answer_id").to_owned();
            if !id.is_empty() && data["messages"][&id]["state"] == "prepared" {
                data["messages"][&id]["state"] = json!("withdrawn");
            }
            data["decisions"][&old]["state"] = json!("superseded");
            disable(data, &old, now)?;
        }
    }
    if rows(&data["decisions"]).count() >= MAX_CARDS {
        compact(data, now);
    }
    if rows(&data["decisions"])
        .filter(|(_, d)| d["state"] != "retired")
        .count()
        >= MAX_CARDS
    {
        return Err(invalid("Discord decision capacity reached"));
    }
    data["decisions"][nonce] = decision;
    Ok(())
}

pub(super) fn validate(data: &Value) -> io::Result<()> {
    for (nonce, d) in rows(&data["decisions"]) {
        if d["state"] == "retired" {
            let never_posted = d["never_posted"] == true
                && d.get("message_id").is_none()
                && runtime::valid_id(field(d, "generation"))
                && data["outbox"][nonce].is_null();
            if !(never_posted || snowflake(field(d, "message_id")) && d["never_posted"].is_null())
                || !d["revision"].is_u64()
                || field(d, "task").len() != 64
                || field(d, "scope").len() != 64
            {
                return Err(bad());
            }
            continue;
        }
        let entry = &data["outbox"][nonce];
        let proof = &entry["proof"];
        if d["version"] != 1
            || event(proof)["kind"] != "decision"
            || task(proof)? != d["task"]
            || d["scope"] != scope(proof)?
            || d["revision"] != event(proof)["revision"]
            || d["expires"] != deadline(proof)?
            || d["message_id"] != entry["message_id"]
            || !matches!(
                field(d, "state"),
                "open"
                    | "manual"
                    | "recorded"
                    | "declined"
                    | "superseded"
                    | "expired"
                    | "invalidated"
            )
            || matches!(field(d, "state"), "open" | "recorded" | "declined")
                && event(proof)["action_kind"] != "steer"
            || matches!(field(d, "state"), "open" | "manual" | "expired")
                && (!d["answer"].is_null() || !d["answer_id"].is_null())
            || d["state"] == "declined" && (d["answer"]["option"] != 0 || !d["answer_id"].is_null())
            || !d["confirmed"].is_null() && !verified_confirmation(data, nonce, d)
            || (d["state"] == "recorded" && !valid_answer(data, field(d, "answer_id")))
        {
            return Err(bad());
        }
    }
    Ok(())
}

fn verified_confirmation(data: &Value, nonce: &str, d: &Value) -> bool {
    let id = field(d, "answer_id");
    let row = &data["messages"][id];
    let proof = &data["outbox"][nonce]["proof"];
    let evidence = &d["confirmed"];
    if row["state"] != "accepted" || evidence["answer"] != id || !valid_answer(data, id) {
        return false;
    }
    if proof["control"]["worker"].is_object() {
        evidence["worker"] == proof["control"]["worker"]["digest"]
            && evidence["settled"]
                .as_str()
                .is_some_and(|t| !t.is_empty() && t != "0001-01-01T00:00:00Z")
    } else {
        evidence["native_input_id"] == row["native_input_id"]
            && evidence["turn"] == row["native_turn_id"]
            && evidence["turn"].is_string()
    }
}

pub(super) fn compact(data: &mut Value, now: u64) {
    // Never-sent cards need a revision fence but have no Discord message to reserve.
    let withdrawn = rows(&data["decisions"])
        .filter_map(|(nonce, d)| {
            let entry = &data["outbox"][nonce];
            let proof = &entry["proof"];
            let pinned = [
                &data["manager"]["input"],
                &data["manager"]["retirement"]["exhausted_input"],
            ]
            .iter()
            .any(|input| {
                input["final_nonce"] == *nonce
                    || input["publication_nonces"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|id| id == nonce))
                    || input["turn_id"] == proof["turn_id"]
                        && input["composer"]["manager_admission"]["nonce"]
                            == proof["call_receipt"]["native_input_id"]
            });
            (!pinned
                && matches!(field(d, "state"), "superseded" | "expired" | "invalidated")
                && d["message_id"].is_null()
                && d["answer"].is_null()
                && entry["state"] == "withdrawn"
                && entry["message_id"].is_null()
                && entry["retry_at"].is_null()
                && ["gateway_seen", "rest_acknowledged", "history_seen"]
                    .iter()
                    .all(|k| entry[*k].is_null())
                && event(proof)["kind"] == "decision"
                && verify_publication(nonce, entry).is_ok()
                && task(proof).is_ok_and(|task| d["task"] == task)
                && d["revision"] == event(proof)["revision"])
                .then(|| nonce.clone())
        })
        .collect::<Vec<_>>();
    for nonce in withdrawn {
        let d = &data["decisions"][&nonce];
        let retired = json!({"state":"retired","never_posted":true,"task":d["task"],
            "scope":d["scope"],"revision":d["revision"],"generation":data["outbox"][&nonce]["proof"]["control"]["generation"]});
        data["decisions"][&nonce] = retired;
        data["outbox"].as_object_mut().unwrap().shift_remove(&nonce);
    }
    let eligible = rows(&data["decisions"])
        .filter(|(nonce, d)| {
            let id = field(d, "answer_id");
            let inactive = ![
                &data["manager"]["input"],
                &data["manager"]["retirement"]["exhausted_input"],
            ]
            .iter()
            .any(|input| {
                input["source_id"] == id
                    || input["final_nonce"] == **nonce
                    || input["publication_nonces"]
                        .as_array()
                        .is_some_and(|list| list.iter().any(|item| item == *nonce))
            });
            inactive
                && (matches!(
                    field(d, "state"),
                    "declined" | "manual" | "expired" | "superseded" | "invalidated"
                ) || d["state"] == "recorded" && verified_confirmation(data, nonce, d))
                && (id.is_empty()
                    || matches!(
                        field(&data["messages"][id], "state"),
                        "withdrawn" | "rejected"
                    )
                    || verified_confirmation(data, nonce, d))
                && d["expires"]
                    .as_u64()
                    .is_some_and(|at| now.saturating_sub(at) > 24 * HOUR)
                && snowflake(field(d, "message_id"))
        })
        .map(|(nonce, _)| nonce.clone())
        .collect::<Vec<_>>();
    for nonce in eligible {
        let key = field(&data["outbox"][&nonce], "proof_digest").to_owned();
        if views::retire(data, &key) {
            let d = &mut data["decisions"][nonce];
            *d = json!({"task":d["task"],"scope":d["scope"],"revision":d["revision"],
                "message_id":d["message_id"],"state":"retired"});
        }
    }
}

pub(super) fn snapshot(data: &Value, generation: &str, now: u64) -> Vec<Value> {
    rows(&data["decisions"]).filter_map(|(nonce,d)|{
        let entry=&data["outbox"][nonce];
        let proof=&entry["proof"];
        if proof["control"]["generation"]!=generation || d["state"]=="retired" {return None;}
        let live=current(data,proof,generation);
        let status=match field(d,"state") {
            "open" if !live => "unavailable",
            "open" if d["expires"].as_u64()?<=now => "expired",
            "open" if entry["state"]!="sent" => "publication pending",
            "recorded" => {
                let row=&data["messages"][field(d,"answer_id")];
                match field(row,"state") {
                    "accepted" if d["confirmed"].is_object() => "confirmed",
                    "accepted" => "accepted",
                    "sending" => "delivery pending",
                    "prepared" if live => "recorded",
                    _ => "held",
                }
            }
            status=>status,
        };
        let buttons=if status=="open" {payload(entry,false).ok()?["components"][0]["components"].clone()}else{json!([])};
        let p=event(proof);
        let headline=if p["action_kind"]=="steer" {&p["question"]} else {&entry["body"]};
        Some(json!({"message_id":entry["message_id"],"source_id":proof["source_id"],"state":status,"headline":headline,
            "expires":d["expires"],"choices":buttons}))
    }).collect()
}

pub(super) fn card_matches(data: &Value, card: &Value, expected: &Value) -> bool {
    card["author"]["bot"] == true
        && card["author"]["id"] == data["identity"][1]
        && card
            .get("application_id")
            .is_none_or(|id| *id == data["identity"][1])
        && card["channel_id"] == data["identity"][3]
        && card["guild_id"].is_null()
        && card["webhook_id"].is_null()
        && card["type"] == 0
        && snowflake(field(card, "id"))
        && views::matches(card, expected)
}

fn exact_source(data: &Value, proof: &Value, source: &Value) -> bool {
    let id = field(proof, "source_id");
    let saved = &data["messages"][id];
    source["id"] == id
        && saved["revision"] == proof["control"]["owner_revision"]
        && super::super::replies::matches_owner(&data["identity"], saved, source).unwrap_or(false)
}

fn reply(data: &Value, card: &Value, msg: &Value) -> io::Result<(u64, usize)> {
    if super::super::replies::reply_reference(msg) != card["id"].as_str()
        || msg["channel_id"] != card["channel_id"]
        || msg["author"]["id"] != data["identity"][2]
        || !msg["webhook_id"].is_null()
        || !msg["application_id"].is_null()
        || !msg["interaction"].is_null()
        || !msg["interaction_metadata"].is_null()
        || msg["author"].get("bot").is_some_and(|v| v != false)
        || msg["author"].get("system").is_some_and(|v| v != false)
        || !msg["edited_timestamp"].is_null()
        || msg["attachments"] != json!([])
    {
        return Err(bad());
    }
    let index = match field(msg, "content") {
        "choice 1" => 1,
        "choice 2" => 2,
        "choice 3" => 3,
        "choice 4" => 4,
        _ => return Err(bad()),
    };
    Ok((field(msg, "id").parse().map_err(|_| bad())?, index))
}

fn selected(data: &Value, card: &Value, entry: &Value, answer: Answer<'_>) -> io::Result<Value> {
    let p = event(&entry["proof"]);
    let options = p["choices"].as_array().ok_or_else(bad)?;
    let (kind, id, index) = match answer {
        Answer::Click { id, custom_id } => {
            let active = payload(entry, false)?;
            let i = active["components"][0]["components"]
                .as_array()
                .ok_or_else(bad)?
                .iter()
                .position(|o| o["custom_id"] == custom_id)
                .ok_or_else(bad)?;
            ("click", id, if i == options.len() { 0 } else { i + 1 })
        }
        Answer::Reply(msg) => {
            let (id, i) = reply(data, card, msg)?;
            ("reply", id, i)
        }
    };
    if index > options.len() || id <= field(card, "id").parse::<u64>().map_err(|_| bad())? {
        return Err(bad());
    }
    let event = json!({"version":1,"source":kind,"id":id.to_string(),"card":card["id"],"option":index,
        "nonce":publication_nonce(&entry["proof"])?,"proof_digest":entry["proof_digest"]});
    Ok(event)
}

fn answer_text(entry: &Value, answer: &Value) -> io::Result<String> {
    let p = event(&entry["proof"]);
    let index = answer["option"]
        .as_u64()
        .and_then(|n| n.checked_sub(1))
        .ok_or_else(bad)?;
    let choice = p["choices"][index as usize].as_str().ok_or_else(bad)?;
    Ok(crate::manager_prompt::decision(
        field(p, "question"),
        field(p, "scope"),
        choice,
        entry["proof"]["control"]["worker"].is_object(),
    ))
}

fn valid_answer(data: &Value, id: &str) -> bool {
    let row = &data["messages"][id];
    let answer = &row["decision_origin"];
    let nonce = field(answer, "nonce");
    let d = &data["decisions"][nonce];
    let entry = &data["outbox"][nonce];
    answer_id(id)
        && answer["version"] == 1
        && d["answer_id"] == id
        && d["answer"] == *answer
        && answer["proof_digest"] == entry["proof_digest"]
        && answer["card"] == entry["message_id"]
        && entry["state"] == "sent"
        && event(&entry["proof"])["action_kind"] == "steer"
        && hash(answer)
            .is_ok_and(|revision| format!("choice_{revision}") == id && row["revision"] == revision)
        && (row["state"] == "withdrawn" && row["text"].is_null()
            || answer_text(entry, answer).is_ok_and(|text| row["text"] == text))
}

impl Inbox {
    /// The caller verifies the private interaction envelope and holds the current grant guard.
    pub(in crate::discord) fn answer_card(
        &mut self,
        generation: &str,
        card: &Value,
        source: &Value,
        answer: Answer<'_>,
    ) -> io::Result<&'static str> {
        let _writer = self.late_writer()?;
        let mut matches =
            rows(&self.data["decisions"]).filter(|(_, d)| d["message_id"] == card["id"]);
        let (nonce, d) = matches.next().ok_or_else(bad)?;
        let entry = &self.data["outbox"][nonce];
        let proof = &entry["proof"];
        if matches.next().is_some()
            || d["state"] == "retired"
            || !current(&self.data, proof, generation)
            || !exact_source(&self.data, proof, source)
            || entry["state"] != "sent"
            || entry["message_id"] != card["id"]
            || !self.within_consent(field(card, "id"))
            || event(proof)["action_kind"] != "steer"
            || !self.matches_owner_admission(
                field(proof, "source_id"),
                &proof["control"]["owner_revision"],
                "accepted",
            )
        {
            return Err(bad());
        }
        drop(matches);
        let chosen = selected(&self.data, card, entry, answer)?;
        let decline = chosen["option"] == 0;
        let result = if decline {
            "Declined."
        } else {
            "Decision recorded. Awaiting confirmation."
        };
        let active = card_matches(&self.data, card, &payload(entry, false)?)
            && card["edited_timestamp"].is_null();
        if matches!(field(d, "state"), "recorded" | "declined")
            && d["answer"] == chosen
            && (active || card_matches(&self.data, card, &payload(entry, true)?))
        {
            return Ok(result);
        }
        if d["state"] != "open"
            || !active
            || rows(&self.data["decisions"]).any(|(_, other)| other["answer"]["id"] == chosen["id"])
            || latest(&self.data, field(d, "task")).is_none_or(|(key, _)| key != nonce)
        {
            return Err(bad());
        }
        let now = now_ms();
        if now < proof["control"]["created"].as_u64().ok_or_else(bad)? || now >= deadline(proof)? {
            return Err(bad());
        }
        let mut next = self.data.clone();
        let decision = &mut next["decisions"][nonce];
        decision["answer"] = chosen.clone();
        decision["state"] = json!(if decline { "declined" } else { "recorded" });
        if !decline {
            if rows(&self.data["messages"]).count() >= MAX_RECORDS {
                return Err(invalid("Discord admission limit reached"));
            }
            let revision = hash(&chosen)?;
            let id = format!("choice_{revision}");
            if !self.message(&id).is_null() {
                return Err(bad());
            }
            decision["answer_id"] = json!(id);
            if chosen["source"] == "reply" && self.data["identity"][6].is_null() {
                decision["acknowledge"] = json!(true);
            }
            let [_, _, owner, channel, supervisor] = self.identity();
            next["messages"][&id] = json!({"operation_id":id,"revision":revision,"decision_origin":chosen,
                "text":answer_text(entry,&decision["answer"])?,"route":{"guild_id":"","channel_id":channel},
                "author":{"id":owner},"authority":"owner_direct","supervisor_socket":supervisor,"state":"prepared"});
        }
        disable(&mut next, nonce, now)?;
        if now_ms() >= deadline(proof)?
            || serde_json::to_vec(&next["decisions"])?.len() > SECTION_LIMIT
        {
            return Err(bad());
        }
        self.write_locked(next)?;
        Ok(result)
    }

    pub(in crate::discord) fn check_choice(
        &self,
        row: &Value,
        generation: &str,
        card: &Value,
        source: &Value,
    ) -> io::Result<()> {
        let id = field(row, "operation_id");
        let answer = &row["decision_origin"];
        let nonce = field(answer, "nonce");
        let entry = &self.data["outbox"][nonce];
        let proof = &entry["proof"];
        if !valid_answer(&self.data, id)
            || self.data["decisions"][nonce]["state"] != "recorded"
            || !current(&self.data, proof, generation)
            || !exact_source(&self.data, proof, source)
            || entry["message_id"] != card["id"]
            || !(card_matches(&self.data, card, &payload(entry, true)?)
                || (card["edited_timestamp"].is_null()
                    && card_matches(&self.data, card, &payload(entry, false)?)))
        {
            return Err(bad());
        }
        Ok(())
    }
}

pub(in crate::discord) fn verify_answer_input(
    data: &Value,
    scope: &Value,
    root: &Path,
    composer: &Value,
    bound: bool,
) -> io::Result<()> {
    let input = &data["manager"]["input"];
    let id = field(input, "source_id");
    let row = &data["messages"][id];
    let answer = &row["decision_origin"];
    let nonce = field(answer, "nonce");
    let entry = &data["outbox"][nonce];
    let proof = &entry["proof"];
    let place = Path::new(field(&scope["launch"]["manager"], "auth_file"))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(bad)?;
    let cfg = registration::presentation_config(place, root, field(scope, "installation_id"))?;
    let generation = if bound {
        registration::bound_generation(place, &cfg)?
    } else {
        registration::presentation_generation(place, &cfg)?
    }
    .ok_or_else(bad)?;
    if !valid_answer(data, id)
        || !current(data, proof, &generation)
        || data["decisions"][nonce]["state"] != "recorded"
        || row["state"] != "sending"
        || answer != &composer["origin"]["decision"]
        || !composer["origin"]["message_id"].is_null()
        || !composer["origin"]["voice"].is_null()
        || !composer["origin"]["worker_wake"].is_null()
        || proof["binding"] != composer["manager_admission"]["binding"]
        || !field(scope, "guild_id").is_empty()
        || data["version"] != 4
    {
        return Err(bad());
    }
    verify_publication(nonce, entry)?;
    check_worker(root, &proof["control"]["worker"])?;
    Ok(())
}

pub(in crate::discord) fn check_worker(root: &Path, worker: &Value) -> io::Result<()> {
    if !worker.is_null() {
        let note = mail_store::lookup(root, &worker["binding"], field(worker, "id"))?;
        if note["Kind"] != "needs-input"
            || worker["digest"] != mail_wake::note_digest(&note)?
            || worker["key"] != mail_wake::key(&note)?
            || worker["sequence"] != note["Sequence"]
            || worker["binding"] != mail_wake::identity(&note)
        {
            return Err(bad());
        }
        if matches!(field(&note, "State"), "answered" | "superseded") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                crate::providers::codex_receipt::StaleChoice,
            ));
        }
        if !matches!(field(&note, "State"), "queued" | "ingested") {
            return Err(bad());
        }
    }
    Ok(())
}

impl Inbox {
    pub(in crate::discord) fn consume_choice_refusal(
        &mut self,
        receipt: &Value,
    ) -> io::Result<bool> {
        let input = &self.manager()["input"];
        let composer = &input["composer"];
        let id = field(input, "source_id");
        let row = self.message(id);
        if !answer_id(id)
            || !input["turn_id"].is_null()
            || !input["worker_wake"].is_null()
            || !valid_answer(&self.data, id)
            || row["state"] != "sending"
            || row["native_input_id"] != composer["manager_admission"]["nonce"]
            || row["native_binding"] != composer["manager_admission"]["binding"]
            || row["decision_origin"] != composer["origin"]["decision"]
            || !crate::providers::codex_receipt::exact_choice_rejection(
                field(input, "operation"),
                composer,
                receipt,
            )?
        {
            return Ok(false);
        }
        let nonce = field(&row["decision_origin"], "nonce");
        let mut next = self.data.clone();
        next["decisions"][nonce]["state"] = json!("invalidated");
        next["messages"][id]["state"] = json!("rejected");
        next["messages"][id]["refusal"] = receipt.clone();
        next["manager"]["input"] = Value::Null;
        self.save(next)?;
        Ok(true)
    }

    pub(in crate::discord) fn answer_preflight(
        &self,
        cfg: &Config,
        card: &Value,
    ) -> io::Result<String> {
        let (nonce, _) = rows(&self.data["decisions"])
            .find(|(_, d)| d["message_id"] == card["id"])
            .ok_or_else(bad)?;
        let entry = &self.data["outbox"][nonce];
        let proof = &entry["proof"];
        if event(proof)["action_kind"] != "steer"
            || entry["state"] != "sent"
            || !card_matches(&self.data, card, &payload(entry, false)?)
                && !card_matches(&self.data, card, &payload(entry, true)?)
        {
            return Err(bad());
        }
        if self.data["decisions"][nonce]["answer"].is_object() {
            return Ok(field(proof, "source_id").to_owned());
        }
        let binding = &proof["binding"];
        let manager = crate::discord::manager::Manager::new(cfg)?;
        let status = manager.runtime(
            field(binding, "session"),
            field(binding, "session_instance"),
            &self.manager()["launch"],
        )?;
        if status["binding"] != *binding
            || status["turn"]["externally_steered"] == true
            || status["provider_exhausted"] == true
        {
            return Err(bad());
        }
        manager.verify_choice_worker(&proof["control"]["worker"])?;
        check_worker(&manager.mailbox_root()?, &proof["control"]["worker"])?;
        Ok(field(proof, "source_id").to_owned())
    }

    pub(in crate::discord) fn answer_replied_card(
        &mut self,
        source: &Value,
        current: &mut impl FnMut(&str) -> io::Result<Option<Value>>,
        verify: impl FnOnce(&str) -> bool,
    ) -> io::Result<bool> {
        let target = field(&source["message_reference"], "message_id");
        if !snowflake(target) || !reserved(&self.data, target) || !snowflake(field(source, "id")) {
            return Ok(false);
        }
        let Some((nonce, _)) =
            rows(&self.data["decisions"]).find(|(_, d)| d["message_id"] == target)
        else {
            return Ok(false);
        };
        let owner = field(&self.data["outbox"][nonce]["proof"], "source_id").to_owned();
        if !snowflake(&owner) {
            return Ok(false);
        }
        let dir = self.place_dir();
        let root = if self.data["identity"][6].is_string() {
            dir.parent().ok_or_else(bad)?
        } else {
            dir
        };
        let cfg = Config(runtime::read_json(&root.join("config.json"))?);
        cfg.validate()?;
        let cfg = if let Some(agent) = self.data["identity"][6].as_str() {
            crate::discord::controls::slots::select(&cfg, agent)?
        } else {
            cfg
        };
        let generation = match registration::presentation_generation(dir, &cfg) {
            Ok(Some(generation)) => generation,
            Ok(None) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(fresh) = current(field(source, "id"))? else {
            return Ok(false);
        };
        let Some(original) = current(&owner)? else {
            return Ok(false);
        };
        if fresh["id"] != source["id"]
            || fresh["content"] != source["content"]
            || !self.current_personal(self.message(&owner), &original, &mut *current)?
        {
            return Ok(false);
        }
        let Some(card) = current(target)? else {
            return Ok(false);
        };
        if card["id"] != target
            || reply(&self.data, &card, source).is_err()
            || reply(&self.data, &card, &fresh).is_err()
            || !verify(&generation)
        {
            return Ok(false);
        }
        match self.answer_preflight(&cfg, &card) {
            Ok(id) if id == owner => {}
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => return Ok(false),
            Err(err) => return Err(err),
        }
        let _guard = registration::lock_presentation(dir, &cfg, &generation)?;
        match self.answer_card(&generation, &card, &original, Answer::Reply(&fresh)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(in crate::discord) fn choice_current(
        &self,
        cfg: &Config,
        row: &Value,
        mut read: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<()> {
        let answer = &row["decision_origin"];
        let entry = &self.data["outbox"][field(answer, "nonce")];
        let proof = &entry["proof"];
        let generation = field(&proof["control"], "generation");
        let mut read = |id: &str| read(id).map_err(io::Error::other);
        if registration::presentation_generation(self.place_dir(), cfg)
            .map_err(io::Error::other)?
            .as_deref()
            != Some(generation)
        {
            return Err(bad());
        }
        let card = read(field(answer, "card"))?.ok_or_else(bad)?;
        let source = read(field(proof, "source_id"))?.ok_or_else(bad)?;
        if answer["source"] == "reply" {
            let owner = read(field(answer, "id"))?.ok_or_else(bad)?;
            if selected(&self.data, &card, entry, Answer::Reply(&owner))? != *answer {
                return Err(bad());
            }
        }
        if !self.current_personal(self.message(field(proof, "source_id")), &source, read)? {
            return Err(bad());
        }
        self.check_choice(row, generation, &card, &source)?;
        Ok(())
    }

    pub(in crate::discord) fn check_choice_cutover(
        &self,
        manager: &crate::discord::manager::Manager,
        row: &Value,
    ) -> io::Result<&str> {
        let answer = &row["decision_origin"];
        let nonce = field(answer, "nonce");
        let proof = &self.data["outbox"][nonce]["proof"];
        let worker = &proof["control"]["worker"];
        let generation = field(&proof["control"], "generation");
        if !valid_answer(&self.data, field(row, "operation_id"))
            || self.data["decisions"][nonce]["state"] != "recorded"
            || !current(&self.data, proof, generation)
        {
            return Err(bad());
        }
        if worker.is_object() {
            manager.verify_choice_worker(worker)?;
            check_worker(&manager.mailbox_root()?, worker)?;
        }
        Ok(generation)
    }

    pub(in crate::discord) fn choice_worker_reply(
        &mut self,
        cfg: &Config,
        root: &Path,
        input: &Value,
        args: &Value,
    ) -> io::Result<Value> {
        let origin = &input["composer"]["origin"];
        let selection = &origin["decision"];
        let nonce = field(selection, "nonce");
        let entry = &self.data["outbox"][nonce];
        let proof = &entry["proof"];
        let worker = &proof["control"]["worker"];
        let index = selection["option"]
            .as_u64()
            .and_then(|i| i.checked_sub(1))
            .ok_or_else(bad)?;
        let chosen = &event(proof)["choices"][index as usize];
        if input != &self.manager()["input"]
            || args != &json!({"text":chosen})
            || !chosen.is_string()
            || worker.is_null()
            || self.data["decisions"][nonce]["state"] != "recorded"
        {
            return Err(bad());
        }
        let generation = field(&proof["control"], "generation");
        crate::discord::manager::Manager::new(cfg)?.verify_choice_worker(worker)?;
        let _guard = registration::lock_presentation(self.place_dir(), cfg, generation)?;
        relay(root, worker, chosen)
    }

    pub(in crate::discord) fn expire_choices(&mut self, now: u64) -> io::Result<()> {
        let mut update = None;
        for (nonce, d) in rows(&self.data["decisions"]) {
            if matches!(field(d, "state"), "open" | "manual")
                && d["expires"].as_u64().is_some_and(|time| time <= now)
            {
                let next = update.get_or_insert_with(|| self.data.clone());
                next["decisions"][nonce]["state"] = json!("expired");
                disable(next, nonce, now)?;
            }
        }
        if let Some(next) = update {
            self.save(next)?;
        }
        Ok(())
    }

    pub(in crate::discord) fn invalidate_cards_for_source(
        &mut self,
        owner_id: &str,
    ) -> io::Result<()> {
        let mut update = None;
        for (nonce, d) in rows(&self.data["decisions"]) {
            if self.data["outbox"][nonce]["proof"]["source_id"] != owner_id
                || d["confirmed"].is_object()
                || !matches!(field(d, "state"), "open" | "manual" | "recorded")
            {
                continue;
            }
            let next = update.get_or_insert_with(|| self.data.clone());
            next["decisions"][nonce]["state"] = json!("invalidated");
            let answer = field(d, "answer_id");
            if !answer.is_empty() && next["messages"][answer]["state"] == "prepared" {
                next["messages"][answer]["state"] = json!("withdrawn");
            }
            disable(next, nonce, now_ms())?;
        }
        if let Some(next) = update {
            self.save(next)?;
        }
        Ok(())
    }

    pub(in crate::discord) fn maintain_choices(
        &mut self,
        _cfg: &Config,
        root: &Path,
        now: u64,
    ) -> io::Result<()> {
        self.expire_choices(now)?;
        let mut update = None;
        for (nonce, d) in rows(&self.data["decisions"]) {
            if d["state"] != "recorded" || !d["confirmed"].is_null() {
                continue;
            }
            let proof = &self.data["outbox"][nonce]["proof"];
            let worker = &proof["control"]["worker"];
            if !worker.is_object() || self.message(field(d, "answer_id"))["state"] != "accepted" {
                continue;
            }
            let Ok(note) = mail_store::lookup(root, &worker["binding"], field(worker, "id")) else {
                continue;
            };
            let i = d["answer"]["option"]
                .as_u64()
                .and_then(|n| n.checked_sub(1))
                .ok_or_else(bad)?;
            if note["State"] == "answered"
                && note["Answer"] == event(proof)["choices"][i as usize]
                && note["Settled"]
                    .as_str()
                    .is_some_and(|time| !time.is_empty() && time != "0001-01-01T00:00:00Z")
                && mail_wake::note_digest(&note)? == worker["digest"]
            {
                let mut next = self.data.clone();
                next["decisions"][nonce]["confirmed"] = json!({"worker":worker["digest"],"settled":note["Settled"],"answer":d["answer_id"]});
                update = Some(next);
                break;
            }
        }
        if let Some(next) = update {
            self.save(next)?;
        }
        Ok(())
    }

    pub(in crate::discord) fn has_decisions(&self) -> bool {
        self.data["decisions"].is_object()
    }

    pub(in crate::discord) fn keeps_manager_for_controls(&self, now: u64) -> bool {
        rows(&self.data["decisions"]).any(|(_, d)| {
            d["state"] == "open" && d["expires"].as_u64().is_some_and(|time| time > now)
        }) || rows(&self.data["watches"]).any(|(_, w)| {
            w["mode"] != "stop" && rows(&w["jobs"]).any(|(_, j)| j["phase"] != "finished")
        })
    }
}

pub(in crate::discord::receipt) fn confirm_answer(
    data: &mut Value,
    input: &Value,
    observation: &Value,
) -> io::Result<()> {
    let id = field(input, "source_id");
    let row = &data["messages"][id];
    let nonce = field(&row["decision_origin"], "nonce");
    let entry = &data["outbox"][nonce];
    if !valid_answer(data, id)
        || observation["state"] != "completed"
        || observation["native_input_id"] != row["native_input_id"]
        || observation["native_turn_id"] != row["native_turn_id"]
        || input["turn_id"] != row["native_turn_id"]
        || input["composer"]["origin"]["decision"] != row["decision_origin"]
        || observation["external_input"]
            != input["composer"]["manager_admission"]["expected_external_input"]
    {
        return Err(bad());
    }
    if entry["proof"]["control"]["worker"].is_null() {
        let nonce = nonce.to_owned();
        let receipt = json!({"answer":id,"native_input_id":observation["native_input_id"],"turn":observation["native_turn_id"]});
        data["decisions"][nonce]["confirmed"] = receipt;
    }
    Ok(())
}

impl Inbox {
    pub(in crate::discord) fn active_card_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for (_, d) in rows(&self.data["decisions"]) {
            if !matches!(field(d, "state"), "open" | "recorded") || d["confirmed"].is_object() {
                continue;
            }
            if let Some(id) = d["message_id"].as_str() {
                ids.push(id.to_owned());
            }
            if d["answer"]["source"] == "reply" {
                ids.push(field(&d["answer"], "id").to_owned());
            }
        }
        ids
    }

    pub(in crate::discord) fn check_card_history(
        &mut self,
        id: &str,
        fresh: Option<&Value>,
    ) -> io::Result<()> {
        let Some((nonce, d)) = rows(&self.data["decisions"]).find(|(_, d)| {
            matches!(field(d, "state"), "open" | "recorded")
                && d["confirmed"].is_null()
                && (d["message_id"] == id
                    || d["answer"]["source"] == "reply" && d["answer"]["id"] == id)
        }) else {
            return Ok(());
        };
        let entry = &self.data["outbox"][nonce];
        if let Some(msg) = fresh {
            if msg["id"] != id {
                return Err(bad());
            }
            if d["message_id"] == id {
                if card_matches(&self.data, msg, &payload(entry, false)?)
                    && msg["edited_timestamp"].is_null()
                    || d["state"] == "recorded"
                        && card_matches(&self.data, msg, &payload(entry, true)?)
                {
                    return Ok(());
                }
            } else {
                let card = json!({"id":d["message_id"],"channel_id":self.data["identity"][3]});
                if selected(&self.data, &card, entry, Answer::Reply(msg))
                    .is_ok_and(|answer| d["answer"] == answer)
                {
                    return Ok(());
                }
            }
        }
        let mut next = self.data.clone();
        next["decisions"][nonce]["state"] = json!("invalidated");
        let answer = field(d, "answer_id");
        if !answer.is_empty() && next["messages"][answer]["state"] == "prepared" {
            next["messages"][answer]["state"] = json!("withdrawn");
        }
        self.save(next)
    }
}

pub(super) fn relay(root: &Path, worker: &Value, chosen: &Value) -> io::Result<Value> {
    let binding = &worker["binding"];
    let note = mail_store::lookup(root, binding, field(worker, "id"))?;
    if worker["digest"] != mail_wake::note_digest(&note)?
        || note["Kind"] != "needs-input"
        || !matches!(field(&note, "State"), "queued" | "ingested" | "answered")
    {
        return Err(bad());
    }
    let exact = mail_store::manager_note(
        root,
        field(binding, "Discussion"),
        field(binding, "Parent"),
        field(binding, "ParentInputHash"),
        &json!({"id":worker["id"],"session":binding["Session"],
                "session_instance":binding["Instance"],"attempt":binding["Attempt"],"text":chosen}),
        true,
    )?;
    if exact["state"] != "answered" || exact["id"] != worker["id"] {
        return Err(bad());
    }
    Ok(json!({"state":"recorded","delivery":"awaiting worker receipt"}))
}

pub(in crate::discord) fn recorded_reply(
    data: &Value,
    source: &Value,
) -> io::Result<Option<Value>> {
    let Some(id) = super::super::replies::reply_reference(source) else {
        return Ok(None);
    };
    let mut matches = rows(&data["decisions"]).filter(|(_, d)| d["message_id"] == id);
    let Some((nonce, d)) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(bad());
    }
    if d["state"] != "recorded"
        || d["answer"]["source"] != "reply"
        || d["answer"]["id"] != source["id"]
    {
        return Ok(None);
    }
    let row = &data["messages"][field(d, "answer_id")];
    let entry = &data["outbox"][nonce];
    verify_publication(nonce, entry)?;
    let card = json!({"id":id,"channel_id":data["identity"][3]});
    if !valid_answer(data, field(d, "answer_id"))
        || !matches!(field(row, "state"), "prepared" | "sending" | "accepted")
        || selected(data, &card, entry, Answer::Reply(source))
            .ok()
            .as_ref()
            != Some(&d["answer"])
    {
        return Ok(None);
    }
    Ok(Some(
        json!({"operation_id":row["operation_id"],"revision":row["revision"],"decision_origin":row["decision_origin"]}),
    ))
}
