//! A personal reply selects one retained original. Embedded quotes never supply evidence.
use super::*;
use crate::discord::{late_mail, received_files};
use crate::ipc::field;

#[path = "receipt_history.rs"]
mod history;

const FLOOR: &str = "replies_enabled_after_message_id";
const MAX_DELIVERIES: usize = 256;
const MAX_UNRESOLVED: usize = 64;

fn digest(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) fn valid_routing(data: &Value) -> bool {
    let v4 = data["version"] == ROUTING_VERSION;
    let dm = data["identity"][3].as_str().is_some_and(snowflake);
    let enabled = v4
        && dm
        && data[FLOOR].as_str().is_some_and(snowflake)
        && data["consent_floor"].is_string()
        && boundary(&data[FLOOR]) >= boundary(&data["consent_floor"]);
    (enabled || data.get(FLOOR).is_none())
        && data.get("reply_guidance").is_none_or(|row| {
            enabled
                && row["pending"].is_boolean()
                && row["id"].as_str().is_some_and(snowflake)
                && boundary(&row["id"]) > boundary(&data[FLOOR])
        })
        && data.get("reply_deliveries").is_none_or(|index| {
            v4 && dm
                && index.as_object().is_some_and(|rows| {
                    rows.len() <= MAX_DELIVERIES
                        && rows
                            .iter()
                            .all(|(id, v)| snowflake(id) && (*v == "reserved" || digest(v)))
                })
        })
        && data["messages"].as_object().is_some_and(|rows| {
            rows.iter().all(|(id, row)| {
                row.get("reply_target").is_none() || enabled && valid_reply_source(data, id)
            })
        })
        && valid_routes(data, enabled)
}

pub(in crate::discord) fn valid_reply_source(data: &Value, id: &str) -> bool {
    let row = &data["messages"][id];
    let identity = &data["identity"];
    let target = &row["reply_target"];
    data["version"] == ROUTING_VERSION
        && data[FLOOR].as_str().is_some_and(snowflake)
        && snowflake(id)
        && boundary(&row["route"]["message_id"]) > boundary(&data[FLOOR])
        && row["route"] == json!({"guild_id":"","channel_id":identity[3],"message_id":id})
        && row["author"]["id"] == identity[2]
        && row["authority"] == "owner_direct"
        && row["supervisor_socket"] == identity[4]
        && target["message_id"].as_str().is_some_and(snowflake)
        && boundary(&target["message_id"]) < boundary(&row["route"]["message_id"])
        && target["identity"] == *identity
        && digest(&target["digest"])
        && matches!(field(target, "kind"), "human" | "publication")
        && operation(identity, id).is_ok_and(|op| row["operation_id"] == op)
        && (matches!(field(row, "state"), "withdrawn" | "cancelled")
            || row["text"].is_string()
                && owner_revision(identity, id, row)
                    .is_ok_and(|revision| row["revision"] == revision))
}

pub(in crate::discord) fn reply_reference(source: &Value) -> Option<&str> {
    let reference = &source["message_reference"];
    let id = reference["message_id"]
        .as_str()
        .filter(|id| snowflake(id))?;
    (source["type"] == 19
        && source["id"].as_str().is_some_and(snowflake)
        && boundary(&source["id"]) > boundary(&reference["message_id"])
        && source["channel_id"].as_str().is_some_and(snowflake)
        && source["guild_id"].is_null()
        && reference["guild_id"].is_null()
        && reference["channel_id"] == source["channel_id"]
        && reference.get("type").is_none_or(|kind| *kind == 0)
        && source.get("message_snapshots").is_none()
        && source.get("referenced_message").is_none_or(|embedded| {
            embedded["id"] == id
                && embedded["channel_id"] == source["channel_id"]
                && embedded["guild_id"].is_null()
                && embedded["type"] == 0
                && embedded["message_reference"].is_null()
                && embedded["message_snapshots"].is_null()
        }))
    .then_some(id)
}

fn private_message(identity: &Value, msg: &Value) -> bool {
    msg["channel_id"] == identity[3]
        && msg["guild_id"].is_null()
        && msg["webhook_id"].is_null()
        && msg["interaction"].is_null()
        && msg["interaction_metadata"].is_null()
        && msg["author"]
            .get("system")
            .is_none_or(|flag| *flag == false)
        && msg["content"].is_string()
        && msg["attachments"].is_array()
}

fn owner_message(identity: &Value, msg: &Value) -> bool {
    private_message(identity, msg)
        && msg["application_id"].is_null()
        && msg["author"]["id"] == identity[2]
        && msg["author"].get("bot").is_none_or(|flag| *flag == false)
}

fn ordinary_original(msg: &Value) -> bool {
    msg["type"] == 0
        && msg["message_reference"].is_null()
        && msg["referenced_message"].is_null()
        && msg["message_snapshots"].is_null()
        && msg
            .get("components")
            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
}

fn files_digest(files: &Value) -> io::Result<Value> {
    let files = files
        .as_array()
        .filter(|files| files.len() <= 10)
        .ok_or_else(|| invalid("invalid personal attachments"))?;
    let mut result = Vec::new();
    for file in files {
        if !file["id"].as_str().is_some_and(snowflake)
            || !file["filename"].is_string()
            || !file["size"].is_u64()
        {
            return Err(invalid("invalid personal attachment"));
        }
        result.push(json!([file["id"], file["filename"], file["size"]]));
    }
    Ok(Value::Array(result))
}

