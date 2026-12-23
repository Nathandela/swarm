//! Native manager evidence from the owned Codex observer. The model's text is never authority.
pub(crate) mod claude;
use super::codex_receipt;
use crate::{ipc::field, supervisor::runtime};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};

const MAX_RECORDS: usize = 1024;
/// What one more input and its turn may record.
const TURN_RECORDS: usize = 16;

pub(crate) struct Ledger {
    file: PathBuf,
    data: Value,
    write_failed: bool,
    exhausted: bool,
}

impl Ledger {
    pub(crate) fn open(dir: &Path, binding: &Value) -> io::Result<Self> {
        let file = dir.join("manager-proof.json");
        let initial = json!({
            "schema":1,"binding":binding,"external_input":0,"blocked":false,"observed_turn":false,
            "prepared":{},"turns":{},"calls":{},"messages":{},"thread_state":"unknown"
        });
        let data = match read_evidence(&file) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                save_evidence(&file, &initial)?;
                initial
            }
            Err(err) => return Err(err),
        };
        if data["schema"] != 1
            || data["binding"] != *binding
            || !data["external_input"].is_u64()
            || !data["blocked"].is_boolean()
            || ["prepared", "turns", "calls", "messages"]
                .iter()
                .any(|key| !data[*key].is_object())
        {
            return Err(refusal(
                "manager ledger has a different native custody binding",
            ));
        }
        Ok(Self {
            file,
            data,
            write_failed: false,
            exhausted: false,
        })
    }

    pub(crate) fn is_virgin(&self) -> bool {
        self.data["blocked"] == false
            && self.data["system_error"] != true
            && self.data["observed_turn"] == false
            && self.data["turns"]
                .as_object()
                .is_some_and(|turns| turns.is_empty())
            && self.data["prepared"]
                .as_object()
                .is_some_and(|prepared| prepared.is_empty())
    }

    pub(crate) fn observe_joined_idle(&mut self) -> io::Result<()> {
        if self.data["thread_state"] == "unknown" && self.is_virgin() {
            let mut next = self.data.clone();
            next["thread_state"] = json!("idle");
            self.commit(next)?;
        }
        Ok(())
    }

    pub(crate) fn quota_retirement_turn(&self) -> Option<Value> {
        let nonce = field(&self.data["turns"][field(&self.data, "current")], "nonce");
        if self.data["blocked"] != false
            || !provider_exhausted(&self.data)
            || !is_hash(nonce)
            || self.data["calls"]
                .as_object()?
                .values()
                .any(|call| call["closed"] != true)
            || self.data["prepared"].as_object()?.keys().any(|nonce| {
                !matches!(
                    input_status(&self.data, nonce)["state"].as_str(),
                    Some("completed" | "withdrawn")
                )
            })
        {
            return None;
        }
        let mut turn = input_status(&self.data, nonce);
        if turn["native_turn_id"] != self.data["current"] || turn["state"] != "completed" {
            return None;
        }
        turn["reason"] = json!("error");
        Some(turn)
    }

    pub(crate) fn binding(&self) -> &Value {
        &self.data["binding"]
    }

    pub(crate) fn snapshot(dir: &Path, binding: &Value) -> io::Result<Value> {
        let evidence = Self::runtime_snapshot(dir, binding)?;
        if evidence["blocked"] != false {
            return Err(refusal("native manager evidence unavailable"));
        }
        if evidence["system_error"] == true {
            return Err(refusal(
                "native manager evidence unavailable after system error",
            ));
        }
        Ok(evidence)
    }

    pub(crate) fn runtime_snapshot(dir: &Path, binding: &Value) -> io::Result<Value> {
        let data = read_evidence(&dir.join("manager-proof.json"))?;
        if data["schema"] != 1
            || data["binding"] != *binding
            || data["blocked"] != false && !externally_steered(&data)
            || data["system_error"] == true && !provider_exhausted(&data)
        {
            return Err(refusal("native manager evidence unavailable"));
        }
        Ok(data)
    }

    /// No later evidence can clear this ledger.
    pub(crate) fn blocked(&self) -> bool {
        self.write_failed || self.exhausted || self.data["blocked"] != false
    }

    #[cfg(test)]
    pub(crate) fn fixture_append(&mut self) {
        let mut next = self.data.clone();
        for prepared in next["prepared"].as_object_mut().unwrap().values_mut() {
            prepared["message_id"] = json!("message");
        }
        self.commit(next).unwrap();
    }

    #[cfg(test)]
    pub(crate) fn fixture_fill(&mut self) {
        let mut next = self.data.clone();
        for id in 1..MAX_RECORDS - 8 {
            next["calls"][id.to_string()] = json!({});
        }
        self.commit(next).unwrap();
    }

    /// Forget an input so it can be admitted again. False if it reached the transcript.
    pub(crate) fn release(&mut self, operation: &str, nonce: &str) -> io::Result<bool> {
        let prior = &self.data["prepared"][nonce];
        if prior["operation_id"] != operation {
            return Ok(true);
        }
        if !prior["message_id"].is_null() {
            return Ok(false);
        }
        let mut next = self.data.clone();
        if let Some(prepared) = next["prepared"].as_object_mut() {
            prepared.shift_remove(nonce);
        }
        self.commit(next)?;
        Ok(true)
    }

    pub(crate) fn prepare(
        &mut self,
        operation: &str,
        nonce: &str,
        text: &str,
        external: u64,
    ) -> io::Result<bool> {
        // Only the next input gives up a full ledger. The last answer may still be on its way.
        if self.data["binding"]["provider"] == "claude"
            && records(&self.data) + TURN_RECORDS > MAX_RECORDS
        {
            self.exhausted = true;
        }
        if self.write_failed
            || self.data["blocked"] != false
            || self.exhausted
            || self.data["system_error"] == true
            || self.data["external_input"] != external
            || !is_hash(nonce)
            || !valid(operation)
            || text.is_empty()
        {
            return Err(refusal("unqualified native manager admission"));
        }
        let key = json!({"operation_id":operation,"text_hash":codex_receipt::hash(text),"external_input":external});
        if let Some(prior) = self.data["prepared"].get(nonce) {
            if prior == &key {
                return Ok(false);
            }
            return Err(refusal("manager input nonce already binds another effect"));
        }
        if self.data["prepared"]
            .as_object()
            .unwrap()
            .values()
            .any(|row| row["operation_id"] == operation)
        {
            return Err(refusal("manager operation already binds another nonce"));
        }
        let mut next = self.next_input()?;
        next["prepared"][nonce] = key;
        self.commit(next)?;
        Ok(true)
    }

    // Only the provider that still owns the unsubmitted request may retire it.
    // Preserve the nonce and operation fence, but remove native prompt authority.
    pub(super) fn withdraw_voice(
        &mut self,
        dir: &Path,
        operation: &str,
        composer: &Value,
        prepared: bool,
        certificate: &Value,
    ) -> io::Result<()> {
        let admission = &composer["manager_admission"];
        let nonce = field(admission, "nonce");
        let prior = prepared.then(|| {
            json!({"operation_id":operation,
            "text_hash":codex_receipt::hash(field(composer,"text")),
            "external_input":admission["expected_external_input"]})
        });
        if self.file != dir.join("manager-proof.json")
            || read_evidence(&self.file)? != self.data
            || !voice_unsubmitted(&self.data, operation, nonce)
            || self.data["binding"] != admission["binding"]
            || self.data["external_input"] != admission["expected_external_input"]
            || self.data["prepared"].get(nonce) != prior.as_ref()
        {
            return Err(refusal("voice input may already have reached its provider"));
        }
        let mut next = self.next_input()?;
        next["prepared"][nonce] = withdrawal_marker(&self.data, operation, certificate)?;
        next["voice_projection"] = certificate.clone();
        self.commit(next)
    }

    // Only the native writer can finish a lost receipt before moving the pending fence.
    fn next_input(&self) -> io::Result<Value> {
        let mut next = self.data.clone();
        if let Some(certificate) = next
            .as_object_mut()
            .unwrap()
            .shift_remove("voice_projection")
        {
            if self.write_failed || read_evidence(&self.file)? != self.data {
                return Err(refusal("voice receipt lost its native writer"));
            }
            codex_receipt::finish_voice(self.file.parent().unwrap(), &certificate)?;
        }
        Ok(next)
    }

    pub(super) fn voice_certificate(
        dir: &Path,
        operation: &str,
        nonce: &str,
    ) -> io::Result<Option<Value>> {
        let data = read_evidence(&dir.join("manager-proof.json"))?;
        let marker = &data["prepared"][nonce];
        if marker["voice_withdrawn"] != true {
            return Ok(None);
        }
        let certificate = &data["voice_projection"];
        if !certificate.is_object()
            || !voice_unsubmitted(&data, operation, nonce)
            || *marker != withdrawal_marker(&data, operation, certificate)?
        {
            return Err(refusal("voice withdrawal no longer matches native custody"));
        }
        Ok(Some(certificate.clone()))
    }

    pub(crate) fn observe(&mut self, message: &Value) -> io::Result<()> {
        let params = &message["params"];
        let thread = field(&self.data["binding"], "native_session_id");
        if message["method"] == "thread/started" {
            if params["thread"]["id"] == thread && params["thread"]["status"]["type"] == "idle" {
                let mut next = self.data.clone();
                next["thread_state"] = json!("idle");
                self.commit(next)?;
            }
            return Ok(());
        }
        if params["threadId"] != thread {
            return Ok(());
        }
        // Streaming deltas carry the thread ID too. Copy the ledger only for evidence events.
        let mut next;
        match field(message, "method") {
            "thread/status/changed" => {
                next = self.data.clone();
                let status = field(&params["status"], "type");
                next["thread_state"] = json!(status);
                if status == "systemError" {
                    next["system_error"] = json!(true);
                } else if !matches!(status, "idle" | "active") {
                    next["blocked"] = json!(true);
                }
            }
            "turn/started" => {
                let turn = field(&params["turn"], "id");
                let parent = &params["turn"]["rootTurnId"];
                if !parent.is_null() && parent.as_str() != Some(turn) {
                    return Ok(());
                }
                next = self.data.clone();
                next["observed_turn"] = json!(true);
                if !valid(turn)
                    || next["turns"][turn]["closed"] == true
                    || next["current"].as_str().is_some_and(|prior| {
                        prior != turn && next["turns"][prior]["closed"] == false
                    })
                {
                    next["blocked"] = json!(true);
                } else if next["turns"][turn].is_null() {
                    next["turns"][turn] = json!({"closed":false});
                    next["current"] = json!(turn);
                    next["thread_state"] = json!("active");
                }
            }
            "turn/completed" => {
                let turn = field(&params["turn"], "id");
                let parent = &params["turn"]["rootTurnId"];
                if !parent.is_null() && parent.as_str() != Some(turn) {
                    return Ok(());
                }
                next = self.data.clone();
                if valid(turn) {
                    next["observed_turn"] = json!(true);
                }
                if next["current"] == turn && !next["turns"][turn].is_null() {
                    let terminal = &params["turn"];
                    let exhausted = terminal["status"] == "failed"
                        && terminal["error"]["codexErrorInfo"] == "usageLimitExceeded";
                    let current = &mut next["turns"][turn];
                    if current["closed"] == true
                        && (current["reason"] != terminal["status"]
                            || (current["provider_exhausted"] == true) != exhausted)
                    {
                        next["blocked"] = json!(true);
                    } else {
                        current["closed"] = json!(true);
                        current["reason"] = terminal["status"].clone();
                        if exhausted {
                            current["provider_exhausted"] = json!(true);
                        }
                    }
                }
            }
            "item/started" | "item/completed" => {
                let item = &params["item"];
                let turn = field(params, "turnId");
                let id = field(item, "id");
                match field(item, "type") {
                    "userMessage" if valid(id) => {
                        next = self.data.clone();
                        observe_user(&mut next, turn, id, item);
                    }
                    "mcpToolCall"
                        if item["server"] == "swarm_voice"
                            && matches!(
                                field(item, "tool"),
                                "publish"
                                    | "swarm_read_note"
                                    | "swarm_reply"
                                    | "swarm_read_attachment"
                                    | "swarm_mailbox"
                                    | "swarm_create"
                                    | "swarm_status"
                                    | "swarm_list"
                                    | "swarm_read"
                                    | "swarm_send"
                            )
                            && valid(id) =>
                    {
                        next = self.data.clone();
                        if message["method"] == "item/completed" {
                            if !next["calls"][id].is_null() {
                                next["calls"][id]["closed"] = json!(true);
                            }
                        } else if next["current"] == turn && next["turns"][turn]["closed"] == false
                        {
                            let mut arguments = item["arguments"].clone();
                            arguments.sort_all_objects();
                            let argument_hash = canonical_hash(&arguments)?;
                            let candidate = json!({"turn":turn,"tool":item["tool"],"arguments_hash":argument_hash,"closed":false});
                            if next["calls"][id].is_null() {
                                next["calls"][id] = candidate;
                            } else if next["calls"][id] != candidate {
                                next["blocked"] = json!(true);
                            }
                        }
                    }
                    _ => return Ok(()),
                }
            }
            _ => return Ok(()),
        }
        if next != self.data {
            self.commit(next)?;
        }
        Ok(())
    }

    fn commit(&mut self, next: Value) -> io::Result<()> {
        if records(&next) > MAX_RECORDS {
            return Err(refusal("manager evidence exceeds its capacity"));
        }
        if self.write_failed {
            return Err(refusal("native manager ledger needs to be reopened"));
        }
        self.write_failed = true;
        save_evidence(&self.file, &next)?;
        self.write_failed = false;
        self.data = next;
        Ok(())
    }
}

