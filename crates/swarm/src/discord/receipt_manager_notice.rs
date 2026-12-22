//! Notices for dispatcher outages and permission holds.
use super::*;
use crate::ipc::field;

pub(super) const KIND: &str = "manager_notice";

/// A dispatcher that never opened names its reason; it may have no generation yet.
const DISABLED: (&str, &str) = (
    "The dispatcher is unavailable: ",
    ". Your message is saved and will be answered once it is back.",
);

fn disabled_body() -> String {
    format!(
        "{}the agent service cannot be reached{}",
        DISABLED.0, DISABLED.1
    )
}

fn body(cause: &str) -> Option<&'static str> {
    match cause {
        "permission" => Some(
            "This request is waiting for a permission decision. The Swarm operator needs to review it before I can continue.",
        ),
        "authentication" => Some(
            "The provider refused my login while I was handling this message. The Swarm operator needs to renew it. Some of the work may already have started, so ask me for a status update before resending.",
        ),
        "unavailable" => Some(MANAGER_UNAVAILABLE),
        "interrupted" => Some(MANAGER_INTERRUPTED),
        _ => None,
    }
}

/// Notices about an accepted turn reach the thread it came from; the others only the owner's DM.
pub(in crate::discord) fn about_turn(proof: &Value) -> bool {
    proof["kind"] == KIND && matches!(field(proof, "cause"), "permission" | "authentication")
}

fn known_body(cause: &str, text: &str) -> bool {
    match cause {
        "disabled" => text
            .strip_prefix(DISABLED.0)
            .and_then(|rest| rest.strip_suffix(DISABLED.1))
            .is_some_and(|reason| !reason.is_empty()),
        _ => body(cause) == Some(text),
    }
}

fn nonce(proof: &Value) -> io::Result<String> {
    Ok(hash(&json!([
        KIND,
        proof["installation_id"],
        proof["conversation_id"],
        proof["source_id"],
        proof["revision"],
        proof["cause"],
        proof["generation"],
    ]))?[..24]
        .to_owned())
}

pub(super) fn verify(key: &str, entry: &Value) -> io::Result<()> {
    let proof = &entry["proof"];
    let observed = ["gateway_seen", "history_seen", "rest_acknowledged"]
        .into_iter()
        .any(|kind| entry[kind] == true);
    let valid_state = match field(entry, "state") {
        "prepared" => {
            entry["message_id"].is_null()
                && !observed
                && (entry["retry_at"].is_null() || entry["retry_at"].is_u64())
        }
        "sending" | "uncertain" => {
            entry["message_id"].is_null() && !observed && entry["retry_at"].is_null()
        }
        "sent" => snowflake(field(entry, "message_id")) && observed && entry["retry_at"].is_null(),
        _ => false,
    };
    let unbound = proof["cause"] == "disabled";
    if proof
        .as_object()
        .is_none_or(|fields| fields.len() != 9 + usize::from(proof["discussion_slot"].is_string()))
        || proof["kind"] != KIND
        || !valid_state
        || proof["installation_id"].as_str().is_none_or(str::is_empty)
        || proof["conversation_id"]
            .as_str()
            .is_none_or(|id| id.is_empty() && !unbound)
        || !snowflake(field(proof, "source_id"))
        || proof["revision"].as_str().is_none_or(str::is_empty)
        || proof["generation"]
            .as_u64()
            .is_none_or(|n| n == 0 && !unbound)
        || !snowflake(field(proof, "channel_id"))
        || !known_body(field(proof, "cause"), field(proof, "body"))
        || entry["body"] != labeled(&proof["discussion_slot"], field(proof, "body").to_owned())?
        || entry["proof_digest"] != hash(proof)?
        || nonce(proof)? != key
    {
        return Err(invalid("dispatcher notice differs from its exact source"));
    }
    Ok(())
}

impl Inbox {
    /// Stage one notice per message, cause and dispatcher generation.
    pub(in crate::discord) fn stage_manager_notice(
        &mut self,
        source_id: &str,
        cause: &str,
    ) -> io::Result<()> {
        let body = body(cause).ok_or_else(|| invalid("unknown dispatcher notice"))?;
        self.stage_notice(source_id, cause, body)
    }

    pub(in crate::discord) fn stage_disabled_notice(&mut self, source_id: &str) -> io::Result<()> {
        self.stage_notice(source_id, "disabled", &disabled_body())
    }

    fn permission_source(&self, id: &str) -> bool {
        let input = &self.manager()["input"];
        let origin = &input["composer"]["origin"];
        input["source_id"] == id
            && input["turn_id"].is_string()
            && input["worker_wake"].is_null()
            && origin["voice"].is_null()
            && input["final_nonce"].is_null()
            && origin["message_id"] == id
            && self.matches_owner_admission(id, &origin["revision"], "accepted")
    }

    // Existing permission notices record the channel but no audience. Readback can outlive the turn.
    pub(super) fn permission_notice_target(&self, proof: &Value) -> bool {
        let source = &self.data["messages"][field(proof, "source_id")];
        let route = &source["route"];
        let team = &self.data["team_discussion"];
        proof["installation_id"] == self.identity()[0]
            && proof["conversation_id"] == self.manager()["launch"]["manager"]["conversation_id"]
            && proof["revision"] == source["revision"]
            && proof["source_id"] == route["message_id"]
            && proof["channel_id"] == route["channel_id"]
            && if team.is_null() {
                source["authority"] == "owner_direct"
                    && route["guild_id"] == ""
                    && route["channel_id"] == self.identity()[3]
            } else {
                source["authority"] == "team_participant"
                    && route["guild_id"] == team["guild_id"]
                    && route["channel_id"] == team["thread_id"]
            }
    }

