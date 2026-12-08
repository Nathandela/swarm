//! The worker request uses the connected process, never its claimed environment.
use super::{State, late_mail_peer, mail_store::late};
use crate::ipc::field;
use serde_json::{Value, json};
use std::{io, os::unix::net::UnixStream};

pub(super) fn request(state: &State, request: &Value, stream: &UnixStream) -> io::Result<Value> {
    let caller = late_mail_peer::peer(stream)?;
    let refused = || io::Error::other("invalid late mailbox request");
    let op = field(request, "op");
    let session_id = field(request, "session_id");
    let session = state.session(request)?;
    if op == "late_mail_target" {
        return Ok(
            json!({"op":op,"session_id":session_id,"incarnation":session.late_incarnation(),
            "name":session.view(&state.endpoint)["name"],"worker":session.late_worker(session_id, None).ok()}),
        );
    }
    let input = &request["late_worker_mail"];
    let allowed = match field(input, "action") {
        "pending" => &["action"][..],
        "accept" => &["action", "attempt", "discussion"],
        "message" => &["action", "attempt", "id", "kind", "text"],
        "receipt" | "reply" => &["action", "attempt", "id"],
        _ => return Err(refused()),
    };
    if request.as_object().is_none_or(|fields| {
        fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "op" | "endpoint_id" | "session_id" | "late_worker_mail"
            )
        })
    }) || input.as_object().is_none_or(|fields| {
        fields
            .iter()
            .any(|(key, value)| !allowed.contains(&key.as_str()) || !value.is_string())
    }) {
        return Err(refused());
    }
    let worker = session.late_worker(session_id, Some(caller))?;
    let receipt = late::worker(
        state.root.parent().ok_or_else(refused)?,
        &worker,
        input,
        caller,
    )?;
    Ok(json!({"op":op,"session_id":session_id,"late_worker_mail_receipt":receipt}))
}