fn records(data: &Value) -> usize {
    ["prepared", "turns", "calls", "messages"]
        .iter()
        .map(|key| data[*key].as_object().unwrap().len())
        .sum()
}

fn withdrawal_marker(data: &Value, operation: &str, certificate: &Value) -> io::Result<Value> {
    Ok(
        json!({"operation_id":operation,"voice_withdrawn":true,"certificate_hash":canonical_hash(certificate)?,
        "binding_hash":canonical_hash(&data["binding"])?,"external_input":data["external_input"]}),
    )
}

fn voice_unsubmitted(data: &Value, operation: &str, nonce: &str) -> bool {
    data["schema"] == 1
        && data["blocked"] == false
        && data["system_error"] != true
        && data["externally_steered"] != true
        && data["external_input"].is_u64()
        && is_hash(nonce)
        && data["prepared"].as_object().is_some_and(|rows| {
            rows.iter()
                .all(|(id, row)| id == nonce || row["operation_id"] != operation)
        })
        && data["turns"]
            .as_object()
            .is_some_and(|rows| rows.values().all(|row| row["nonce"] != nonce))
        && data["messages"]
            .as_object()
            .is_some_and(|rows| rows.values().all(|msg| msg != nonce && msg[1] != nonce))
}

fn read_evidence(file: &Path) -> io::Result<Value> {
    let mut durable = runtime::read_json(file)?;
    let evidence = &durable["evidence"];
    if durable["digest"] != canonical_hash(evidence)? || !evidence.is_object() {
        return Err(refusal(
            "native manager evidence failed its integrity check",
        ));
    }
    Ok(durable["evidence"].take())
}

