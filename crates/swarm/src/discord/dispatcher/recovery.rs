//! Reconcile a single ordinary text wake after a contained pre-PTY refusal.
use super::{
    Audience, Config, Dispatcher, Inbox, Value, field, io, json, millis, operation,
    predecessor_note,
};
use crate::{
    discord::worker,
    supervisor::{manager, runtime},
};

/// Both owners independently select the same unsubmitted message from the private ledger.
pub(crate) fn resume_source(data: &Value) -> Option<Value> {
    let manager = &data["manager"];
    let previous = &manager["resume_request"];
    let messages = data["messages"].as_object()?;
    if manager["launch"]["agent"] != "codex"
        || previous["binding"]["provider"] != "codex"
        || !matches!(
            field(&previous["expected_turn"], "state"),
            "idle" | "completed"
        )
        || previous["expected_turn"]["external_input"] != 0
        || !previous["replacement"].is_null()
        || !data["team_discussion"].is_null()
        || !manager["input"].is_null()
        || !manager["handoff"].is_null()
        || !manager["voice_launch"].is_null()
        || !manager["retirement"].is_null()
        || !manager["activation_hold"].is_null()
        || !manager["pending_manager_session"].is_null()
        || !manager["pending_manager_instance"].is_null()
        || messages.values().any(|row| row["state"] == "sending")
        || data["outbox"]
            .as_object()?
            .values()
            .any(|row| row["state"] != "sent" && row["state"] != "withdrawn")
        || manager["worker_actions"].as_object().is_some_and(|rows| {
            rows.values().any(|row| {
                matches!(
                    field(row, "state"),
                    "queued" | "executing" | "outcome_unknown"
                )
            })
        })
    {
        return None;
    }
    let (id, row) = messages
        .iter()
        .filter(|(_, row)| {
            row["state"] == "prepared"
                && row["authority"] == "owner_direct"
                && worker::target_text(worker::source_text(row)).is_none()
        })
        .min_by_key(|(id, _)| id.parse::<u64>().unwrap_or(u64::MAX))?;
    if !crate::discord::config::snowflake(id)
        || row["route"]["message_id"] != *id
        || row["route"]["channel_id"] != data["identity"][3]
        || row["route"]["guild_id"] != ""
        || row["author"]["id"] != data["identity"][2]
        || !row["voice_origin"].is_null()
        || !row["worker_operation"].is_null()
        || !row["native_input_id"].is_null()
        || !row["native_turn_id"].is_null()
        || !row["native_completion"].is_null()
        || !row["replayed_from"].is_null()
        || !row["revision"].is_string()
        || !row["operation_id"].is_string()
    {
        return None;
    }
    Some(json!({"id":id,"revision":row["revision"],"operation_id":row["operation_id"]}))
}

pub(super) fn valid_successor(state: &Value, binding: &Value) -> bool {
    let previous = &state["resume_request"]["binding"];
    let claim = &state["resume_recovery"];
    let continued = previous["native_session_id"] == binding["native_session_id"];
    binding["provider"] == "codex"
        && previous["provider"] == "codex"
        && binding["login_epoch"] == previous["login_epoch"]
        && binding["conversation_id"] == previous["conversation_id"]
        && binding["session_instance"] != claim["session_instance"]
        && binding["session_instance"] != previous["session_instance"]
        && crate::providers::codex_receipt::canonical_thread(field(binding, "native_session_id"))
        && match claim["attempt"].as_u64() {
            Some(1) => continued && state["reconstruct"].is_null(),
            Some(2) => !continued && state["reconstruct"] == true,
            _ => false,
        }
}

impl Dispatcher {
    pub(in crate::discord) fn launch_hold(&self) -> Option<(&'static str, Option<u64>)> {
        self.protocol_hold
            .get()
            .map(|code| (code, None))
            .or_else(|| self.launch_hold.get())
    }

    pub(super) fn hold_launch(&self, code: &'static str, after: Option<u64>) -> io::Result<()> {
        if self.launch_hold.replace(Some((code, after))) != Some((code, after)) {
            eprintln!("discord: manager launch held ({code}). Queued messages remain saved.");
        }
        Ok(())
    }

    pub(super) fn recheck_recovery(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        claim: &Value,
    ) -> io::Result<bool> {
        let source = &claim["source"];
        let id = field(source, "id");
        if resume_source(inbox.late_data()).as_ref() != Some(source)
            || api.verify(cfg).is_err()
            || Self::owner_source_current(cfg, inbox, api, id, &source["revision"], "prepared")?
                != Some(true)
        {
            self.hold_launch("recovery_source_changed", None)?;
            return Ok(false);
        }
        Ok(true)
    }

    pub(super) fn recover_resume(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        mut state: Value,
        status: &Value,
    ) -> io::Result<()> {
        let prior = &state["resume_recovery"];
        let attempt = match prior {
            Value::Null => 1,
            prior if prior["attempt"] == 1 => 2,
            _ => return self.hold_launch("recovery_exhausted", None),
        };
        let proof = &status["proof"];
        let Some(after) = proof["retry_after"].as_u64() else {
            let code = match field(status, "hold") {
                "idle_resume_unproven" => "idle_resume_unproven",
                "recovery_source_changed" => "recovery_source_changed",
                "recovery_exhausted" => "recovery_exhausted",
                "resume_unverified" => "resume_unverified",
                _ => "launch_unconfirmed",
            };
            return self.hold_launch(code, None);
        };
        if manager::native_resume(&state).is_none()
            || !state["binding"].is_null()
            || !state["session"].is_null()
            || !state["launch_after"].is_null()
            || proof["operation_id"] != state["launch_operation"]
            || proof["attempt"] != attempt
            || proof["retirement"] != manager::retirement_id(&state["resume_request"])?
            || !runtime::valid_id(field(proof, "session_id"))
            || !["session_instance", "request_hash"].iter().all(|key| {
                let value = field(proof, key);
                value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
            })
            || attempt == 2
                && (prior["session_id"] == proof["session_id"]
                    || prior["source"] != proof["source"]
                    || prior["request_hash"] != proof["request_hash"])
        {
            return self.hold_launch("resume_unverified", None);
        }
        if millis()? < after {
            return self.hold_launch("recovery_backoff", Some(after));
        }
        if !self.recheck_recovery(cfg, inbox, api, proof)? {
            return Ok(());
        }
        if attempt == 2 {
            let Some(note) = predecessor_note(&state["resume_request"], "codex") else {
                return self.hold_launch("resume_unverified", None);
            };
            state["successor_note"] = json!(note);
            state["reconstruct"] = json!(true);
        }
        state["launch_operation"] = json!(operation("launch")?);
        state["resume_recovery"] = proof.clone();
        inbox.set_manager(state)?;
        self.launch_hold.set(None);
        Ok(())
    }
}
