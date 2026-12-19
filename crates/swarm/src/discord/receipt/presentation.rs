//! Authenticated personal delivery plans. Only the connector generates controls and receipts.
use super::*;
use crate::discord::{controls::registration, mail_wake};
use crate::ipc::spawn::now_ms;
use crate::supervisor::mail_store;

mod choices;
mod schema;
#[cfg(test)]
mod tests;
pub(super) mod watches;

pub(super) use choices::confirm_answer;
pub(in crate::discord) use choices::{Answer, answer_id, recorded_reply, verify_answer_input};
pub(crate) use schema::schema as tool_schema;
pub(super) use schema::valid;

const SECTION_LIMIT: usize = 128 << 10;
const MAX_CARDS: usize = 64;
const MAX_WATCHES: usize = 16;
const HOUR: u64 = 3_600_000;

fn bad() -> io::Error {
    invalid("Discord presentation no longer matches its authenticated source or scope")
}

fn rows(section: &Value) -> impl Iterator<Item = (&String, &Value)> {
    section.as_object().into_iter().flatten()
}

fn event(proof: &Value) -> &Value {
    &proof["arguments"]["presentation"]
}

pub(super) fn body(proof: &Value) -> String {
    if proof["control"].is_object() {
        schema::body(event(proof))
    } else {
        publication_body(&proof["arguments"])
    }
}

fn task(proof: &Value) -> io::Result<String> {
    let c = &proof["control"];
    let p = event(proof);
    let key = if p["kind"] == "risk" {
        json!([p["host"], p["resource"], p["incident"]])
    } else {
        p["key"].clone()
    };
    hash(&json!([
        "personal-v1",
        c["identity"],
        c["generation"],
        proof["binding"]["conversation_id"],
        p["kind"],
        key
    ]))
}

fn button(key: &str, label: &str, action: &str, disabled: bool) -> io::Result<Value> {
    let custom_id = hash(&json!(["button-v1", key, action]))?;
    Ok(json!({"type":2,"style":2,"custom_id":custom_id,"label":label,"disabled":disabled}))
}

fn message(content: &str, buttons: Vec<Value>, quiet: bool) -> Value {
    let rows = if buttons.is_empty() {
        json!([])
    } else {
        json!([{"type":1,"components":buttons}])
    };
    json!({"content":content,"components":rows,"flags":if quiet {4096} else {0},"allowed_mentions":{"parse":[]}})
}

pub(in crate::discord) fn reserved(data: &Value, id: &str) -> bool {
    views::reserved(data, id)
        || rows(&data["decisions"]).any(|(nonce, card)| {
            card["message_id"] == id || data["outbox"][nonce]["message_id"] == id
        })
}

fn current(data: &Value, proof: &Value, generation: &str) -> bool {
    let c = &proof["control"];
    let source = &data["messages"][field(proof, "source_id")];
    c["generation"] == generation
        && source["revision"] == c["owner_revision"]
        && source["state"] == "accepted"
        && source["authority"] == "owner_direct"
        && source["author"]["id"] == data["identity"][2]
        && data["manager"]["binding"] == proof["binding"]
        && data["manager"]["retirement"].is_null()
        && hash(&data["identity"]).is_ok_and(|digest| c["identity"] == digest)
}

pub(in crate::discord) fn valid_view(
    data: &Value,
    key: &str,
    generation: &str,
    payload: &Value,
    card: Option<&str>,
) -> bool {
    if let Some(message) = card {
        return rows(&data["decisions"]).any(|(nonce, d)| {
            let entry = &data["outbox"][nonce];
            d["message_id"] == message
                && d["state"] != "open"
                && entry["proof_digest"] == key
                && entry["proof"]["control"]["generation"] == generation
                && choices::payload(entry, true).is_ok_and(|expected| expected == *payload)
        });
    }
    watches::valid_view(data, key, generation, payload)
}