fn save_evidence(file: &Path, evidence: &Value) -> io::Result<()> {
    runtime::write_json(
        file,
        &json!({"evidence":evidence,"digest":canonical_hash(evidence)?}),
    )
}

pub(crate) fn input_status(evidence: &Value, nonce: &str) -> Value {
    let coordinate = evidence["turns"]
        .as_object()
        .into_iter()
        .flat_map(|turns| turns.iter())
        .find(|(_, turn)| turn["nonce"] == nonce);
    let (turn, state) = match coordinate {
        Some((turn, entry)) if entry["closed"] == true => (turn.as_str(), "completed"),
        Some((turn, _)) => (turn.as_str(), "running"),
        None if evidence["prepared"][nonce]["voice_withdrawn"] == true => ("", "withdrawn"),
        None if !evidence["prepared"][nonce].is_null() => ("", "prepared"),
        None => ("", "unknown"),
    };
    let mut result = json!({"native_input_id":nonce,"native_turn_id":turn,
        "state":state,"external_input":evidence["external_input"]});
    if state == "withdrawn" {
        result["operation_id"] = evidence["prepared"][nonce]["operation_id"].clone();
    }
    if evidence["externally_steered"] == true || externally_steered(evidence) {
        result["externally_steered"] = json!(true);
    }
    result
}

