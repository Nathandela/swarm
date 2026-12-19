//! Persist the owner operation binding before allowing a shim to consume input.
use super::{State, runtime};
use crate::ipc::{field, spawn};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, ErrorKind};
use std::os::unix::net::UnixStream;
use std::path::Path;

fn read(path: &Path, id: &str) -> io::Result<Option<Value>> {
    match runtime::read_json(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Ok(record)
            if record["operation_id"] == id
                && record["schema"] == 1
                && matches!(
                    record["state"].as_str(),
                    Some("prepared" | "outcome_unknown" | "applied")
                )
                && record["session_id"].as_str().is_some_and(runtime::valid_id)
                && record["request_hash"]
                    .as_str()
                    .is_some_and(|s| s.len() == 64) =>
        {
            Ok(Some(record))
        }
        Ok(_) => Err(io::Error::other("damaged owner launch receipt")),
        Err(e) => Err(e),
    }
}

fn outcome(state: &State, record: Option<&Value>) -> Value {
    match record {
        Some(record) if record["state"] == "applied" => {
            json!({"state":"applied","session_id":format!("{}/{}",state.endpoint,field(record,"session_id"))})
        }
        Some(record) if record["state"] != "prepared" => json!({"state":"outcome_unknown"}),
        Some(_) => json!({"state":"unknown_operation"}),
        None => json!({"state":"unknown_operation"}),
    }
}

fn refusal(id: &str, code: &str, error: &str) -> Value {
    json!({"op":"error","operation_id":id,"error_code":code,"error":error})
}

pub(super) fn receipt(state: &State, id: &str) -> io::Result<Option<Value>> {
    let key = Sha256::digest(id);
    read(
        &state.root.join("operations").join(format!("{key:x}.json")),
        id,
    )
}

fn recovery_peer(scope: &Value, caps: &[&str], peer: Option<&UnixStream>) -> bool {
    let issuer = &scope["bridge_issuer"];
    caps.contains(&super::manager::RESUME_RECOVERY_CAP)
        && caps.contains(&"manager-launch")
        && peer
            .and_then(|peer| runtime::peer_pid(peer).ok())
            .is_some_and(|pid| {
                issuer["pid"] == pid
                    && runtime::birth(pid).is_ok_and(|birth| issuer["birth"] == birth)
            })
}

pub(super) fn handle(
    state: &State,
    request: &Value,
    caps: &[&str],
    peer: &UnixStream,
) -> io::Result<Value> {
    handle_bound(state, request, caps, None, Some(peer))
}

pub(super) fn handle_structured(
    state: &State,
    request: &Value,
    association: Value,
    verify: &dyn Fn() -> io::Result<()>,
) -> io::Result<Value> {
    handle_bound(
        state,
        request,
        &["owner-launch"],
        Some((association, verify)),
        None,
    )
}

type Structured<'a> = (Value, &'a dyn Fn() -> io::Result<()>);