pub(super) fn verify_entry(entry: &Value) -> bool {
    let proof = &entry["proof"];
    let c = &proof["control"];
    if proof["watch_fallback"] == true {
        return c.is_null() && event(proof)["kind"] == "watch" && entry["state"] != "aggregated";
    }
    if event(proof).is_null() {
        return c.is_null() && entry["state"] != "aggregated";
    }
    let observed = ["gateway_seen", "history_seen", "rest_acknowledged"]
        .iter()
        .any(|k| entry[*k] == true);
    let receipt_ok = match field(entry, "state") {
        "sent" => observed && snowflake(field(entry, "message_id")) && entry["retry_at"].is_null(),
        "prepared" => {
            !observed
                && entry["message_id"].is_null()
                && (entry["retry_at"].is_null() || entry["retry_at"].is_u64())
        }
        "withdrawn" | "sending" | "uncertain" | "aggregated" => {
            !observed && entry["message_id"].is_null() && entry["retry_at"].is_null()
        }
        _ => false,
    };
    receipt_ok
        && c.as_object()
            .is_some_and(|o| o.len() == 5 + usize::from(c["worker"].is_object()))
        && c["version"] == 1
        && runtime::valid_id(field(c, "generation"))
        && !field(c, "owner_revision").is_empty()
        && field(c, "identity").len() == 64
        && c["created"].is_u64()
        && proof["audience"].is_null()
        && proof["voice_worker"].is_null()
        && proof["file_source"].is_null()
        && proof["source_id"].as_str().is_some_and(snowflake)
        && !field(&proof["binding"], "conversation_id").is_empty()
        && !field(&proof["binding"], "session_instance").is_empty()
        && !field(&proof["binding"], "login_epoch").is_empty()
        && (entry["state"] != "aggregated"
            || event(proof)["kind"] == "watch"
                && proof["arguments"]["final"] == true
                && c["worker"].is_object()
                && entry["message_id"].is_null()
                && entry["retry_at"].is_null()
                && entry["settlement"]["proof_digest"] == entry["proof_digest"]
                && hash(&entry["settlement"]).is_ok_and(|h| entry["settlement_digest"] == h)
                && ["rest_acknowledged", "history_seen", "gateway_seen"]
                    .iter()
                    .all(|k| entry[*k].is_null()))
}

pub(super) fn validate(data: &Value) -> io::Result<()> {
    for name in ["decisions", "watches", "incidents"] {
        let section = &data[name];
        if !section.is_null()
            && (data["version"] != 4
                || !section.is_object()
                || serde_json::to_vec(section)?.len() > SECTION_LIMIT)
        {
            return Err(bad());
        }
    }
    for (nonce, entry) in rows(&data["outbox"]) {
        let proof = &entry["proof"];
        if proof["control"].is_null() {
            continue;
        }
        if data["version"] != ROUTING_VERSION
            || proof["control"]["identity"] != hash(&data["identity"])?
            || (event(proof)["kind"] == "watch" && entry["state"] != "aggregated")
            || (event(proof)["kind"] == "decision" && data["decisions"][nonce].is_null())
            || (entry["state"] == "aggregated" && !watches::settled_locally(data, entry))
        {
            return Err(bad());
        }
    }
    for (key, nonce) in rows(&data["incidents"]) {
        let prior = &data["outbox"][nonce.as_str().ok_or_else(bad)?]["proof"];
        if event(prior)["kind"] != "risk" || task(prior)? != *key {
            return Err(bad());
        }
    }
    choices::validate(data)?;
    watches::validate(data)
}

pub(super) fn pinned(data: &Value, nonce: &str) -> bool {
    data["decisions"]
        .get(nonce)
        .is_some_and(|v| v["state"] != "retired")
        || rows(&data["incidents"]).any(|(_, id)| id == nonce)
}

pub(super) fn compact(data: &mut Value, now: u64) {
    choices::compact(data, now);
    watches::compact(data, now);
    let retired = rows(&data["incidents"])
        .filter_map(|(key, id)| {
            let entry = &data["outbox"][id.as_str()?];
            (entry["state"] == "sent"
                && entry["proof"]["control"]["created"]
                    .as_u64()
                    .is_some_and(|at| now.saturating_sub(at) >= 24 * HOUR))
            .then_some(key.clone())
        })
        .collect::<Vec<_>>();
    for key in retired {
        data["incidents"]
            .as_object_mut()
            .unwrap()
            .shift_remove(&key);
    }
}

