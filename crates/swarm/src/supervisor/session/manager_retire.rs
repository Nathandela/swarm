use super::{Session, field, runtime};
use crate::providers::{self, codex_receipt};
use serde_json::{Value, json};
use std::io;
use std::path::Path;

impl Session {
    fn manager_retirement_record(&self) -> io::Result<Option<Value>> {
        match runtime::read_json(&self.dir.join("manager-retire.json")) {
            Ok(record) if record["token"] == self.token && record["request"].is_object() => {
                Ok(Some(record))
            }
            Ok(_) => Err(io::Error::other("damaged manager retirement receipt")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The identity a deleted dispatcher leaves behind, with its park proof if it had one.
    pub(in crate::supervisor) fn manager_deletion_witness(&self) -> io::Result<Option<Value>> {
        if self.manager.is_null() {
            return Ok(None);
        }
        let parked = self
            .manager_retirement_record()?
            .filter(|_| self.verified_exit().is_some());
        Ok(Some(json!({"schema":1,"id":self.id,"agent":self.agent,
            "session_instance":codex_receipt::provider_instance(&self.agent, &self.token),
            "manager":self.manager,"retire":parked.map(|record| json!({"request":record["request"]}))})))
    }

    pub(in crate::supervisor) fn manager_parked(&self, request: &Value) -> io::Result<bool> {
        Ok(self
            .manager_retirement_record()?
            .is_some_and(|record| record["request"] == *request)
            && self.verified_exit().is_some())
    }

    pub(in crate::supervisor) fn claude_park_resume_record(
        &self,
        binding: &Value,
    ) -> io::Result<Value> {
        let cwd = self.verify_effective()?;
        let home = Path::new(field(&self.manager, "account_home"));
        let id = self.claude_conversation()?;
        if self.agent != "claude"
            || binding["provider"] != "claude"
            || binding["session_instance"]
                != codex_receipt::provider_instance("claude", &self.token)
            || binding["native_session_id"] != id
            || binding["login_epoch"] != self.manager["account"]
            || self.manager["account"]
                != providers::claude::manager_account(home, &self.manager["claude_gateway"])?
        {
            return Err(io::Error::other(
                "Claude parking transcript has another native identity",
            ));
        }
        let authority = self.claude_project_authority(home, cwd)?;
        let (_, transcript) = providers::claude::transcript(home, cwd, &id)?;
        Ok(
            json!({"conversation_id":id,"transcript":transcript,"project_authority":authority,
            "resumed_from":binding["session"]}),
        )
    }

    pub(in crate::supervisor) fn manager_retire(&self, input: &Value) -> io::Result<Value> {
        let session = field(input, "session_id");
        let request = &input["manager_retire_request"];
        let id = field(input, "operation_id");
        let op = field(input, "op");
        let quota = request["replacement"] == crate::supervisor::manager::QUOTA_REPLACEMENT;
        let steered = request["replacement"] == crate::supervisor::manager::STEERED_REPLACEMENT;
        let exited = request["replacement"] == crate::supervisor::manager::EXITED_REPLACEMENT;
        if self.manager.is_null()
            || !matches!(self.agent.as_str(), "codex" | "claude")
            || input["body_version"] != 1
            || request["binding"]["session"] != session
            || request["binding"]["session_instance"]
                != codex_receipt::provider_instance(&self.agent, &self.token)
            || request["binding"]["conversation_id"]
                != self.manager["launch"]["manager"]["conversation_id"]
            || !request["replacement"].is_null() && !quota && !steered && !exited
            || steered
                && (self.agent != "codex" || request["expected_turn"]["externally_steered"] != true)
            || quota
                && (request["expected_turn"]["reason"] != "error"
                    || request["expected_turn"]["state"] != "completed")
            || exited != (field(&request["expected_turn"], "state") == "unknown")
            || !exited
                && !matches!(
                    field(&request["expected_turn"], "state"),
                    "idle" | "completed"
                )
            || id != crate::supervisor::manager::retirement_id(request)?
        {
            return Err(io::Error::other(
                "invalid or stale manager retirement request",
            ));
        }
        let reply = |state| {
            json!({"op":op,"operation_id":id,"session_id":session,
            "manager_retire":{"operation_id":id,"state":state}})
        };
        let _effect = (op != "manager_retire_status" && (!quota || self.agent == "claude"))
            .then(|| crate::discord::lock_manager_mail_effect(&self.manager))
            .transpose()?;
        let prior = self.manager_retirement_record()?;
        if prior
            .as_ref()
            .is_some_and(|record| record["request"] != *request)
        {
            return Err(io::Error::other(
                "a different retirement already owns this manager",
            ));
        }
        if prior.is_some() && self.verified_exit().is_some() {
            return Ok(reply("retired"));
        }
        if op == "manager_retire_status" {
            return Ok(reply(if prior.is_some() {
                "uncertain"
            } else {
                "unknown"
            }));
        }
        connector_custody(&self.manager, session, request, id)?;
        if exited {
            // Nothing is left to park: a verified exit already stopped the native writer.
            if self.verified_exit().is_none() {
                return Err(io::Error::other("manager has not exited"));
            }
            runtime::write_json(
                &self.dir.join("manager-retire.json"),
                &json!({"token":self.token,"request":request}),
            )?;
            return Ok(reply("retired"));
        }
        let status = self
            .manager_operation(&json!({"op":"manager_runtime","session_id":session,
            "body_version":1,"manager_runtime_request":{"session_instance":codex_receipt::provider_instance(&self.agent,&self.token)}}))?;
        let status = &status["manager_runtime"];
        if status["binding"] != request["binding"]
            || status["turn"] != request["expected_turn"]
            || if quota {
                status["provider_exhausted"] != true || status["retirement_ready"] != true
            } else if steered {
                status["retirement_ready"] != true
            } else {
                status["ready_for_input"] != true
                    || self.agent == "claude" && status["retirement_ready"] != true
            }
        {
            return Err(io::Error::other("manager or turn is no longer quiescent"));
        }
        let response = self.status_exchange(&json!({"type":"manager_park","retire":request}))?;
        if field(&response, "error") == crate::shim::manager_terminal::UNRESOLVED {
            return Err(io::Error::other(crate::shim::manager_terminal::UNRESOLVED));
        }
        if response["type"] != "ok" {
            return Err(io::Error::other(
                "manager shim did not prove quiescent retirement",
            ));
        }
        Ok(reply("prepared"))
    }
}

fn connector_custody(manager: &Value, session: &str, request: &Value, id: &str) -> io::Result<()> {
    let intent = crate::discord::connector_intent(manager)?;
    if intent["manager"]["session"] != session
        || intent["manager"]["generation"] != request["generation"]
        || !intent["manager"]["input"].is_null()
        || intent["manager"]["retirement"]["request"] != *request
        || intent["manager"]["retirement"]["operation_id"] != id
    {
        return Err(io::Error::other(
            "retirement is outside persisted connector custody",
        ));
    }
    Ok(())
}

/// Retirement of a dispatcher whose session was deleted, answered from its deletion witness.
pub(in crate::supervisor) fn retire_deleted(
    root: &Path,
    local: &str,
    input: &Value,
) -> io::Result<Option<Value>> {
    let Some(mut witness) = crate::supervisor::manager::deletion(root, local)? else {
        return Ok(None);
    };
    let session = field(input, "session_id");
    let request = &input["manager_retire_request"];
    let id = field(input, "operation_id");
    let op = field(input, "op");
    let manager = &witness["manager"];
    if input["body_version"] != 1
        || request["binding"]["session"] != session
        || request["binding"]["session_instance"] != witness["session_instance"]
        || request["binding"]["conversation_id"] != manager["launch"]["manager"]["conversation_id"]
        || request["binding"]["provider"] != witness["agent"]
        || id != crate::supervisor::manager::retirement_id(request)?
    {
        return Err(io::Error::other(
            "invalid or stale manager retirement request",
        ));
    }
    let reply = |state| {
        Some(json!({"op":op,"operation_id":id,"session_id":session,
            "manager_retire":{"operation_id":id,"state":state}}))
    };
    if witness["retire"]["request"] == *request {
        return Ok(reply("retired"));
    }
    if !witness["retire"].is_null() {
        return Err(io::Error::other(
            "a different retirement already owns this manager",
        ));
    }
    // A park that never completed before deletion proves nothing; only an exit replacement does.
    if op == "manager_retire_status"
        || request["replacement"] != crate::supervisor::manager::EXITED_REPLACEMENT
    {
        return Ok(reply("unknown"));
    }
    let _effect = crate::discord::lock_manager_mail_effect(manager)?;
    connector_custody(manager, session, request, id)?;
    witness["retire"] = json!({"request":request});
    crate::supervisor::manager::save_deletion(root, &witness)?;
    Ok(reply("retired"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn a_claude_park_from_the_oauth_login_never_resumes_under_the_gateway() {
        let root = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&root.join(".claude")).unwrap();
        let home = std::fs::canonicalize(&root).unwrap();
        runtime::write_json(
            &home.join(".claude.json"),
            &json!({"oauthAccount":{"accountUuid":"account","organizationUuid":"org"}}),
        )
        .unwrap();
        let account = providers::claude::manager_account(&home, &Value::Null).unwrap();
        let (id, token) = (runtime::random_id().unwrap(), runtime::random_id().unwrap());
        let native = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let dir = home.join(&id);
        runtime::private_dir(&dir).unwrap();
        let meta = home.metadata().unwrap();
        runtime::write_json(
            &dir.join("session.json"),
            &json!({"schema":1,"id":id,"token":token,"created_at":"2026-12-22T00:00:00Z","name":"fixture","cwd":home,
                "cwd_identity":[meta.dev(),meta.ino()],
                "provider":{"name":"claude","mode":"managed"},
                "manager":{"account":account,"account_home":home}}),
        )
        .unwrap();
        runtime::write_json(
            &dir.join("observation.json"),
            &json!({"token":token,"conversation_id":native}),
        )
        .unwrap();
        let session = Session::load(dir).unwrap();
        let binding = json!({"provider":"claude","native_session_id":native,"login_epoch":account,
            "session_instance":codex_receipt::provider_instance("claude", &token)});
        // The unchanged login passes the account check and stops only at the missing authority.
        let error = session.claude_park_resume_record(&binding).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");

        runtime::write_json(
            &home.join(".claude/settings.json"),
            &json!({"env":{"ANTHROPIC_BASE_URL":"https://gateway.example/v1",
                "ANTHROPIC_AUTH_TOKEN":"secret-token"}}),
        )
        .unwrap();
        let error = session.claude_park_resume_record(&binding).unwrap_err();
        assert!(error.to_string().contains("OAuth account"), "{error}");
        std::fs::remove_dir_all(home).unwrap();
    }
}