/// Owner terminal input fences this ledger for good; only a replacement can resume dispatch.
fn externally_steered(evidence: &Value) -> bool {
    evidence["blocked"] == true && evidence["external_input"].as_u64().is_some_and(|n| n > 0)
}

/// The steered manager may be replaced once nothing it started is still open.
pub(crate) fn steered_quiescent(evidence: &Value) -> bool {
    let closed = |key: &str| {
        evidence[key]
            .as_object()
            .is_some_and(|rows| rows.values().all(|row| row["closed"] == true))
    };
    externally_steered(evidence)
        && evidence["system_error"] != true
        && evidence["thread_state"] == "idle"
        && closed("turns")
        && closed("calls")
}

/// Closing the native turn, reporting failure and returning to idle are distinct events.
/// A pending result can hold an unanswered input. It cannot authorize a replay.
pub(crate) fn completion_pending(evidence: &Value) -> bool {
    let turn = &evidence["turns"][field(evidence, "current")];
    turn["closed"] == true
        && match field(&evidence["binding"], "provider") {
            "claude" => {
                evidence["thread_state"] != "idle"
                    || evidence["observed_failure"] == "rate_limit"
                    || turn["reason"] == "error" && field(evidence, "observed_failure").is_empty()
            }
            "codex" => turn["provider_exhausted"] == true,
            _ => false,
        }
}