pub(super) fn stage(data: &mut Value, nonce: &str) -> io::Result<()> {
    let entry = &data["outbox"][nonce];
    let proof = &entry["proof"];
    if proof["control"].is_null() {
        return Ok(());
    }
    if !current(data, proof, field(&proof["control"], "generation")) {
        return Err(bad());
    }
    let key = task(proof)?;
    let kind = field(event(proof), "kind").to_owned();
    data["version"] = json!(ROUTING_VERSION);
    match kind.as_str() {
        "decision" => choices::stage(data, nonce, &key)?,
        "watch" => watches::aggregate(data, nonce, &key)?,
        "risk" => data["incidents"][key] = json!(nonce),
        _ => {}
    }
    for section in ["decisions", "watches", "incidents"] {
        if serde_json::to_vec(&data[section])?.len() > SECTION_LIMIT {
            return Err(invalid("Discord presentation storage is full"));
        }
    }
    Ok(())
}

pub(super) fn observed(next: &mut Value, nonce: &str, id: &str) -> io::Result<()> {
    if !next["decisions"][nonce].is_null() {
        next["decisions"][nonce]["message_id"] = json!(id);
        if matches!(
            field(&next["decisions"][nonce], "state"),
            "superseded" | "expired" | "invalidated"
        ) {
            choices::disable(next, nonce, now_ms())?;
        }
    }
    Ok(())
}

pub(in crate::discord) fn payload(entry: &Value) -> io::Result<Value> {
    choices::payload(entry, false)
}

impl Inbox {
    pub(in crate::discord) fn place_dir(&self) -> &Path {
        self.file.parent().expect("inbox path")
    }

    pub(in crate::discord) fn presentation_snapshot(&self, generation: &str, now: u64) -> Value {
        if self.ensure_healthy().is_err() {
            return Value::Null;
        }
        json!({"decisions":choices::snapshot(&self.data,generation,now),
            "watches":watches::snapshot(&self.data,generation,now)})
    }