fn handle_bound(
    state: &State,
    request: &Value,
    caps: &[&str],
    structured: Option<Structured<'_>>,
    peer: Option<&UnixStream>,
) -> io::Result<Value> {
    let status = request["op"] == "owner_launch_status";
    if request.get("guard").is_some() || request.get("request_hash").is_some() {
        return Ok(refusal(
            "",
            "invalid_field",
            "guarded launch requires its own protocol",
        ));
    }
    let id = field(
        request,
        if status {
            "subject_operation_id"
        } else {
            "operation_id"
        },
    );
    if !caps.contains(&"owner-launch") {
        return Ok(refusal(
            id,
            "op_not_implemented",
            "owner-launch capability was not negotiated",
        ));
    }
    if id.is_empty() || id.len() > 128 || !status && !spawn::replayable(id, spawn::now_ms()) {
        return Ok(refusal(
            id,
            "invalid_field",
            if status {
                "launch status requires subject_operation_id"
            } else {
                "owner launch requires an exact request and current timestamped operation ID"
            },
        ));
    }
    let key = Sha256::digest(id);
    let path = state.root.join("operations").join(format!("{key:x}.json"));
    if status {
        let record = read(&path, id)?;
        let mut result = outcome(state, record.as_ref());
        if let Some(record) = record.filter(|record| record["state"] == "outcome_unknown")
            && let Some(launch) = request.get("manager_resume_status")
            && caps.contains(&super::manager::RESUME_RECOVERY_CAP)
            && let Ok(scope) = super::manager::launch_scope(state, launch)
            && recovery_peer(&scope, caps, peer)
        {
            result["manager_resume"] =
                super::session::manager_recovery::status(state, &scope, &record);
        }
        return Ok(
            json!({"op":"owner_launch_status","subject_operation_id":id,"operation_outcome":result}),
        );
    }
    let _gate = state.operation_locks[usize::from(key[0]) % state.operation_locks.len()]
        .lock()
        .unwrap();
    let mut launch = request["launch"].clone();
    let mut managed = if launch["manager"].is_null() {
        None
    } else {
        if !caps.contains(&"manager-launch") {
            return Ok(refusal(
                id,
                "op_not_implemented",
                "manager-launch capability was not negotiated",
            ));
        }
        if launch["manager"]["native_cli"] == true
            && !caps.contains(&super::manager::NATIVE_CLI_CAP)
        {
            return Ok(refusal(
                id,
                "op_not_implemented",
                "manager-native-cli capability was not negotiated",
            ));
        }
        let scope = match super::manager::launch_scope(state, &launch) {
            Ok(scope) => scope,
            Err(err) => return Ok(refusal(id, "manager_launch_prerequisite", &err.to_string())),
        };
        launch.as_object_mut().unwrap().shift_remove("manager");
        Some(scope)
    };
    let mut normalized = request["launch"].clone();
    let Some(object) = normalized.as_object_mut() else {
        return Ok(refusal(id, "invalid_field", "missing launch request"));
    };
    // Go emits optional zeros sparsely. Explicit and omitted defaults are one intent.
    for (name, default) in [
        ("name", json!("")),
        ("worktree", json!(false)),
        ("cols", json!(0)),
        ("rows", json!(0)),
        ("initial_prompt", json!("")),
        ("options", Value::Null),
        ("env", Value::Null),
    ] {
        if object.get(name) == Some(&default) {
            object.shift_remove(name);
        }
    }
    normalized.sort_all_objects();
    let hash = format!("{:x}", Sha256::digest(serde_json::to_vec(&normalized)?));
    let prior = read(&path, id)?;
    if let Some(record) = &prior {
        if record["request_hash"] != hash {
            return Ok(refusal(
                id,
                "invalid_field",
                "owner launch: operation ID is already bound to another request",
            ));
        }
        if record["state"] == "applied" {
            let sessions = state.sessions.read().unwrap();
            if let Some(s) = sessions.get(field(record, "session_id")) {
                return Ok(
                    json!({"op":"launch","operation_id":id,"session":s.view(&state.endpoint)}),
                );
            }
        }
        if record["state"] != "prepared" || managed.is_none() {
            return Ok(refusal(
                id,
                "outcome_unknown",
                "owner launch outcome is uncertain; inspect its status",
            ));
        }
    }
    if let Some(scope) = managed.as_mut() {
        let intent = crate::discord::connector_intent(scope)?;
        let manager = &intent["manager"];
        if scope["discussion_slot"].is_string()
            && (manager["generation"].as_u64().unwrap_or(0) <= 1
                || !manager["resume_request"].is_object()
                || !manager["voice_launch"].is_null())
        {
            return Ok(refusal(
                id,
                "manager_launch_prerequisite",
                "voice startup requires a current guarded request",
            ));
        }
        if manager["launch_operation"] != id {
            return Ok(refusal(
                id,
                "manager_launch_prerequisite",
                "manager launch is not the connector's persisted operation",
            ));
        }
        if !carry_successor(scope, manager) {
            return Ok(refusal(
                id,
                "manager_launch_prerequisite",
                "manager successor lacks its exact retired predecessor",
            ));
        }
        scope["launch_operation"] = json!(id);
        scope["request_hash"] = json!(hash);
        if let Some(source) = crate::discord::resume_source(&intent) {
            scope["resume_source"] = source;
        }
        let claim = &manager["resume_recovery"];
        if !claim.is_null() || !request["manager_resume_recovery"].is_null() {
            if !claim.is_object()
                || request["manager_resume_recovery"] != *claim
                || !scope["resume_request"].is_object()
                || !recovery_peer(scope, caps, peer)
            {
                return Ok(refusal(
                    id,
                    "manager_launch_prerequisite",
                    "unverified manager resume recovery",
                ));
            }
            scope["resume_recovery"] = claim.clone();
        }
    }
    let mailbox = if let Some((association, _)) = structured.as_ref() {
        Some(association.clone())
    } else {
        match super::mail::launch_scope(state, &launch, caps, id) {
            Ok(scope) => scope,
            Err(err) => return Ok(refusal(id, "invalid_field", &err.to_string())),
        }
    };
    if mailbox.is_some() {
        launch
            .as_object_mut()
            .unwrap()
            .shift_remove("dispatcher_proof");
    }
    let is_manager = managed.is_some();
    let source = field(&launch["options"], "resume_from").to_owned();
    let session = match state.reserve(&json!({"launch":launch}), caps, managed, mailbox) {
        Ok(s) => s,
        Err(e) => {
            super::log_resume_refusal(&source, &e);
            return Ok(refusal(id, "invalid_field", &format!("launch: {e}")));
        }
    };
    let mut record = json!({"schema":1,"operation_id":id,"request_hash":hash,"state":"outcome_unknown","session_id":session.id});
    if prior
        .as_ref()
        .is_some_and(|prior| prior["session_id"] != session.id)
    {
        return Ok(refusal(
            id,
            "outcome_unknown",
            "manager reservation does not match prepared operation",
        ));
    }
    if is_manager {
        record["state"] = json!("prepared");
        runtime::write_json(&path, &record)?;
        record["state"] = json!("outcome_unknown");
    }
    runtime::write_json(&path, &record)?;
    if let Some((_, verify)) = structured {
        verify()?;
    }
    let view = match state.start(&session) {
        Ok(v) => v,
        Err(e) => {
            super::log_resume_refusal(&source, &e);
            return Ok(refusal(id, "outcome_unknown", &e.to_string()));
        }
    };
    record["state"] = json!("applied");
    runtime::write_json(&path, &record)?;
    Ok(json!({"op":"launch","operation_id":id,"session":view}))
}