pub(crate) fn provider_exhausted(evidence: &Value) -> bool {
    let turn = &evidence["turns"][field(evidence, "current")];
    let settled = evidence["blocked"] == false
        && evidence["externally_steered"] != true
        && turn["closed"] == true;
    match field(&evidence["binding"], "provider") {
        "codex" => {
            settled
                && matches!(field(evidence, "thread_state"), "idle" | "systemError")
                && turn["reason"] == "failed"
                && turn["provider_exhausted"] == true
        }
        // Claude ends a rate-limited turn with a StopFailure hook its shim observed.
        "claude" => {
            settled
                && evidence["thread_state"] == "idle"
                && evidence["observed_failure"] == "rate_limit"
        }
        _ => false,
    }
}

/// Claude ended its closed turn because the provider refused the login or gateway token.
pub(crate) fn authentication_failed(evidence: &Value) -> bool {
    field(&evidence["binding"], "provider") == "claude"
        && evidence["turns"][field(evidence, "current")]["closed"] == true
        && evidence["thread_state"] == "idle"
        && evidence["observed_failure"] == "authentication_failed"
}

/// Claude's own result for the closed turn is an answer, so its login or token was accepted.
pub(crate) fn turn_succeeded(evidence: &Value) -> bool {
    let turn = &evidence["turns"][field(evidence, "current")];
    field(&evidence["binding"], "provider") == "claude"
        && turn["closed"] == true
        && turn["reason"] == "answer"
        && evidence["thread_state"] == "idle"
        && evidence["observed_failure"].is_null()
}

/// The exhausted turn both the runtime view and the park compare against.
pub(crate) fn exhausted_turn(evidence: &Value) -> Value {
    let mut turn = input_status(
        evidence,
        field(&evidence["turns"][field(evidence, "current")], "nonce"),
    );
    turn["state"] = json!("completed");
    turn["reason"] = json!("error");
    turn["native_turn_id"] = evidence["current"].clone();
    turn
}

pub(crate) fn resolve(evidence: &Value, input: &Value) -> io::Result<Value> {
    resolve_call(evidence, input, true)
}

/// Reconcile an exact tool invocation already durably admitted while the call was active.
pub(crate) fn resolve_recorded(evidence: &Value, input: &Value) -> io::Result<Value> {
    resolve_call(evidence, input, false)
}

fn resolve_call(evidence: &Value, input: &Value, active: bool) -> io::Result<Value> {
    let binding = &evidence["binding"];
    let meta = &input["host_meta"];
    let coordinates = crate::discord::provenance::coordinates(binding, meta)?;
    let call = &evidence["calls"][coordinates.call];
    let turn = field(call, "turn");
    let receipt = &evidence["turns"][turn];
    let nonce = field(receipt, "nonce");
    if evidence["blocked"] != false
        || evidence["externally_steered"] == true
        || input["binding"] != *binding
        || field(input, "tool_name") != call["tool"].as_str().unwrap_or("publish")
        || !call["closed"].is_boolean()
        || call["arguments_hash"] != input["arguments_hash"]
        || match binding["provider"].as_str() {
            Some("claude") => coordinates.turn.is_some() || !call["agent"].is_null(),
            _ => coordinates.turn != Some(turn),
        }
        || !receipt["closed"].is_boolean()
        || active
            && (call["closed"] != false
                || evidence["current"] != turn
                || !receipt["pending_close"].is_null()
                || receipt["closed"] != false)
        || !is_hash(nonce)
    {
        return Err(refusal(
            "native manager tool call has no exact active admission",
        ));
    }
    Ok(
        json!({"native_input_id":nonce,"native_turn_id":turn,"native_call_id":coordinates.call,"main":true}),
    )
}