fn bot_digest(identity: &Value, msg: &Value) -> io::Result<Option<Value>> {
    if !private_message(identity, msg)
        || !ordinary_original(msg)
        || msg["author"]["id"] != identity[1]
        || !msg["application_id"].is_null() && msg["application_id"] != identity[1]
        || msg["author"]["bot"] != true
        || !msg["edited_timestamp"].is_null()
    {
        return Ok(None);
    }
    let Ok(files) = files_digest(&msg["attachments"]) else {
        return Ok(None);
    };
    Ok(Some(json!(hash(&json!([
        identity,
        msg["id"],
        msg["content"],
        files
    ]))?)))
}

pub(super) fn record_delivery(next: &mut Value, nonce: &str, msg: &Value) -> io::Result<()> {
    if next["version"] == ROUTING_VERSION && next["identity"][3].as_str().is_some_and(snowflake) {
        let evidence = bot_digest(&next["identity"], msg)?;
        next["outbox"][nonce]["reply_digest"] = evidence.unwrap_or(json!("reserved"));
    }
    Ok(())
}

fn publication_digest(identity: &Value, nonce: &str, entry: &Value) -> io::Result<Value> {
    let proof = &entry["proof"];
    if !proof["audience"].is_null()
        || !proof["arguments"]["recipient_id"].is_null()
        || !proof["arguments"]["presentation"].is_null()
            && !matches!(
                field(&proof["arguments"]["presentation"], "kind"),
                "answer" | "risk"
            )
        || !proof["kind"].is_null()
            && !matches!(
                field(proof, "kind"),
                manager_notice::KIND | ACTIVATION_HOLD_NOTICE | "unverified_reply"
            )
        || entry["state"] != "sent"
        || !entry["retry_at"].is_null()
        || !["rest_acknowledged", "gateway_seen", "history_seen"]
            .iter()
            .any(|k| entry[*k] == true)
        || verify_publication(nonce, entry).is_err()
    {
        return Ok(json!("reserved"));
    }
    // Older text receipts are exact. Legacy file receipts lack the delivered attachment IDs.
    if !proof["file_source"].is_null() {
        return Ok(entry
            .get("reply_digest")
            .filter(|v| digest(v))
            .cloned()
            .unwrap_or(json!("reserved")));
    }
    let expected = json!(hash(&json!([
        identity,
        entry["message_id"],
        entry["body"],
        []
    ]))?);
    Ok(
        if entry.get("reply_digest").is_none_or(|v| *v == expected) {
            expected
        } else {
            json!("reserved")
        },
    )
}

pub(super) fn remember(data: &mut Value, id: &str, evidence: Value) {
    if data["version"] != ROUTING_VERSION
        || !data["identity"][3].as_str().is_some_and(snowflake)
        || !snowflake(id)
    {
        return;
    }
    let index = &mut data["reply_deliveries"];
    if index.is_null() {
        *index = json!({});
    }
    if !index[id].is_null() {
        index[id] = json!("reserved");
        return;
    }
    if index.as_object().unwrap().len() >= MAX_DELIVERIES {
        let pinned: std::collections::BTreeSet<_> = data["messages"]
            .as_object()
            .unwrap()
            .values()
            .filter(|row| !matches!(field(row, "state"), "withdrawn" | "cancelled" | "rejected"))
            .filter_map(|row| row["reply_target"]["message_id"].as_str())
            .collect();
        let Some(old) = data["reply_deliveries"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|id| !pinned.contains(id.as_str()))
            .min_by_key(|id| id.parse::<u64>().unwrap_or_default())
            .cloned()
        else {
            return;
        };
        data["reply_deliveries"]
            .as_object_mut()
            .unwrap()
            .shift_remove(&old);
    }
    data["reply_deliveries"][id] = evidence;
}

pub(super) fn remember_publication(data: &mut Value, nonce: &str, entry: &Value) -> bool {
    if data["version"] != ROUTING_VERSION || !data["identity"][3].as_str().is_some_and(snowflake) {
        return true;
    }
    let id = field(entry, "message_id");
    let evidence = publication_digest(&data["identity"], nonce, entry).unwrap_or(json!("reserved"));
    remember(data, id, evidence);
    !data["reply_deliveries"][id].is_null()
        || !data["messages"]
            .as_object()
            .unwrap()
            .values()
            .any(|row| row["reply_target"]["message_id"] == id)
}

fn reserved(data: &Value, id: &str) -> bool {
    data["late_operations"]
        .as_object()
        .into_iter()
        .flat_map(|rows| rows.values())
        .any(|row| row["card"] == id || row["anchor"]["approval"]["card"] == id)
        || super::presentation::reserved(data, id)
        || data["reply_deliveries"][id] == "reserved"
}

fn operation(identity: &Value, id: &str) -> io::Result<String> {
    let scope = if identity[6].is_string() {
        identity
    } else {
        &identity[0]
    };
    Ok(format!("da_{}", &hash(&json!([scope, id]))?[..32]))
}