/// Carries the connector's successor request into its launch scope, including a
/// reconstruct that suppresses the resume; false when it lacks its exact predecessor.
pub(super) fn carry_successor(scope: &mut Value, manager: &Value) -> bool {
    if manager["generation"].as_u64().unwrap_or(0) <= 1 {
        return true;
    }
    let request = &manager["resume_request"];
    if request["generation"]
        .as_u64()
        .and_then(|n| n.checked_add(1))
        != manager["generation"].as_u64()
        || request["binding"]["conversation_id"] != scope["launch"]["manager"]["conversation_id"]
    {
        return false;
    }
    scope["resume_request"] = request.clone();
    if manager["reconstruct"] == true {
        scope["reconstruct"] = json!(true);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::manager::native_resume;

    #[test]
    fn a_reconstructed_successor_launch_scope_never_resumes() {
        let manager = |reconstruct: bool| {
            let mut manager = json!({"generation":2,"resume_request":{"generation":1,
                "binding":{"provider":"claude","conversation_id":"c","native_session_id":"conv"}}});
            if reconstruct {
                manager["reconstruct"] = json!(true);
            }
            manager
        };
        let scope = json!({"launch":{"agent":"claude","manager":{"conversation_id":"c"}}});
        let mut resumed = scope.clone();
        assert!(carry_successor(&mut resumed, &manager(false)));
        assert!(native_resume(&resumed).is_some());
        // The supervisor passes no --resume for a successor the connector reconstructed.
        let mut fresh = scope.clone();
        assert!(carry_successor(&mut fresh, &manager(true)));
        assert_eq!(fresh["resume_request"], manager(true)["resume_request"]);
        assert!(native_resume(&fresh).is_none());
        let mut other = json!({"launch":{"agent":"claude","manager":{"conversation_id":"x"}}});
        assert!(!carry_successor(&mut other, &manager(false)));
    }
}