fn observe_user(next: &mut Value, turn: &str, id: &str, item: &Value) {
    let client = field(item, "clientId");
    let text = item["content"]
        .as_array()
        .filter(|items| items.len() == 1 && items[0]["type"] == "text")
        .and_then(|items| items[0]["text"].as_str());
    let witness = json!([turn, client, text.map(codex_receipt::hash)]);
    if !next["messages"][id].is_null() {
        if next["messages"][id] != witness {
            next["blocked"] = json!(true);
        }
        return;
    }
    next["messages"][id] = witness;
    let pending = &next["prepared"][client];
    if !is_hash(client)
        || text.is_none_or(|text| pending["text_hash"] != codex_receipt::hash(text))
        || pending["external_input"] != next["external_input"]
        || next["current"] != turn
        || next["turns"][turn]["closed"] != false
        || next["turns"]
            .as_object()
            .unwrap()
            .values()
            .any(|prior| prior["nonce"] == client)
        || !next["turns"][turn]["nonce"].is_null()
    {
        next["blocked"] = json!(true);
        next["external_input"] = json!(
            next["external_input"]
                .as_u64()
                .unwrap_or_default()
                .saturating_add(1)
        );
        return;
    }
    next["turns"][turn]["nonce"] = json!(client);
}

fn valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn canonical_hash(value: &Value) -> io::Result<String> {
    let body = serde_json::to_string(value)?
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(format!("{:x}", Sha256::digest(body.as_bytes())))
}