fn owner_revision(identity: &Value, id: &str, row: &Value) -> io::Result<String> {
    source_revision(
        json!([
            identity[2],
            row["text"],
            identity[3],
            "",
            id,
            row["edited_at"],
            "",
            row["received_files"]
        ]),
        &Value::Null,
        &row["reply_target"],
    )
}

pub(in crate::discord) fn reply_original(data: &Value, id: &str) -> io::Result<Option<Value>> {
    let identity = &data["identity"];
    if !snowflake(id)
        || !identity[3].as_str().is_some_and(snowflake)
        || !identity[1].as_str().is_some_and(snowflake)
        || !identity[2].as_str().is_some_and(snowflake)
        || !identity.as_array().is_some_and(|fields| {
            fields.len() == 5
                || fields.len() == 7
                    && data["version"] == ROUTING_VERSION
                    && identity[5] == "personal-command"
                    && matches!(identity[6].as_str(), Some("codex" | "claude"))
        })
        || !data["team_discussion"].is_null()
        || !matches!(
            data["version"].as_u64(),
            Some(VERSION | VOICE_VERSION | ROUTING_VERSION)
        )
        || !data["messages"].is_object()
        || !data["outbox"].is_object()
    {
        return Err(invalid("cannot verify personal reply index"));
    }
    let original = |kind: &str, digest: &Value| {
        json!({
            "message_id":id, "identity":identity, "kind":kind, "digest":digest
        })
    };
    if reserved(data, id) {
        return Ok(Some(original("reserved", &Value::Null)));
    }
    let row = &data["messages"][id];
    let mut entries = data["outbox"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, entry)| entry["message_id"] == id);
    let bot = entries.next();
    let compact = &data["reply_deliveries"][id];
    if entries.next().is_some()
        || bot.is_some() && !compact.is_null()
        || !row.is_null() && (bot.is_some() || !compact.is_null())
    {
        return Err(invalid("conflicting personal reply evidence"));
    }
    if !row.is_null() {
        if row["authority"] != "owner_direct"
            || row["author"]["id"] != identity[2]
            || row["route"] != json!({"guild_id":"","channel_id":identity[3],"message_id":id})
            || row["supervisor_socket"] != identity[4]
            || !row["reply_target"].is_null()
            || !row["voice_origin"].is_null()
            || !row["webhook_id"].is_null()
            || !matches!(field(row, "state"), "prepared" | "sending" | "accepted")
            || row["operation_id"] != operation(identity, id)?
            || !row["text"].is_string()
            || row["revision"] != owner_revision(identity, id, row)?
            || data["late_invalidations"][id] == row["revision"]
        {
            return Ok(None);
        }
        return Ok(Some(original("human", &row["revision"])));
    }
    let evidence = if let Some((nonce, entry)) = bot {
        publication_digest(identity, nonce, entry)?
    } else if compact.is_null() {
        return Ok(None);
    } else {
        compact.clone()
    };
    Ok(Some(original(
        if digest(&evidence) {
            "publication"
        } else {
            "reserved"
        },
        &evidence,
    )))
}

pub(super) fn matches_owner(identity: &Value, saved: &Value, fresh: &Value) -> io::Result<bool> {
    let id = field(fresh, "id");
    if !owner_message(identity, fresh)
        || !snowflake(id)
        || saved["route"]["message_id"] != id
        || saved["route"]["channel_id"] != identity[3]
        || saved["route"]["guild_id"] != ""
        || saved["author"]["id"] != identity[2]
        || saved["authority"] != "owner_direct"
        || saved["supervisor_socket"] != identity[4]
        || saved["edited_at"] != fresh["edited_timestamp"]
        || saved["operation_id"] != operation(identity, id)?
        || if saved["reply_target"].is_null() {
            fresh["type"] != 0
        } else {
            reply_reference(fresh) != saved["reply_target"]["message_id"].as_str()
        }
    {
        return Ok(false);
    }
    let Ok(visible) = received_files::visible(fresh) else {
        return Ok(false);
    };
    let files = &saved["received_files"];
    let body = format!("{}{}", field(fresh, "content"), visible.context());
    if visible.has_files() {
        if !visible.matches(files)
            || !visible.same_cdn_scope(identity[3].as_str().unwrap_or_default())
            || (saved["text"]
                != format!(
                    "{body}{}{}",
                    received_files::PROMPT_HEADER,
                    received_files::prompt_files(files)
                )
                && saved["text"]
                    != format!("{body}{}{files}", received_files::LEGACY_PROMPT_HEADER))
        {
            return Ok(false);
        }
    } else if !files.is_null() || saved["text"] != body {
        return Ok(false);
    }
    Ok(saved["revision"]
        == source_revision(
            json!([
                identity[2],
                saved["text"],
                identity[3],
                "",
                id,
                fresh["edited_timestamp"],
                visible.revision()?,
                files
            ]),
            &Value::Null,
            &saved["reply_target"],
        )?)
}