    fn stage_notice(&mut self, source_id: &str, cause: &str, body: &str) -> io::Result<()> {
        let source = &self.data["messages"][source_id];
        if !snowflake(source_id)
            || if matches!(cause, "permission" | "authentication") {
                !self.permission_source(source_id)
            } else {
                source["authority"] != "owner_direct"
                    || !field(&source["route"], "guild_id").is_empty()
                    || !matches!(source["state"].as_str(), Some("prepared" | "sending"))
            }
        {
            return Ok(());
        }
        let manager = &self.data["manager"];
        let mut proof = json!({"kind":KIND,"installation_id":self.identity()[0],
            "conversation_id":field(&manager["launch"]["manager"], "conversation_id"),"source_id":source_id,
            "revision":source["revision"],"cause":cause,"generation":manager["generation"].as_u64().unwrap_or(0),
            "channel_id":source["route"]["channel_id"],"body":body});
        self.bind_slot(&mut proof);
        let body = labeled(&proof["discussion_slot"], body.to_owned())?;
        let key = nonce(&proof)?;
        if !self.data["outbox"][&key].is_null() {
            return Ok(());
        }
        let entry =
            json!({"proof":proof,"proof_digest":hash(&proof)?,"state":"prepared","body":body});
        verify(&key, &entry)?;
        if self.data["outbox"].as_object().unwrap().len() >= MAX_RECORDS {
            return Err(invalid("publication ledger reached its capacity"));
        }
        let mut next = self.data.clone();
        next["outbox"][&key] = entry;
        self.save(next)
    }

    /// Prepared dispatcher notices, with whether their message still awaits an answer.
    pub(in crate::discord) fn manager_notices(&self) -> Vec<(String, bool)> {
        self.data["outbox"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, entry)| entry["proof"]["kind"] == KIND && entry["state"] == "prepared")
            .map(|(key, entry)| {
                let proof = &entry["proof"];
                let source = &self.data["messages"][field(proof, "source_id")];
                // Older pending notices may include a private socket path in the error.
                let waiting = (proof["cause"] != "disabled" || proof["body"] == disabled_body())
                    && source["revision"] == proof["revision"]
                    && if proof["cause"] == "authentication" {
                        // Its turn is settled, so only the message itself must be unchanged.
                        self.permission_notice_target(proof)
                            && self.matches_owner_admission(
                                field(proof, "source_id"),
                                &proof["revision"],
                                "accepted",
                            )
                    } else if proof["cause"] == "permission" {
                        proof["generation"] == self.manager()["generation"]
                            && self.permission_notice_target(proof)
                            && self.permission_source(field(proof, "source_id"))
                    } else {
                        matches!(source["state"].as_str(), Some("prepared" | "sending"))
                    };
                (key.clone(), waiting)
            })
            .collect()
    }

    /// A notice whose source was answered, edited or withdrawn before delivery is dropped unsent.
    pub(in crate::discord) fn drop_manager_notice(&mut self, key: &str) -> io::Result<()> {
        let entry = &self.data["outbox"][key];
        if entry["proof"]["kind"] != KIND || entry["state"] != "prepared" {
            return Err(invalid("only a prepared dispatcher notice can be dropped"));
        }
        let mut next = self.data.clone();
        next["outbox"].as_object_mut().unwrap().remove(key);
        self.save(next)
    }

    /// The local source check made under the send claim.
    pub(in crate::discord) fn manager_notice_source(&self, key: &str) -> io::Result<()> {
        if self
            .manager_notices()
            .iter()
            .any(|(notice, waiting)| notice == key && *waiting)
        {
            Ok(())
        } else {
            Err(invalid("dispatcher notice source changed before delivery"))
        }
    }
}

#[test]
fn legacy_disabled_notice_must_not_republish_a_private_path() -> io::Result<()> {
    let dir = crate::test_temp::root().join(runtime::random_id()?);
    runtime::private_dir(&dir)?;
    let cfg = Config(json!({"installation_id":"fixture","application_id":"200",
        "owner_id":"300","dm_channel_id":"400"}));
    let mut inbox = Inbox::open(&dir, &cfg)?;
    inbox.checkpoint("100")?;
    inbox
        .admit(&json!({"id":"101","type":0,"channel_id":"400",
        "content":"read this","author":{"id":"300"},"attachments":[]}))?
        .unwrap();
    inbox.stage_notice(
        "101",
        "disabled",
        &format!("{}dial /private/PRIVATE{}", DISABLED.0, DISABLED.1),
    )?;
    let mut reopened = Inbox::open(&dir, &cfg)?;
    let (key, waiting) = reopened.manager_notices().pop().unwrap();
    assert!(!waiting);
    assert!(reopened.manager_notice_source(&key).is_err());
    reopened.drop_manager_notice(&key)?;
    reopened.stage_disabled_notice("101")?;
    assert!(reopened.manager_notice_source(&key).is_ok());
    assert!(!reopened.publication(&key).to_string().contains("PRIVATE"));
    std::fs::remove_dir_all(dir)
}