fn refusal(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_certificate_survives_a_lost_native_write_acknowledgement() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let dir = root.join("session");
        let (_, composer, operation) = codex_receipt::voice_fixture(&root, "codex")?;
        let binding = &composer["manager_admission"]["binding"];
        let mut proof = Ledger::open(&dir, binding)?;
        runtime::FAIL_WRITE.with(|f| f.replace(Some((proof.file.clone(), true))));
        let err = codex_receipt::reject_voice(
            io::Error::other(codex_receipt::VoiceWithdrawn),
            &dir,
            &mut proof,
            &operation,
            &composer,
            None,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "injected durable write failure");
        assert!(proof.observe_joined_idle().is_err());
        let next = codex_receipt::operation()?;
        let fresh = "d".repeat(64);
        assert!(proof.prepare(&next, &fresh, "next", 0).is_err());
        drop(proof);
        let mut proof = Ledger::open(&dir, binding)?;
        assert!(proof.prepare(&next, &fresh, "next", 0)?);
        let saved = codex_receipt::load(
            &dir,
            &operation,
            field(binding, "session"),
            "fixture",
            field(binding, "native_session_id"),
        )?
        .unwrap();
        assert_eq!(saved["receipt"]["state"], "rejected");
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn voice_certificate_requires_unchanged_custody_and_no_native_effect() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let dir = root.join("session");
        let (_, composer, operation) = codex_receipt::voice_fixture(&root, "codex")?;
        let admission = &composer["manager_admission"];
        let nonce = field(admission, "nonce");
        let mut proof = Ledger::open(&dir, &admission["binding"])?;
        let receipt = codex_receipt::reject_voice(
            io::Error::other(codex_receipt::VoiceWithdrawn),
            &dir,
            &mut proof,
            &operation,
            &composer,
            None,
        )?;
        let read = || Ledger::voice_certificate(&dir, &operation, nonce);
        assert_eq!(read()?.unwrap()["receipt"], receipt);
        let mut different = proof.binding().clone();
        different["native_generation"] = json!("b".repeat(32));
        for (key, value) in [
            ("binding", different),
            ("external_input", json!(1)),
            ("blocked", json!(true)),
            ("turns", json!({"t1":{"nonce":nonce,"closed":true}})),
            ("messages", json!({"m1":["t1",nonce,"hash"]})),
        ] {
            let mut changed = proof.data.clone();
            changed[key] = value;
            save_evidence(&proof.file, &changed)?;
            assert!(read().is_err(), "{key}");
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn an_error_close_cannot_outrun_the_failure_hook_or_idle_observation() {
        let mut e = json!({"binding":{"provider":"claude"},"blocked":false,"thread_state":"active",
            "current":"main","turns":{"main":{"closed":true,"reason":"error"}}});
        for first in ["observed_failure", "thread_state"] {
            let mut early = e.clone();
            early[first] = if first == "thread_state" {
                json!("idle")
            } else {
                json!("rate_limit")
            };
            assert!(completion_pending(&early));
            assert!(!provider_exhausted(&early));
        }
        e["thread_state"] = json!("idle");
        e["observed_failure"] = json!("rate_limit");
        assert!(completion_pending(&e) && provider_exhausted(&e));
        e["observed_failure"] = json!("overloaded");
        assert!(!completion_pending(&e) && !provider_exhausted(&e));
        e["observed_failure"] = Value::Null;
        e["turns"]["main"]["reason"] = json!("answer");
        assert!(!completion_pending(&e));

        e["binding"]["provider"] = json!("codex");
        e["turns"]["main"] = json!({"closed":true,"reason":"failed","provider_exhausted":true});
        e["thread_state"] = json!("active");
        assert!(completion_pending(&e) && !provider_exhausted(&e));
        e["thread_state"] = json!("idle");
        assert!(completion_pending(&e) && provider_exhausted(&e));
    }

    #[test]
    fn claude_authentication_fails_only_on_its_observed_closed_turn() {
        let failed = json!({"binding":{"provider":"claude"},"blocked":false,
            "thread_state":"idle","current":"t1","external_input":0,
            "turns":{"t1":{"nonce":"a".repeat(64),"closed":true,"reason":"error"}},
            "observed_failure":"authentication_failed"});
        assert!(authentication_failed(&failed));
        assert!(!completion_pending(&failed) && !provider_exhausted(&failed));
        for (key, value) in [
            ("observed_failure", json!("rate_limit")),
            ("observed_failure", Value::Null),
            ("thread_state", json!("active")),
            ("current", json!("t2")),
            ("binding", json!({"provider":"codex"})),
        ] {
            let mut changed = failed.clone();
            changed[key] = value;
            assert!(!authentication_failed(&changed), "{key}");
        }
        let mut running = failed.clone();
        running["turns"]["t1"]["closed"] = json!(false);
        assert!(!authentication_failed(&running));
    }

    #[test]
    fn only_an_answered_claude_turn_proves_its_login() {
        let answered = json!({"binding":{"provider":"claude"},"thread_state":"idle","current":"t1",
            "turns":{"t1":{"closed":true,"reason":"answer"}},"observed_failure":null});
        assert!(turn_succeeded(&answered));
        for (path, value) in [
            ("/turns/t1/reason", json!("error")),
            ("/turns/t1/reason", json!("aborted")),
            ("/turns/t1/reason", Value::Null),
            ("/turns/t1/closed", json!(false)),
            ("/observed_failure", json!("overloaded")),
            ("/observed_failure", json!("authentication_failed")),
            ("/thread_state", json!("active")),
            ("/current", json!("t2")),
            ("/binding/provider", json!("codex")),
        ] {
            let mut changed = answered.clone();
            *changed.pointer_mut(path).unwrap() = value.clone();
            assert!(!turn_succeeded(&changed), "{path} {value}");
        }
    }

    #[test]
    fn claude_is_exhausted_only_by_an_observed_rate_limit_on_its_closed_turn() {
        let nonce = "a".repeat(64);
        let exhausted = json!({"binding":{"provider":"claude"},"blocked":false,
            "thread_state":"idle","current":"t1","external_input":2,
            "turns":{"t1":{"nonce":nonce,"closed":true}},"observed_failure":"rate_limit"});
        assert!(provider_exhausted(&exhausted));
        for (key, value) in [
            ("observed_failure", json!("overloaded")),
            ("observed_failure", Value::Null),
            ("blocked", json!(true)),
            ("externally_steered", json!(true)),
            ("thread_state", json!("active")),
            ("current", json!("t2")),
        ] {
            let mut changed = exhausted.clone();
            changed[key] = value;
            assert!(!provider_exhausted(&changed), "{key}");
        }
        let mut running = exhausted.clone();
        running["turns"]["t1"]["closed"] = json!(false);
        assert!(!provider_exhausted(&running));
        // The connector checkpoints and the shim parks the same exhausted turn.
        assert_eq!(
            exhausted_turn(&exhausted),
            json!({"native_input_id":nonce,"native_turn_id":"t1","state":"completed",
                "external_input":2,"reason":"error"})
        );
    }

    #[test]
    fn quota_diagnosis_requires_exact_terminal_root_and_keeps_effects_fenced() {
        let root = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&root).unwrap();
        let binding = json!({"provider":"codex","native_session_id":"thread"});
        let mut ledger = Ledger::open(&root, &binding).unwrap();
        ledger
            .observe(
                &json!({"method":"turn/started","params":{"threadId":"thread",
            "turn":{"id":"root","status":"inProgress"}}}),
            )
            .unwrap();
        let terminal = |thread, parent, code| {
            json!({"method":"turn/completed","params":{
            "threadId":thread,"turn":{"id":"root","rootTurnId":parent,"status":"failed",
            "error":{"codexErrorInfo":code}}}})
        };
        for (thread, parent) in [("other", "root"), ("thread", "different")] {
            ledger
                .observe(&terminal(thread, parent, "usageLimitExceeded"))
                .unwrap();
        }
        let mut malformed = terminal("thread", "root", "usageLimitExceeded");
        malformed["params"]["turn"]["rootTurnId"] = json!({"malformed":"root"});
        ledger.observe(&malformed).unwrap();
        let system_error = json!({"method":"thread/status/changed",
            "params":{"threadId":"thread","status":{"type":"systemError"}}});
        ledger.observe(&system_error).unwrap();
        assert!(Ledger::runtime_snapshot(&root, &binding).is_err());
        ledger
            .observe(&terminal("thread", "root", "usageLimitExceeded"))
            .unwrap();
        let status = Ledger::runtime_snapshot(&root, &binding).unwrap();
        assert!(provider_exhausted(&status));
        assert!(Ledger::snapshot(&root, &binding).is_err());
        assert!(
            ledger
                .prepare("operation", &"a".repeat(64), "draft", 0)
                .is_err()
        );
        ledger
            .observe(&terminal("thread", "root", "serverOverloaded"))
            .unwrap();
        assert!(Ledger::runtime_snapshot(&root, &binding).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn owner_terminal_turn_is_reported_as_steered_and_retirable_only_once_quiet() {
        let root = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&root).unwrap();
        let binding = json!({"provider":"codex","native_session_id":"thread"});
        let event = |method: &str, mut params: Value| {
            params["threadId"] = json!("thread");
            json!({"method":method,"params":params})
        };
        let idle = event("thread/status/changed", json!({"status":{"type":"idle"}}));
        let call = |method| {
            event(
                method,
                json!({"turnId":"typed","item":{"type":"mcpToolCall","id":"c1",
                    "server":"swarm_voice","tool":"publish","arguments":{}}}),
            )
        };
        let mut ledger = Ledger::open(&root, &binding).unwrap();
        ledger.observe(&idle).unwrap();
        ledger
            .observe(&event("turn/started", json!({"turn":{"id":"typed"}})))
            .unwrap();
        ledger
            .observe(&event(
                "item/started",
                json!({"turnId":"typed","item":{"type":"userMessage","id":"m1",
                    "content":[{"type":"text","text":"l"}]}}),
            ))
            .unwrap();
        ledger.observe(&call("item/started")).unwrap();
        // Every other native manager operation stays fenced after owner terminal input.
        assert!(Ledger::snapshot(&root, &binding).is_err());
        let steered = Ledger::runtime_snapshot(&root, &binding).unwrap();
        assert_eq!(input_status(&steered, "")["externally_steered"], true);
        assert!(!steered_quiescent(&steered));
        for frame in [
            event(
                "item/agentMessage/delta",
                json!({"turnId":"typed","delta":"ok"}),
            ),
            event(
                "item/completed",
                json!({"turnId":"typed","item":{"type":"agentMessage","id":"c1"}}),
            ),
        ] {
            ledger.observe(&frame).unwrap();
        }
        assert_eq!(ledger.data, steered);
        ledger.observe(&call("item/completed")).unwrap();
        ledger
            .observe(&event(
                "turn/completed",
                json!({"turn":{"id":"typed","status":"completed"}}),
            ))
            .unwrap();
        assert!(!steered_quiescent(
            &Ledger::runtime_snapshot(&root, &binding).unwrap()
        ));
        ledger.observe(&idle).unwrap();
        assert!(steered_quiescent(
            &Ledger::runtime_snapshot(&root, &binding).unwrap()
        ));
        std::fs::remove_dir_all(&root).unwrap();

        // A ledger blocked by anything other than owner input is never retirable this way.
        runtime::private_dir(&root).unwrap();
        let mut ledger = Ledger::open(&root, &binding).unwrap();
        ledger
            .observe(&event(
                "thread/status/changed",
                json!({"status":{"type":"notLoaded"}}),
            ))
            .unwrap();
        assert!(Ledger::runtime_snapshot(&root, &binding).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