impl Inbox {
    pub(in crate::discord) fn ensure_v4(&mut self) -> io::Result<()> {
        self.ensure_healthy()?;
        if self.data["version"] != ROUTING_VERSION {
            let mut next = self.data.clone();
            next["version"] = json!(ROUTING_VERSION);
            self.save(next)?;
        }
        Ok(())
    }

    pub(in crate::discord) fn replies_floor(&self) -> Option<&str> {
        self.data[FLOOR].as_str()
    }

    fn guidance(&mut self, source: &Value) -> io::Result<Option<Value>> {
        if self.data["identity"][6].is_null()
            && self.eligible_reply(source)
            && source["type"] == 19
            && source["id"].as_str().is_some_and(snowflake)
            && boundary(&source["id"]) > boundary(&self.data["reply_guidance"]["id"])
        {
            let mut next = self.data.clone();
            next["reply_guidance"] = json!({"id":source["id"],"pending":true});
            self.save(next)?;
        }
        Ok(None)
    }

    pub(in crate::discord) fn take_reply_guidance(&mut self) -> io::Result<Option<String>> {
        self.ensure_healthy()?;
        if self.data["reply_guidance"]["pending"] != true {
            return Ok(None);
        }
        let mut next = self.data.clone();
        next["reply_guidance"]["pending"] = json!(false);
        self.save(next)?;
        Ok(Some(field(&self.data["reply_guidance"], "id").to_owned()))
    }

    pub(in crate::discord) fn enable_replies(&mut self, latest: &str) -> io::Result<()> {
        if self.replies_floor().is_some() {
            return self.ensure_v4();
        }
        if !snowflake(self.identity()[3]) || !latest.is_empty() && !snowflake(latest) {
            return Err(invalid("invalid personal reply activation boundary"));
        }
        let latest_ms = || {
            crate::ipc::spawn::now_ms()
                .checked_sub(1_420_070_400_000)
                .and_then(|delta| delta.checked_mul(1 << 22))
                .filter(|v| *v > 0)
                .ok_or_else(|| invalid("cannot establish Discord time for reply activation"))
        };
        let floor = if latest.is_empty() {
            latest_ms()?
        } else {
            latest.parse::<u64>().unwrap()
        };
        let mut next = self.data.clone();
        if self.cursor().is_none() {
            next["history_cursor"] = json!(latest);
            next["consent_floor"] = json!(latest);
        }
        next["version"] = json!(ROUTING_VERSION);
        next[FLOOR] = json!(floor.max(boundary(&next["history_cursor"])).to_string());
        self.save(next)
    }

    pub(in crate::discord) fn admission_operation(&self, id: &str) -> io::Result<String> {
        operation(&self.data["identity"], id)
    }

    pub(in crate::discord) fn reply_original(&self, id: &str) -> io::Result<Option<Value>> {
        self.ensure_healthy()?;
        reply_original(&self.data, id)
    }

    fn eligible_reply(&self, source: &Value) -> bool {
        self.replies_floor().is_some()
            && boundary(&source["id"]) > boundary(&self.data[FLOOR])
            && self.within_consent(field(source, "id"))
            && owner_message(&self.data["identity"], source)
    }