    pub(in crate::discord) fn recheck_publication_worker(
        &self,
        manager: &crate::discord::manager::Manager,
        input: &Value,
        publication: &Value,
    ) -> io::Result<()> {
        let decision = &input["composer"]["origin"]["decision"];
        let proof = if decision.is_object() {
            &self.data["outbox"][field(decision, "nonce")]["proof"]
        } else {
            publication
        };
        let worker = &proof["control"]["worker"];
        if worker.is_null() {
            return Ok(());
        }
        let reporting_answer = decision.is_object()
            && publication["arguments"]["final"] == true
            && event(publication).is_null()
            && publication["source_id"] == input["source_id"]
            && publication["turn_id"] == input["turn_id"]
            && publication["binding"] == proof["binding"]
            && self.message(field(input, "source_id"))["decision_origin"] == *decision;
        if event(proof)["kind"] == "decision" && !reporting_answer {
            manager.verify_choice_worker(worker)?;
        }
        let note = mail_store::lookup(
            &manager.mailbox_root()?,
            &worker["binding"],
            field(worker, "id"),
        )?;
        let expected = decision["option"]
            .as_u64()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| event(proof)["choices"].get(n as usize));
        if worker["digest"] != mail_wake::note_digest(&note)?
            || worker["key"] != mail_wake::key(&note)?
            || worker["sequence"] != note["Sequence"]
            || worker["binding"] != mail_wake::identity(&note)
            || !(matches!(field(&note, "State"), "queued" | "ingested")
                || note["State"] == "answered"
                    && expected.is_some_and(|v| v.is_string() && note["Answer"] == *v))
        {
            return Err(bad());
        }
        // A worker may exit after consuming the selected answer while its DM receipt waits on a 429.
        if reporting_answer
            && !(note["Kind"] == "needs-input"
                && note["State"] == "answered"
                && note["Settled"]
                    .as_str()
                    .is_some_and(|at| !at.is_empty() && at != "0001-01-01T00:00:00Z"))
        {
            manager.verify_choice_worker(worker)?;
        }
        Ok(())
    }

    pub(in crate::discord) fn verify_control_claim(
        &self,
        nonce: &str,
        entry: &Value,
        generation: &str,
    ) -> io::Result<()> {
        let proof = &entry["proof"];
        if proof["control"].is_object()
            && (!current(&self.data, proof, generation)
                || event(proof)["kind"] == "decision"
                    && (!matches!(
                        field(&self.data["decisions"][nonce], "state"),
                        "open" | "manual"
                    ) || self.data["decisions"][nonce]["expires"]
                        .as_u64()
                        .is_none_or(|deadline| now_ms() >= deadline)))
        {
            return Err(bad());
        }
        Ok(())
    }

    pub(in crate::discord) fn prepare_presentation(
        &self,
        proof: &mut Value,
        input: &Value,
        generation: &str,
        root: &Path,
        now: u64,
    ) -> io::Result<bool> {
        let origin = &input["composer"]["origin"];
        let wake = &input["worker_wake"];
        let id = field(input, "source_id");
        let row = self.message(id);
        let revision = if wake.is_null() {
            &origin["revision"]
        } else {
            &wake["owner_revision"]
        };
        if generation.is_empty()
            || !snowflake(id)
            || origin["message_id"] != id
            || origin["actor_id"] != self.data["identity"][2]
            || origin["kind"] != "owner_direct"
            || !self.matches_owner_admission(id, revision, "accepted")
            || !origin["voice"].is_null()
            || !row["received_files"].is_null()
            || !self.data["team_discussion"].is_null()
            || input != &self.manager()["input"]
            || proof["binding"] != self.manager()["binding"]
            || proof["turn_id"] != input["turn_id"]
            || proof["source_id"] != id
            || proof["call_receipt"]["native_input_id"]
                != input["composer"]["manager_admission"]["nonce"]
        {
            return Err(bad());
        }
        let mut control = json!({"version":1,"generation":generation,"created":now,
            "identity":hash(&self.data["identity"])?,"owner_revision":revision});
        if !wake.is_null() {
            let binding = &wake["binding"];
            let note = mail_store::lookup(root, binding, field(wake, "id"))?;
            if !wake["voice_origin"].is_null()
                || !note["Files"].is_null()
                || !matches!(field(&note, "State"), "queued" | "ingested")
                || wake["key"] != mail_wake::key(&note)?
                || wake["note_digest"] != mail_wake::note_digest(&note)?
                || self
                    .worker_mail_anchor(&proof["binding"], &note)
                    .is_none_or(|(source, _)| source != id)
                || (event(proof)["kind"] == "watch" && note["Kind"] == "needs-input")
                || (event(proof)["action_kind"] == "steer" && note["Kind"] != "needs-input")
            {
                return Err(bad());
            }
            control["worker"] = json!({"binding":binding,"id":wake["id"],"sequence":note["Sequence"],
                "key":wake["key"],"digest":wake["note_digest"]});
        }
        proof["control"] = control;
        let p = event(proof);
        if p["kind"] == "watch"
            && (wake.is_null()
                || !input["selected_note"].is_null()
                || !self.turn_publications(self.manager())?.is_empty()
                    && self.publication(&publication_nonce(proof)?).is_null())
        {
            return Err(invalid(
                "watch aggregation requires a single routine worker final",
            ));
        }
        if !self.publication(&publication_nonce(proof)?).is_null() {
            return Ok(false);
        }
        if p["kind"] == "decision" {
            return choices::duplicate(&self.data, proof);
        }
        if p["kind"] == "risk" {
            let key = task(proof)?;
            let old = &self.data["outbox"][field(&self.data["incidents"], &key)];
            let earlier = event(&old["proof"]);
            return Ok(old["state"] == "sent"
                && ["headline", "change", "details"]
                    .into_iter()
                    .all(|k| earlier[k] == p[k]));
        }
        Ok(false)
    }
}