    fn verified_target(
        &self,
        source: &Value,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<Option<Value>> {
        let Some(id) = reply_reference(source).filter(|_| self.eligible_reply(source)) else {
            return Ok(None);
        };
        let Some(target) = self.reply_original(id)? else {
            return Ok(None);
        };
        let prior = &self.data["messages"][field(source, "id")];
        if target["kind"] == "reserved" || !prior.is_null() && prior["reply_target"] != target {
            return Ok(None);
        }
        let Some(fresh) =
            current(id)?.filter(|original| original["id"] == id && ordinary_original(original))
        else {
            return Ok(None);
        };
        let valid = if target["kind"] == "human" {
            matches_owner(&self.data["identity"], &self.data["messages"][id], &fresh)?
        } else {
            bot_digest(&self.data["identity"], &fresh)?
                .is_some_and(|digest| digest == target["digest"])
        };
        Ok(valid.then_some(target))
    }

    pub(in crate::discord) fn current_personal(
        &self,
        saved: &Value,
        fresh: &Value,
        current: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<bool> {
        self.ensure_healthy()?;
        Ok(
            !self.late_invalidated(field(&saved["route"], "message_id"), &saved["revision"])
                && matches_owner(&self.data["identity"], saved, fresh)?
                && (saved["reply_target"].is_null()
                    || self.verified_target(fresh, current)?.as_ref()
                        == Some(&saved["reply_target"])),
        )
    }

    pub(in crate::discord) fn admit_personal(
        &mut self,
        source: &Value,
        current: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<Option<Value>> {
        self.admit_checked(source, current, |_| false)
    }

    fn admit_checked(
        &mut self,
        source: &Value,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
        verify: impl FnOnce(&str) -> bool,
    ) -> io::Result<Option<Value>> {
        self.ensure_healthy()?;
        let source_id = field(source, "id");
        if self.data["reply_routes"][source_id]["state"] == "refused" {
            return Ok(None);
        }
        if source["type"] != 19 {
            if self.data["identity"][6].is_string()
                || !source["referenced_message"].is_null()
                || source["message_reference"]["message_id"]
                    .as_str()
                    .is_some_and(|id| reserved(&self.data, id))
            {
                return Ok(None);
            }
            return self.admit(source);
        }
        let id = field(&source["message_reference"], "message_id");
        if late_mail::proposal::dependent(self, id) {
            self.admit(source)?;
            if late_mail::proposal::dependent(self, field(source, "id")) {
                return Ok(None);
            }
            return self.guidance(source);
        }
        if self.eligible_reply(source)
            && reply_reference(source).is_some()
            && reserved(&self.data, id)
        {
            if let Some(receipt) = presentation::recorded_reply(&self.data, source)? {
                return Ok(Some(receipt));
            }
            if self.answer_replied_card(source, &mut current, verify)? {
                return presentation::recorded_reply(&self.data, source)?
                    .map(Some)
                    .ok_or_else(|| invalid("missing recorded reply receipt"));
            }
            // A grant acquired after this observation cannot turn a refusal into a choice.
            if self.data["identity"][6].is_null() {
                self.pin_route(
                    source_id,
                    json!({"state":"refused","target":{"message_id":id},
                    "source_digest":source_digest(source)?}),
                )?;
            }
            return Ok(None);
        }
        let Some(target) = self.verified_target(source, current)? else {
            return self.guidance(source);
        };
        let channel = self.identity()[3].to_owned();
        self.admit_scoped(source, ("", &channel, ""), None, None, &target)
    }
}

/// Implementations contact each discussion's existing writer, never while holding another inbox.
pub(in crate::discord) trait PersonalTargets {
    fn verify_reply(&self, _generation: &str) -> bool {
        false
    }
    fn changed(&self, _: &Inbox, _: &str) {}
    fn pending(&self, _: &Inbox) -> io::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn locate(&self, _: &Inbox, id: &str) -> io::Result<Option<(String, Value)>>;
    fn admit(&self, slot: &str, source: &Value, target: &Value) -> io::Result<Option<Value>>;
    fn withdraw(&self, slot: &str, id: &str) -> io::Result<()>;
    fn observe(&self, _: &mut Inbox, message: &Value, via: Observation) -> io::Result<()>;
}

impl PersonalTargets for () {
    fn locate(&self, _: &Inbox, _: &str) -> io::Result<Option<(String, Value)>> {
        Ok(None)
    }
    fn admit(&self, _: &str, _: &Value, _: &Value) -> io::Result<Option<Value>> {
        Err(invalid("personal discussion unavailable"))
    }
    fn withdraw(&self, _: &str, _: &str) -> io::Result<()> {
        Err(invalid("personal discussion unavailable"))
    }
    fn observe(&self, _: &mut Inbox, _: &Value, _: Observation) -> io::Result<()> {
        Ok(())
    }
}

fn source_digest(source: &Value) -> io::Result<String> {
    hash(&json!([
        source["id"],
        source["channel_id"],
        source["author"]["id"],
        source["edited_timestamp"],
        source["content"],
        reply_reference(source),
        files_digest(&source["attachments"])?
    ]))
}

fn matches_slot(identity: &Value, slot: &str, target: &Value) -> bool {
    let remote = &target["identity"];
    matches!(slot, "codex" | "claude")
        && remote.as_array().is_some_and(|fields| fields.len() == 7)
        && remote[5] == "personal-command"
        && remote[6] == slot
        && (0..5).all(|i| remote[i] == identity[i])
        && target["message_id"].as_str().is_some_and(snowflake)
        && (target["kind"] == "reserved"
            || matches!(field(target, "kind"), "publication" | "human")
                && digest(&target["digest"]))
}

fn valid_nonce(nonce: &str) -> bool {
    nonce.len() == 24 && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_answer_pin(id: &str, pin: &Value) -> bool {
    let answer = &pin["decision_origin"];
    pin["target"]["kind"] == "reserved"
        && pin["acknowledge"].is_boolean()
        && answer["source"] == "reply"
        && answer["version"] == 1
        && answer["id"] == id
        && answer["card"] == pin["target"]["message_id"]
        && answer["option"]
            .as_u64()
            .is_some_and(|i| (1..=4).contains(&i))
        && valid_nonce(field(answer, "nonce"))
        && digest(&answer["proof_digest"])
        && hash(answer)
            .is_ok_and(|h| pin["revision"] == h && pin["operation_id"] == format!("choice_{h}"))
}

fn current_answer(data: &Value, answer: &Value, operation: &str) -> bool {
    let decision = &data["decisions"][field(answer, "nonce")];
    let row = &data["messages"][operation];
    decision["state"] == "recorded"
        && decision["confirmed"].is_null()
        && decision["answer_id"] == operation
        && decision["answer"] == *answer
        && answer["source"] == "reply"
        && snowflake(field(answer, "id"))
        && row["decision_origin"] == *answer
        && matches!(field(row, "state"), "prepared" | "sending" | "accepted")
        && hash(answer).is_ok_and(|h| row["revision"] == h && operation == format!("choice_{h}"))
}

fn unresolved(pin: &Value) -> bool {
    matches!(
        field(pin, "state"),
        "locating" | "pending" | "withdrawing" | "echo"
    )
}

fn valid_routes(data: &Value, enabled: bool) -> bool {
    let Some(routes) = data.get("reply_routes") else {
        return true;
    };
    let Some(rows) = routes.as_object() else {
        return false;
    };
    enabled
        && data["identity"][6].is_null()
        && rows.len() <= MAX_RECORDS
        && rows.values().filter(|pin| unresolved(pin)).count() <= MAX_UNRESOLVED
        && rows.iter().all(|(id, pin)| {
            let target = &pin["target"];
            snowflake(id)
                && data["messages"][id].is_null()
                && id.parse::<u64>().is_ok_and(|id| {
                    id > boundary(&data[FLOOR]) && id > boundary(&target["message_id"])
                })
                && if pin["state"] == "echo" {
                    valid_nonce(field(pin, "nonce"))
                        && (pin["slot"].is_null()
                            || matches!(field(pin, "slot"), "codex" | "claude"))
                } else if !digest(&pin["source_digest"]) {
                    false
                } else if matches!(field(pin, "state"), "locating" | "blocked" | "refused") {
                    target["message_id"].as_str().is_some_and(snowflake) && pin["slot"].is_null()
                } else if pin["state"] == "answered" {
                    matches_slot(&data["identity"], field(pin, "slot"), target)
                        && valid_answer_pin(id, pin)
                } else {
                    matches_slot(&data["identity"], field(pin, "slot"), target)
                        && operation(&target["identity"], id)
                            .is_ok_and(|op| pin["operation_id"] == op)
                        && match field(pin, "state") {
                            "pending" | "withdrawing" | "withdrawn" | "declined" => true,
                            "admitted" => digest(&pin["revision"]),
                            _ => false,
                        }
                }
        })
}

impl Inbox {
    pub(in crate::discord) fn take_reply_acknowledgement(&mut self) -> io::Result<Option<String>> {
        self.ensure_healthy()?;
        if self.data["identity"][6].is_string() {
            return Ok(None);
        }
        // The marker is created only in the first answer commit. Earlier records stay silent.
        if let Some((nonce, decision)) = self.data["decisions"]
            .as_object()
            .into_iter()
            .flatten()
            .find(|(_, d)| {
                d["acknowledge"] == true
                    && current_answer(&self.data, &d["answer"], field(d, "answer_id"))
            })
        {
            let id = field(&decision["answer"], "id").to_owned();
            let mut next = self.data.clone();
            next["decisions"][nonce]
                .as_object_mut()
                .unwrap()
                .shift_remove("acknowledge");
            self.save(next)?;
            return Ok(Some(id));
        }
        let mut slots = std::collections::BTreeMap::new();
        let Some((id, mut pin, live)) = self.data["reply_routes"]
            .as_object()
            .into_iter()
            .flatten()
            .find_map(|(id, pin)| {
                if pin["state"] != "answered" || pin["acknowledge"] != true {
                    return None;
                }
                let slot = field(pin, "slot");
                let snapshot = slots
                    .entry(slot)
                    .or_insert_with(|| self.selected_snapshot(slot).ok().flatten())
                    .as_ref()?;
                let live = current_answer(
                    snapshot,
                    &pin["decision_origin"],
                    field(pin, "operation_id"),
                );
                Some((id.clone(), pin.clone(), live))
            })
        else {
            return Ok(None);
        };
        pin["acknowledge"] = json!(false);
        self.pin_route(&id, pin)?;
        Ok(live.then_some(id))
    }

    pub(in crate::discord) fn pending_routes(&self) -> Vec<String> {
        self.data["reply_routes"]
            .as_object()
            .into_iter()
            .flat_map(|rows| rows.iter())
            .filter(|(_, pin)| unresolved(pin))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn pin_route(&mut self, id: &str, pin: Value) -> io::Result<()> {
        if self.data["reply_routes"][id] == pin {
            return Ok(());
        }
        let mut next = self.data.clone();
        if matches!(field(&pin, "state"), "declined" | "refused")
            && id
                .parse::<u64>()
                .is_ok_and(|id| id > boundary(&next["reply_guidance"]["id"]))
        {
            next["reply_guidance"] = json!({"id":id,"pending":true});
        }
        next["reply_routes"][id] = pin;
        if !valid_routes(&next, self.replies_floor().is_some()) {
            return Err(invalid(
                "personal reply routing conflict or capacity reached",
            ));
        }
        self.save(next)
    }

    pub(in crate::discord) fn withdraw_personal(
        &mut self,
        id: &str,
        targets: &impl PersonalTargets,
    ) -> io::Result<()> {
        self.ensure_healthy()?;
        if self.data["reply_guidance"]["id"] == id {
            self.take_reply_guidance()?;
        }
        let mut pin = self.data["reply_routes"][id].clone();
        match field(&pin, "state") {
            "" => return self.withdraw(id),
            "echo" if self.observed_locally(id) => return self.release_observation(id),
            "withdrawn" | "blocked" | "echo" | "refused" => return Ok(()),
            "answered" => {
                pin["acknowledge"] = json!(false);
                return self.pin_route(id, pin);
            }
            "locating" => {
                pin["state"] = json!("blocked");
                return self.pin_route(id, pin);
            }
            _ => {}
        }
        pin["state"] = json!("withdrawing");
        self.pin_route(id, pin.clone())?;
        if targets.withdraw(field(&pin, "slot"), id).is_ok() {
            pin["state"] = json!("withdrawn");
            self.pin_route(id, pin)?;
        }
        Ok(())
    }

    pub(in crate::discord) fn repair_personal(
        &mut self,
        id: &str,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
        targets: &impl PersonalTargets,
    ) -> io::Result<()> {
        let pin = &self.data["reply_routes"][id];
        if pin.is_null() || !snowflake(id) {
            return Err(invalid("orphaned personal handoff"));
        }
        if pin["state"] == "withdrawing" {
            return self.withdraw_personal(id, targets);
        }
        if pin["state"] == "echo" {
            if self.observed_locally(id) {
                return self.release_observation(id);
            }
            if let Ok(Some(mut post)) = current(id)
                && post["id"] == id
            {
                if post["nonce"].is_null() {
                    post["nonce"] = pin["nonce"].clone();
                }
                targets.observe(self, &post, Observation::History)?;
            }
            return Ok(());
        }
        let source = match current(id) {
            Ok(source) => source,
            Err(_) if pin["slot"].is_string() => {
                targets.changed(self, id);
                let mut pin = pin.clone();
                pin["state"] = json!("pending");
                return self.pin_route(id, pin);
            }
            Err(error) => return Err(error),
        };
        match source {
            Some(row) if row["id"] == id => {
                self.route_personal(&row, &mut current, targets).map(drop)
            }
            Some(_) => Err(invalid("personal handoff returned a different source")),
            None => self.withdraw_personal(id, targets),
        }
    }

    /// One due handoff per pass. A blocked discussion cannot keep another from recovering.
    pub(in crate::discord) fn retry_personal(
        &mut self,
        current: impl FnMut(&str) -> io::Result<Option<Value>>,
        targets: &impl PersonalTargets,
        cursor: &mut Option<String>,
    ) -> io::Result<()> {
        let pending = self.pending_routes();
        let Some(id) = pending
            .iter()
            .filter(|id| Some(*id) > cursor.as_ref())
            .min()
            .or_else(|| pending.iter().min())
        else {
            return Ok(());
        };
        *cursor = Some(id.clone());
        self.repair_personal(id, current, targets)
    }

    /// The destination independently checks the source, the pinned target and its scope.
    pub(in crate::discord) fn admit_routed(
        &mut self,
        source: &Value,
        target: &Value,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
        verify: impl FnOnce(&str) -> bool,
    ) -> io::Result<Option<Value>> {
        self.ensure_healthy()?;
        let Some(id) = reply_reference(source) else {
            return Ok(None);
        };
        if self.data["identity"] != target["identity"]
            || self.reply_original(id)?.as_ref() != Some(target)
            || !self.eligible_reply(source)
        {
            return Ok(None);
        }
        let Some(fresh) = current(field(source, "id"))? else {
            return Ok(None);
        };
        let (Ok(seen), Ok(expected)) = (source_digest(&fresh), source_digest(source)) else {
            return self.guidance(source);
        };
        if !self.eligible_reply(&fresh) || seen != expected {
            return Ok(None);
        }
        let source_id = field(&fresh, "id");
        if matches!(
            field(self.message(source_id), "state"),
            "accepted" | "sending"
        ) {
            self.refresh_personal(source_id, Some(&fresh), &mut current)?;
            let saved = self.message(source_id);
            return Ok((!self.late_invalidated(source_id, &saved["revision"])
                && saved["reply_target"] == *target)
                .then(|| saved.clone()));
        }
        self.admit_checked(&fresh, current, verify)
    }

    pub(in crate::discord) fn route_personal(
        &mut self,
        source: &Value,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
        targets: &impl PersonalTargets,
    ) -> io::Result<Option<Value>> {
        self.ensure_healthy()?;
        let id = field(source, "id");
        let prior = &self.data["reply_routes"][id];
        if prior["state"] == "answered" {
            if prior["acknowledge"] == true
                && (!self.eligible_reply(source)
                    || !source_digest(source).is_ok_and(|digest| prior["source_digest"] == digest))
            {
                self.withdraw_personal(id, targets)?;
            }
            return Ok(None);
        }
        if matches!(
            field(prior, "state"),
            "withdrawn" | "blocked" | "echo" | "refused"
        ) {
            return Ok(None);
        }
        if prior["state"] == "withdrawing" {
            self.withdraw_personal(id, targets)?;
            return Ok(None);
        }
        if prior.is_null() && self.data["messages"][id]["reply_target"].is_object() {
            return self.admit_personal(source, current);
        }
        if prior.is_null()
            && (source["type"] != 19
                || late_mail::proposal::dependent(
                    self,
                    field(&source["message_reference"], "message_id"),
                ))
        {
            return self.admit_personal(source, current);
        }
        let Some(original) = reply_reference(source).filter(|_| self.eligible_reply(source)) else {
            if !prior.is_null() {
                self.withdraw_personal(id, targets)?;
            }
            return self.guidance(source);
        };
        if !prior.is_null() && prior["target"]["message_id"] != original {
            self.withdraw_personal(id, targets)?;
            return self.guidance(source);
        }
        let Ok(source_digest) = source_digest(source) else {
            return self.guidance(source);
        };
        if prior["source_digest"] == source_digest {
            if prior["state"] == "admitted" {
                // An unchanged human message does not certify its original after a gap.
                targets.changed(self, id);
                return Ok(None);
            }
            if prior["state"] == "declined" {
                return Ok(None);
            }
        }
        let mut local = match self.reply_original(original) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                return self.guidance(source);
            }
            Err(error) => return Err(error),
        };
        let mut extra = targets.locate(self, original);
        // A reply may race the post acknowledgement and its Gateway echo.
        if local.is_none()
            && matches!(extra, Ok(None))
            && !prior["slot"].is_string()
            && let Some(post) = current(original)?
            && post["id"] == original
            && post["author"]["id"] == self.data["identity"][1]
            && post["author"]["bot"] == true
            && post["nonce"].is_string()
        {
            self.observe(&post, Observation::Rest)?;
            targets.observe(self, &post, Observation::Rest)?;
            local = self.reply_original(original)?;
            extra = targets.locate(self, original);
        }
        if self.data["reply_routes"][original]["state"] == "echo" && matches!(extra, Ok(None)) {
            extra = Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "waiting for the original publication",
            ));
        }
        let prior = &self.data["reply_routes"][id];
        if prior["state"] == "locating"
            && prior["target"]["identity"].is_array()
            && local.as_ref() != Some(&prior["target"])
        {
            self.withdraw_personal(id, targets)?;
            return self.guidance(source);
        }
        let extra = match extra {
            Ok(extra) => extra,
            Err(_) if !self.data["messages"][id].is_null() => {
                return Err(io::Error::other("cannot verify personal reply destination"));
            }
            Err(_) => {
                let pin = if prior["slot"].is_string() {
                    json!({"state":"pending","slot":prior["slot"],"operation_id":prior["operation_id"],"target":prior["target"],"source_digest":source_digest})
                } else {
                    let target = local.unwrap_or_else(|| json!({"message_id":original}));
                    json!({"state":"locating","source_digest":source_digest,"target":target})
                };
                self.pin_route(id, pin)?;
                return Ok(None);
            }
        };
        let Some((slot, target)) = extra else {
            if prior["slot"].is_string() {
                // Missing authority is not evidence of deletion. Retain the exact route for retry.
                self.pin_route(id,json!({"state":"pending","slot":prior["slot"],"operation_id":prior["operation_id"],"target":prior["target"],"source_digest":source_digest}))?;
                return Ok(None);
            }
            let Some(target) = local else {
                if prior["state"] == "locating" {
                    self.withdraw_personal(id, targets)?;
                }
                return self.guidance(source);
            };
            let recovering = prior["state"] == "locating";
            let admitted = self.admit_routed(source, &target, current, |generation| {
                targets.verify_reply(generation)
            })?;
            if recovering
                && admitted.is_none()
                && self.data["reply_routes"][id]["state"] == "locating"
            {
                self.withdraw_personal(id, targets)?;
            }
            return Ok(admitted);
        };
        if local.is_some()
            || !self.data["messages"][id].is_null()
            || target["message_id"] != original
            || !matches_slot(&self.data["identity"], &slot, &target)
        {
            if !prior.is_null() {
                self.withdraw_personal(id, targets)?;
            }
            return self.guidance(source);
        }
        if prior["slot"].is_string() && (prior["slot"] != slot || prior["target"] != target) {
            self.withdraw_personal(id, targets)?;
            return self.guidance(source);
        }
        let operation = operation(&target["identity"], id)?;
        let mut pin = json!({"slot":slot,"target":target,"operation_id":operation,"source_digest":source_digest,"state":"pending"});
        self.pin_route(id, pin.clone())?;
        let Ok(receipt) = targets.admit(&slot, source, &target) else {
            return Ok(None);
        };
        if let Some(receipt) = receipt
            .as_ref()
            .filter(|receipt| receipt["decision_origin"].is_object())
        {
            pin["operation_id"] = receipt["operation_id"].clone();
            pin["revision"] = receipt["revision"].clone();
            pin["decision_origin"] = receipt["decision_origin"].clone();
            pin["state"] = json!("answered");
            pin["acknowledge"] = json!(true);
            if !valid_answer_pin(id, &pin)
                || source["content"] != format!("choice {}", pin["decision_origin"]["option"])
                || !source["edited_timestamp"].is_null()
                || source["attachments"] != json!([])
            {
                return Err(invalid("personal choice receipt changed"));
            }
        } else if let Some(receipt) = &receipt {
            if receipt["operation_id"] != operation
                || receipt["reply_target"] != target
                || !digest(&receipt["revision"])
                || !matches_owner(&target["identity"], receipt, source)?
            {
                return Err(invalid("personal reply handoff receipt changed"));
            }
            pin["state"] = json!("admitted");
            pin["revision"] = receipt["revision"].clone();
        } else {
            pin["state"] = json!("declined");
        }
        self.pin_route(id, pin)?;
        Ok(receipt)
    }
}

#[cfg(test)]
#[path = "receipt_replies_tests.rs"]
mod tests;
