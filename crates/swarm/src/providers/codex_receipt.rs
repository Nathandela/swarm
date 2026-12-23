use crate::supervisor::runtime;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub(crate) fn operation() -> io::Result<String> {
    let mut nonce = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let token: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("semantic:{}:{token}", unix_ms()))
}

fn issued(id: &str) -> Option<u128> {
    let mut parts = id.split(':');
    if parts.next()? != "semantic" {
        return None;
    }
    let epoch = parts.next()?;
    let at: u128 = epoch.parse().ok()?;
    let nonce = parts.next()?;
    if at == 0
        || epoch != at.to_string()
        || epoch.len() > 13
        || nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || parts.next().is_some()
    {
        return None;
    }
    Some(at)
}

pub(crate) fn timely(id: &str) -> bool {
    issued(id)
        .is_some_and(|at| at <= unix_ms() + 30_000 && unix_ms().saturating_sub(at) <= 3_600_000)
}

pub(crate) fn instance(token: &str) -> String {
    provider_instance("codex", token)
}

pub(crate) fn provider_instance(agent: &str, token: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("{agent}-semantic-instance:{token}"))
    )
}

pub(crate) fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))
}

fn path(dir: &Path, operation: &str) -> io::Result<PathBuf> {
    if issued(operation).is_none() {
        return Err(io::Error::other("invalid semantic operation ID"));
    }
    Ok(dir
        .join("semantic")
        .join(format!("{:x}.json", Sha256::digest(operation))))
}

pub(crate) fn canonical_thread(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, ch)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                ch == b'-'
            } else {
                hex(ch)
            }
        })
}

fn hex(ch: u8) -> bool {
    ch.is_ascii_digit() || (b'a'..=b'f').contains(&ch)
}

fn durable_dir(dir: &Path) -> io::Result<()> {
    runtime::private_dir(dir)?;
    File::open(
        dir.parent()
            .ok_or_else(|| io::Error::other("missing semantic parent directory"))?,
    )?
    .sync_all()
}

pub(crate) fn bind(
    root: &Path,
    operation: &str,
    target: &str,
    incarnation: &str,
    text: &str,
) -> io::Result<()> {
    bind_intent(root, operation, target, incarnation, &hash(text))
}

pub(crate) fn bind_intent(
    root: &Path,
    operation: &str,
    target: &str,
    incarnation: &str,
    intent: &str,
) -> io::Result<()> {
    bind_operation(root, operation, target, incarnation, intent, None)
}

#[derive(Debug)]
pub(crate) struct StaleChoice;
impl std::fmt::Display for StaleChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the original worker question is no longer current")
    }
}
impl std::error::Error for StaleChoice {}

#[derive(Debug)]
pub(crate) struct SelectedUnavailable;
impl std::fmt::Display for SelectedUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("selected discussion awaiting verified history")
    }
}
impl std::error::Error for SelectedUnavailable {}

#[derive(Debug)]
pub(crate) struct VoiceWithdrawn;
impl std::fmt::Display for VoiceWithdrawn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("voice cutover lacked current room authority")
    }
}
impl std::error::Error for VoiceWithdrawn {}

const VOICE_WITHDRAWN: &str = "unsubmitted_voice_v1";

fn voice_result(operation: &str, composer: &Value) -> Value {
    let binding = &composer["manager_admission"]["binding"];
    let mut result = json!({"operation_id":operation,"session":composer["session"],
        "session_instance":composer["session_instance"],"native_session_id":binding["native_session_id"],
        "agent":binding["provider"],"state":"outcome_unknown"});
    if binding["provider"] == "claude" {
        result["native_generation"] = binding["native_generation"].clone();
        result["origin"] = composer["origin"].clone();
    }
    result
}

fn voice_rejection(operation: &str, composer: &Value) -> io::Result<Value> {
    let mut result = voice_result(operation, composer);
    result["state"] = json!("rejected");
    result["rejection_code"] = json!(VOICE_WITHDRAWN);
    result["composer_hash"] = json!(hash(&serde_json::to_string(composer)?));
    Ok(result)
}

pub(crate) fn exact_voice_rejection(
    operation: &str,
    composer: &Value,
    receipt: &Value,
    observation: &Value,
) -> io::Result<bool> {
    let admission = &composer["manager_admission"];
    Ok(receipt["rejection_code"] == VOICE_WITHDRAWN
        && issued(operation).is_some()
        && composer["origin"]["voice"].is_object()
        && *receipt == voice_rejection(operation, composer)?
        && observation
            == &json!({"state":"withdrawn","operation_id":operation,
            "native_input_id":admission["nonce"],"native_turn_id":"",
            "external_input":admission["expected_external_input"]}))
}

// The live provider still owns this request. Never infer non-submission from
// persisted outcome_unknown alone, a timeout, or an error returned by a peer.
pub(crate) fn reject_voice(
    error: io::Error,
    dir: &Path,
    proof: &mut super::codex_proof::Ledger,
    operation: &str,
    composer: &Value,
    pending: Option<&Value>,
) -> io::Result<Value> {
    use crate::ipc::field;
    if !error.get_ref().is_some_and(|e| e.is::<VoiceWithdrawn>()) {
        return Err(error);
    }
    let binding = proof.binding();
    let origin = &composer["origin"];
    let intent = hash(field(composer, "text"));
    let refusal = voice_rejection(operation, composer)?;
    let root = dir
        .parent()
        .ok_or_else(|| io::Error::other("missing semantic root"))?;
    verify_binding(
        root,
        operation,
        field(composer, "session"),
        field(composer, "session_instance"),
        &intent,
    )?;
    let fence = voice_fence(dir)?;
    let dispatch = runtime::read_json(&manager_dispatch_path(dir, operation)?)?;
    let saved = match runtime::read_json(&path(dir, operation)?) {
        Ok(value) => Some(value),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    if !origin["voice"].is_object()
        || !origin["worker_wake"].is_null()
        || !origin["decision"].is_null()
        || !matches!(field(binding, "provider"), "codex" | "claude")
        || binding["session"] != composer["session"]
        || binding["session_instance"] != composer["session_instance"]
        || (fence == operation) != pending.is_some()
        || pending.is_some_and(|value| *value != voice_result(operation, composer))
        || saved != pending.map(|value| json!({"intent":intent,"receipt":value}))
        || dispatch
            != json!({
                "operation_id":operation,"session":composer["session"],"session_instance":composer["session_instance"],
                "intent":intent,"composer_hash":refusal["composer_hash"],
                "voice_nonce":composer["manager_admission"]["nonce"],
                "origin_hash":hash(&serde_json::to_string(origin)?),"state":"dispatching"
            })
    {
        return Err(io::Error::other("unverified voice cutover"));
    }
    // The native write is the commit point. Receipt reads can finish this
    // exact refusal if the process stops before the second file is published.
    let certificate = json!({"receipt":refusal,"fence":fence,
        "dispatch_hash":hash(&serde_json::to_string(&dispatch)?),
        "prior_hash":saved.as_ref().map(|row| hash(&row.to_string()))});
    proof.withdraw_voice(dir, operation, composer, pending.is_some(), &certificate)?;
    save(dir, operation, &intent, &refusal)?;
    Ok(refusal)
}

fn voice_fence(dir: &Path) -> io::Result<Value> {
    match runtime::read_json(&dir.join("semantic/pending.json")) {
        Ok(id) if id.as_str().and_then(issued).is_some() => Ok(id),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        _ => Err(io::Error::other("unverified voice operation fence")),
    }
}

pub(super) fn finish_voice(dir: &Path, certificate: &Value) -> io::Result<()> {
    let expected = &certificate["receipt"];
    let operation = crate::ipc::field(expected, "operation_id");
    let file = path(dir, operation)?;
    let recovered = recover_voice(dir, operation, None)?
        .filter(|record| record["receipt"] == *expected)
        .ok_or_else(|| io::Error::other("missing native voice refusal"))?;
    match runtime::read_json(&file) {
        Ok(saved) if saved == recovered => {
            // A prior rename may have succeeded without its directory sync.
            return File::open(file.parent().unwrap())?.sync_all();
        }
        Ok(saved) if certificate["prior_hash"] == hash(&saved.to_string()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(io::Error::other("conflicting voice receipt")),
    }
    runtime::write_json(&file, &recovered)
}

fn recover_voice(dir: &Path, operation: &str, saved: Option<Value>) -> io::Result<Option<Value>> {
    use crate::ipc::field;
    let dispatch = match runtime::read_json(&manager_dispatch_path(dir, operation)?) {
        Ok(record) if record["voice_nonce"].is_string() => record,
        Ok(_) => return Ok(saved),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(saved),
        Err(err) => return Err(err),
    };
    let Some(certificate) = super::codex_proof::Ledger::voice_certificate(
        dir,
        operation,
        field(&dispatch, "voice_nonce"),
    )?
    else {
        return Ok(saved);
    };
    let receipt = &certificate["receipt"];
    if receipt["state"] != "rejected"
        || receipt["rejection_code"] != VOICE_WITHDRAWN
        || receipt["composer_hash"] != dispatch["composer_hash"]
        || dispatch["operation_id"] != operation
        || dispatch["session"] != receipt["session"]
        || dispatch["session_instance"] != receipt["session_instance"]
        || dispatch["state"] != "dispatching"
        || certificate["dispatch_hash"] != hash(&serde_json::to_string(&dispatch)?)
        || certificate.get("fence") != Some(&voice_fence(dir)?)
        || saved
            .as_ref()
            .is_some_and(|prior| certificate["prior_hash"] != hash(&prior.to_string()))
    {
        return Err(io::Error::other("conflicting voice withdrawal evidence"));
    }
    verify_binding(
        dir.parent()
            .ok_or_else(|| io::Error::other("missing semantic root"))?,
        operation,
        field(receipt, "session"),
        field(receipt, "session_instance"),
        field(&dispatch, "intent"),
    )?;
    Ok(Some(json!({"intent":dispatch["intent"],"receipt":receipt})))
}

const STALE_CHOICE: &str = "unadmitted_choice_v1";
const SELECTED_UNAVAILABLE: &str = "unadmitted_selected_v1";

#[derive(Clone, Copy)]
enum Refusal {
    Direct,
    StaleChoice,
    SelectedUnavailable,
}

// Called under the same operation lock as normal admission. A missing receipt
// alone says nothing about submission. Reject any evidence of dispatch or
// native preparation before permanently excluding this operation from bind().
pub(crate) fn reject_selected(
    root: &Path,
    dir: &Path,
    operation: &str,
    session: &str,
    instance: &str,
    composer: &Value,
) -> io::Result<Value> {
    let admission = &composer["manager_admission"];
    let binding = &admission["binding"];
    let nonce = crate::ipc::field(admission, "nonce");
    let evidence = super::codex_proof::Ledger::snapshot(dir, binding)?;
    let pending = match runtime::read_json(&dir.join("semantic/pending.json")) {
        Ok(value) => value
            .as_str()
            .is_none_or(|id| id == operation || issued(id).is_none()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    if composer["session_instance"] != instance
        || composer["session"] != session
        || binding["session"] != session
        || binding["session_instance"] != instance
        || !matches!(binding["provider"].as_str(), Some("claude" | "codex"))
        || !composer["origin"]["worker_wake"].is_null()
        || nonce.len() != 64
        || !nonce.bytes().all(hex)
        || pending
        || path(dir, operation)?.try_exists()?
        || manager_dispatch_path(dir, operation)?.try_exists()?
        || evidence["external_input"] != admission["expected_external_input"]
        || evidence["externally_steered"] == true
        || !evidence["turns"].is_object()
        || evidence["prepared"].as_object().is_none_or(|rows| {
            rows.contains_key(nonce) || rows.values().any(|row| row["operation_id"] == operation)
        })
        || super::codex_proof::input_status(&evidence, nonce)["state"] != "unknown"
    {
        return Err(io::Error::other(
            "selected input may already have reached its provider",
        ));
    }
    bind_operation(
        root,
        operation,
        session,
        instance,
        &hash(&serde_json::to_string(composer)?),
        Some((instance, Refusal::SelectedUnavailable)),
    )?;
    unadmitted_rejection(root, operation, session)?
        .ok_or_else(|| io::Error::other("missing selected discussion refusal"))
}

pub(crate) fn exact_selected_rejection(
    operation: &str,
    composer: &Value,
    receipt: &Value,
) -> io::Result<bool> {
    Ok(issued(operation).is_some()
        && receipt["rejection_code"] == SELECTED_UNAVAILABLE
        && receipt
            == &json!({"operation_id":operation,"session":composer["session"],
            "session_instance":composer["session_instance"],"state":"rejected",
            "rejection_code":SELECTED_UNAVAILABLE,
            "composer_hash":hash(&serde_json::to_string(composer)?)}))
}

pub(crate) fn reject_choice(
    root: &Path,
    dir: &Path,
    operation: &str,
    session: &str,
    instance: &str,
    composer: &Value,
) -> io::Result<Value> {
    if composer["session_instance"] != instance
        || composer["session"] != session
        || !composer["origin"]["decision"].is_object()
        || !composer["manager_admission"]["nonce"].is_string()
        || path(dir, operation)?.try_exists()?
        || manager_dispatch_path(dir, operation)?.try_exists()?
    {
        return Err(io::Error::other(
            "choice may already have reached its provider",
        ));
    }
    bind_operation(
        root,
        operation,
        session,
        instance,
        &hash(&serde_json::to_string(composer)?),
        Some((instance, Refusal::StaleChoice)),
    )?;
    unadmitted_rejection(root, operation, session)?
        .ok_or_else(|| io::Error::other("missing choice refusal"))
}

pub(crate) fn exact_choice_rejection(
    operation: &str,
    composer: &Value,
    receipt: &Value,
) -> io::Result<bool> {
    Ok(issued(operation).is_some()
        && composer["origin"]["decision"].is_object()
        && receipt
            == &json!({"operation_id":operation,"session":composer["session"],
            "session_instance":composer["session_instance"],"state":"rejected","rejection_code":STALE_CHOICE,
            "composer_hash":hash(&serde_json::to_string(composer)?)}))
}

pub(crate) fn reject_unadmitted(
    root: &Path,
    operation: &str,
    session: &str,
    current_instance: &str,
    body: &Value,
) -> io::Result<()> {
    let instance = body["session_instance"].as_str().unwrap_or_default();
    bind_operation(
        root,
        operation,
        session,
        instance,
        &hash(&serde_json::to_string(body)?),
        Some((current_instance, Refusal::Direct)),
    )
}

/// Speech, decisions and worker notes retry their own operation. A plain message does not.
pub(crate) fn plain(origin: &Value) -> bool {
    ["voice", "decision", "worker_wake"]
        .iter()
        .all(|key| origin[*key].is_null())
        && !crate::ipc::field(origin, "request_id").starts_with("mail_")
}

pub(crate) fn unadmitted_rejection(
    root: &Path,
    operation: &str,
    session: &str,
) -> io::Result<Option<Value>> {
    if issued(operation).is_none() {
        return Ok(None);
    }
    match runtime::read_json(&operation_path(root, operation)) {
        Ok(binding) if binding["unadmitted_dispatcher"] == true => {
            if binding["operation"] != operation || binding["session"] != session {
                return Err(io::Error::other(
                    "semantic operation does not belong to this session",
                ));
            }
            let mut result = json!({"operation_id":operation,"session":session,
                "session_instance":binding["instance"],"state":"rejected"});
            if let Some(code) = binding.get("selected_refusal") {
                if code != SELECTED_UNAVAILABLE
                    || binding
                        != json!({
                            "operation":operation,"session":session,"instance":binding["instance"],
                            "intent":binding["intent"],"unadmitted_dispatcher":true,"selected_refusal":code
                        })
                {
                    return Err(io::Error::other("damaged selected discussion refusal"));
                }
                result["rejection_code"] = code.clone();
                result["composer_hash"] = binding["intent"].clone();
            } else if binding["choice_refusal"] == true {
                result["rejection_code"] = json!(STALE_CHOICE);
                result["composer_hash"] = binding["intent"].clone();
            }
            Ok(Some(result))
        }
        Ok(_) => Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn operation_path(root: &Path, operation: &str) -> PathBuf {
    root.join("operations")
        .join(format!("semantic-{:x}.json", Sha256::digest(operation)))
}

/// Undo a binding whose request never left the supervisor.
pub(crate) fn unbind(root: &Path, operation: &str) -> io::Result<()> {
    std::fs::remove_file(operation_path(root, operation))
}

fn bind_operation(
    root: &Path,
    operation: &str,
    target: &str,
    incarnation: &str,
    intent: &str,
    unadmitted: Option<(&str, Refusal)>,
) -> io::Result<()> {
    if !timely(operation) {
        return Err(io::Error::other("invalid semantic operation ID"));
    }
    let dir = root.join("operations");
    durable_dir(root)?;
    durable_dir(&dir)?;
    let path = operation_path(root, operation);
    let mut binding =
        json!({"operation":operation,"session":target,"instance":incarnation,"intent":intent});
    if let Some((_, reason)) = unadmitted {
        binding["unadmitted_dispatcher"] = json!(true);
        match reason {
            Refusal::Direct => {}
            Refusal::StaleChoice => binding["choice_refusal"] = json!(true),
            Refusal::SelectedUnavailable => {
                binding["selected_refusal"] = json!(SELECTED_UNAVAILABLE)
            }
        }
    }
    match runtime::read_json(&path) {
        Ok(saved) if saved == binding => Ok(()),
        Ok(_) => Err(io::Error::other(
            "semantic operation is already bound to another request",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if unadmitted.is_some_and(|(current, _)| current != incarnation) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "dispatcher session incarnation changed; refresh before sending",
                ));
            }
            runtime::write_json(&path, &binding)
        }
        Err(err) => Err(err),
    }
}

pub(crate) fn verify_binding(
    root: &Path,
    operation: &str,
    target: &str,
    incarnation: &str,
    intent: &str,
) -> io::Result<()> {
    if issued(operation).is_none() {
        return Err(io::Error::other("invalid semantic operation ID"));
    }
    let stored = runtime::read_json(&operation_path(root, operation))?;
    let expected =
        json!({"operation":operation,"session":target,"instance":incarnation,"intent":intent});
    if stored != expected {
        return Err(io::Error::other(
            "semantic receipt has no exact operation binding",
        ));
    }
    Ok(())
}

fn manager_dispatch_path(dir: &Path, operation: &str) -> io::Result<PathBuf> {
    let receipt = path(dir, operation)?;
    Ok(receipt.with_file_name(format!(
        "dispatcher-{}",
        receipt.file_name().unwrap().to_string_lossy()
    )))
}

pub(crate) fn manager_dispatch(
    dir: &Path,
    operation: &str,
    composer: &Value,
    held: bool,
) -> io::Result<bool> {
    use crate::ipc::field;

    let session = field(composer, "session");
    let instance = field(composer, "session_instance");
    let intent = hash(field(composer, "text"));
    verify_binding(
        dir.parent()
            .ok_or_else(|| io::Error::other("missing semantic operation root"))?,
        operation,
        session,
        instance,
        &intent,
    )?;
    let path = manager_dispatch_path(dir, operation)?;
    let mut record = json!({"operation_id":operation,"session":session,"session_instance":instance,
        "intent":intent,"composer_hash":hash(&serde_json::to_string(composer)?)});
    match runtime::read_json(&path) {
        Ok(mut saved) => {
            let outcome = saved
                .as_object_mut()
                .and_then(|object| object.shift_remove("state"));
            if let Some(origin) = saved
                .as_object_mut()
                .and_then(|obj| obj.shift_remove("origin_hash"))
                && origin != hash(&serde_json::to_string(&composer["origin"])?)
            {
                return Err(io::Error::other("dispatcher origin changed"));
            }
            if let Some(nonce) = saved
                .as_object_mut()
                .and_then(|obj| obj.shift_remove("voice_nonce"))
                && (!composer["origin"]["voice"].is_object()
                    || nonce != composer["manager_admission"]["nonce"])
            {
                return Err(io::Error::other("dispatcher voice nonce changed"));
            }
            if saved != record {
                return Err(io::Error::other(
                    "dispatcher operation has a different composer",
                ));
            }
            match outcome.as_ref().and_then(Value::as_str) {
                Some("rejected") => return Ok(true),
                Some("dispatching") if !held => return Ok(false),
                Some("dispatching") => {
                    return Err(io::Error::other(
                        "earlier dispatcher input may have reached its provider",
                    ));
                }
                _ => {
                    return Err(io::Error::other(
                        "dispatcher operation has an unknown outcome",
                    ));
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    if held && self::path(dir, operation)?.try_exists()? {
        return Err(io::Error::other(
            "earlier dispatcher input may have reached its provider",
        ));
    }
    record["origin_hash"] = json!(hash(&serde_json::to_string(&composer["origin"])?));
    if !held && composer["origin"]["voice"].is_object() {
        record["voice_nonce"] = composer["manager_admission"]["nonce"].clone();
    }
    record["state"] = json!(if held { "rejected" } else { "dispatching" });
    durable_dir(path.parent().unwrap())?;
    runtime::write_json(&path, &record)?;
    Ok(held)
}

pub(crate) fn manager_draft_rejection(
    dir: &Path,
    root: &Path,
    operation: &str,
    session: &str,
    instance: &str,
) -> io::Result<Option<Value>> {
    if issued(operation).is_none() {
        return Ok(None);
    }
    match runtime::read_json(&manager_dispatch_path(dir, operation)?) {
        Ok(record)
            if record["state"] == "rejected"
                && record["operation_id"] == operation
                && record["session"] == session
                && record["session_instance"] == instance =>
        {
            verify_binding(
                root,
                operation,
                session,
                instance,
                crate::ipc::field(&record, "intent"),
            )?;
            Ok(Some(
                json!({"operation_id":operation,"session":session,"session_instance":instance,
                "state":"rejected","rejection_code":crate::shim::manager_terminal::CODE}),
            ))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn fence(
    dir: &Path,
    operation: &str,
    session: &str,
    token: &str,
    thread: &str,
) -> io::Result<()> {
    fence_for(dir, operation, session, token, thread, "codex")
}

pub(crate) fn fence_for(
    dir: &Path,
    operation: &str,
    session: &str,
    token: &str,
    thread: &str,
    agent: &str,
) -> io::Result<()> {
    let semantic = dir.join("semantic");
    durable_dir(&semantic)?;
    let pending = semantic.join("pending.json");
    require_resolved(dir, session, token, thread, agent)?;
    runtime::write_json(&pending, &json!(operation))
}

pub(crate) fn require_resolved(
    dir: &Path,
    session: &str,
    token: &str,
    thread: &str,
    agent: &str,
) -> io::Result<()> {
    let pending = dir.join("semantic/pending.json");
    match runtime::read_json(&pending) {
        Ok(value) => {
            let prior = value
                .as_str()
                .ok_or_else(|| io::Error::other("damaged pending semantic record"))?;
            let receipt = load_for(dir, prior, session, token, thread, agent)?;
            if !receipt.is_some_and(|record| {
                matches!(
                    record["receipt"]["state"].as_str(),
                    Some("native_accepted" | "submitted" | "rejected")
                )
            }) {
                return Err(io::Error::other(
                    "an earlier semantic operation remains unresolved",
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(())
}
pub(crate) fn save(dir: &Path, operation: &str, hash: &str, receipt: &Value) -> io::Result<()> {
    let path = path(dir, operation)?;
    durable_dir(path.parent().expect("receipt directory"))?;
    runtime::write_json(&path, &json!({"intent":hash,"receipt":receipt}))
}

// Dispatcher origins include team, voice and mailbox inputs that ordinary workers cannot accept.
fn claude_origin(dir: &Path, record: &Value) -> io::Result<bool> {
    use crate::ipc::field;
    let receipt = &record["receipt"];
    let op = field(receipt, "operation_id");
    let origin = &receipt["origin"];
    let dispatch = match runtime::read_json(&manager_dispatch_path(dir, op)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(super::agy_input::origin(origin).is_ok());
        }
        other => other?,
    };
    if dispatch["state"] != "dispatching"
        || dispatch["operation_id"] != op
        || dispatch["session"] != receipt["session"]
        || dispatch["session_instance"] != receipt["session_instance"]
        || dispatch["intent"] != record["intent"]
    {
        return Ok(false);
    }
    if let Some(digest) = dispatch.get("origin_hash") {
        return Ok(*digest == hash(&serde_json::to_string(origin)?));
    }
    // Older dispatch records only stored the full composer hash.
    if super::agy_input::origin(origin).is_ok() {
        return Ok(true);
    }
    let mut team = origin.clone();
    if team["kind"] != "team_participant"
        || field(origin, "guild_id").is_empty()
        || field(origin, "discussion_id").is_empty()
        || origin["actor_id"] != origin["requester_id"]
    {
        return Ok(false);
    }
    team["kind"] = json!("external");
    Ok(super::agy_input::origin(&team).is_ok())
}

fn valid(
    record: &Value,
    operation: &str,
    session: &str,
    token: &str,
    thread: &str,
    agent: &str,
) -> bool {
    let receipt = &record["receipt"];
    matches!(agent, "agy" | "codex" | "claude")
        && receipt["operation_id"] == operation
        && receipt["session"] == session
        && receipt["session_instance"] == provider_instance(agent, token)
        && receipt["agent"] == agent
        && canonical_thread(thread)
        && receipt["native_session_id"] == thread
        && record["intent"]
            .as_str()
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(hex))
        && (agent == "codex"
            || receipt["native_generation"].as_str().is_some_and(|id| {
                if agent == "agy" {
                    runtime::valid_id(id)
                } else {
                    id.len() == 32 && id.bytes().all(hex)
                }
            }))
        && match receipt["state"].as_str() {
            Some("submitted") if matches!(agent, "agy" | "claude") => {
                receipt["native_turn_id"].is_null()
            }
            Some("native_accepted") if agent == "codex" => {
                receipt["native_turn_id"].as_str().is_some_and(|id| {
                    !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
                })
            }
            Some("outcome_unknown" | "rejected") => receipt["native_turn_id"].is_null(),
            _ => false,
        }
}

pub(crate) fn load(
    dir: &Path,
    operation: &str,
    session: &str,
    token: &str,
    thread: &str,
) -> io::Result<Option<Value>> {
    load_for(dir, operation, session, token, thread, "codex")
}

pub(crate) fn load_for(
    dir: &Path,
    operation: &str,
    session: &str,
    token: &str,
    thread: &str,
    agent: &str,
) -> io::Result<Option<Value>> {
    let mut saved = match runtime::read_json(&path(dir, operation)?) {
        Ok(record) => Some(record),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if matches!(agent, "codex" | "claude")
        && saved
            .as_ref()
            .is_none_or(|record| record["receipt"]["state"] == "outcome_unknown")
    {
        saved = recover_voice(dir, operation, saved)?;
    }
    match saved {
        None => Ok(None),
        Some(record)
            if valid(&record, operation, session, token, thread, agent)
                && match agent {
                    "claude" => claude_origin(dir, &record)?,
                    "agy" => super::agy_input::origin(&record["receipt"]["origin"]).is_ok(),
                    _ => true,
                } =>
        {
            Ok(Some(record))
        }
        Some(_) => Err(io::Error::other("damaged semantic receipt")),
    }
}

#[cfg(test)]
pub(crate) fn voice_fixture(root: &Path, agent: &str) -> io::Result<(Value, Value, String)> {
    runtime::private_dir(root)?;
    let dir = root.join("session");
    runtime::private_dir(&dir)?;
    let session = "ep/manager";
    let instance = provider_instance(agent, "fixture");
    let scope = json!({"installation_id":"install","owner_id":"300","application_id":"200",
        "channel_id":"400","supervisor_socket":"fixture.sock","launch":{"agent":agent,
        "manager":{"conversation_id":"discord-teammate-fixture","auth_file":root.join("manager-v1/bridge.auth")}}});
    let binding = json!({"session":session,"session_instance":instance,"provider":agent,
        "native_session_id":"019dc0a0-6bd5-71e1-9bd7-629de956bfe4","native_generation":"a".repeat(32),
        "conversation_id":"discord-teammate-fixture"});
    let call = "b".repeat(32);
    let id = format!(
        "dv_{}",
        &hash(&json!(["install", call, 1]).to_string())[..32]
    );
    let revision = hash(&json!("hello").to_string());
    let origin = json!({"kind":"owner_direct","installation_id":"install","discussion_id":"fixture",
        "actor_id":"300","requester_id":"300","channel_id":"400","request_id":id,"revision":revision,
        "voice":{"body_hash":revision,"call_id":call,"generation":1,"turn_id":1,
            "speaker_id":"300","supervisor_socket":"fixture.sock"}});
    let nonce = crate::discord::manager_nonce(
        "fixture",
        &json!(id),
        &json!(revision),
        &binding,
        &json!(0),
    )?;
    let composer = json!({"session":session,"session_instance":instance,"text":"hello","origin":origin,
        "manager_admission":{"nonce":nonce,"binding":binding,"expected_external_input":0}});
    let op = operation()?;
    let input = json!({"composer":composer,"source_id":id,"operation":op});
    runtime::write_json(
        &root.join("rust-text-v1.json"),
        &json!({"version":4,
        "identity":["install","200","300","400","fixture.sock"],"outbox":{},
        "manager":{"generation":1,"launch":scope["launch"],"binding":binding,"session":session,"input":input},
        "messages":{(id.as_str()):{"operation_id":id,"revision":revision,"text":"hello","voice_origin":origin,
            "state":"sending","native_input_id":nonce,"native_binding":binding}}}),
    )?;
    bind(root, &op, session, &instance, "hello")?;
    assert!(!manager_dispatch(&dir, &op, &composer, false)?);
    Ok((scope, composer, op))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_withdrawal_survives_stop_before_receipt_commit() -> io::Result<()> {
        use crate::{
            ipc::field,
            providers::codex_proof::{Ledger, input_status},
        };
        for agent in ["codex", "claude"] {
            for prepared in [false, true] {
                let root = crate::test_temp::root().join(runtime::random_id()?);
                let dir = root.join("session");
                let (_, composer, op) = voice_fixture(&root, agent)?;
                let admission = &composer["manager_admission"];
                let nonce = field(admission, "nonce");
                let binding = &admission["binding"];
                let native = field(binding, "native_session_id");
                let session = field(binding, "session");
                let mut proof = Ledger::open(&dir, binding)?;
                let old = voice_result(&op, &composer);
                if prepared {
                    assert!(proof.prepare(&op, nonce, "hello", 0)?);
                    fence_for(&dir, &op, session, "fixture", native, agent)?;
                    save(&dir, &op, &hash("hello"), &old)?;
                }
                let expected = voice_rejection(&op, &composer)?;
                let file = path(&dir, &op)?;
                runtime::FAIL_WRITE.with(|f| f.replace(Some((file.clone(), false))));
                let failure = reject_voice(
                    io::Error::other(VoiceWithdrawn),
                    &dir,
                    &mut proof,
                    &op,
                    &composer,
                    prepared.then_some(&old),
                )
                .unwrap_err();
                assert_eq!(failure.to_string(), "injected durable write failure");
                drop(proof);
                let mut proof = Ledger::open(&dir, binding)?;
                let read = || load_for(&dir, &op, session, "fixture", native, agent);
                let recovered = read()?.unwrap();
                assert_eq!(recovered["receipt"], expected);
                assert!(exact_voice_rejection(
                    &op,
                    &composer,
                    &expected,
                    &input_status(&Ledger::snapshot(&dir, binding)?, nonce)
                )?);
                require_resolved(&dir, session, "fixture", native, agent)?;
                assert_eq!(file.try_exists()?, prepared);
                if prepared {
                    assert_eq!(runtime::read_json(&file)?["receipt"], old);
                }
                assert!(load_for(&dir, &op, session, "other", native, agent).is_err());

                let dispatch_file = manager_dispatch_path(&dir, &op)?;
                let dispatch = runtime::read_json(&dispatch_file)?;
                let mut changed = dispatch.clone();
                changed["origin_hash"] = json!("changed");
                runtime::write_json(&dispatch_file, &changed)?;
                assert!(read().is_err());
                let mut changed = dispatch.clone();
                changed.as_object_mut().unwrap().shift_remove("voice_nonce");
                runtime::write_json(&dispatch_file, &changed)?;
                assert!(read()?.is_none_or(|r| r["receipt"] == old));
                runtime::write_json(&dispatch_file, &dispatch)?;
                let operation_file = operation_path(&root, &op);
                let original = runtime::read_json(&operation_file)?;
                runtime::write_json(&operation_file, &json!({}))?;
                assert!(read().is_err());
                runtime::write_json(&operation_file, &original)?;
                let pointer = dir.join("semantic/pending.json");
                runtime::write_json(&pointer, &json!(operation()?))?;
                assert!(read().is_err());
                if prepared {
                    runtime::write_json(&pointer, &json!(op))?;
                } else {
                    std::fs::remove_file(&pointer)?;
                }
                let mut conflict = old.clone();
                conflict["possible_effect"] = json!(true);
                save(&dir, &op, &hash("hello"), &conflict)?;
                assert!(read().is_err());
                let mut positive = old.clone();
                if agent == "codex" {
                    positive["state"] = json!("native_accepted");
                    positive["native_turn_id"] = json!("accepted");
                } else {
                    positive["state"] = json!("submitted");
                }
                save(&dir, &op, &hash("hello"), &positive)?;
                assert_eq!(read()?.unwrap()["receipt"], positive);
                let next = operation()?;
                let fresh = "d".repeat(64);
                assert!(proof.prepare(&next, &fresh, "next", 0).is_err());
                assert_eq!(runtime::read_json(&file)?["receipt"], positive);
                std::fs::remove_file(&file)?;
                assert_eq!(read()?.unwrap(), recovered);
                assert!(proof.prepare(&op, nonce, "hello", 0).is_err());
                if prepared {
                    save(&dir, &op, &hash("hello"), &old)?;
                }
                runtime::FAIL_WRITE.with(|f| f.replace(Some((file.clone(), false))));
                assert!(proof.prepare(&next, &fresh, "next", 0).is_err());
                assert_eq!(read()?.unwrap(), recovered);
                runtime::FAIL_WRITE.with(|f| f.replace(Some((file.clone(), true))));
                assert!(proof.prepare(&next, &fresh, "next", 0).is_err());
                assert_eq!(read()?.unwrap(), recovered);
                assert!(proof.prepare(&next, &fresh, "next", 0)?);
                fence_for(&dir, &next, session, "fixture", native, agent)?;
                drop(proof);
                Ledger::open(&dir, binding)?;
                assert_eq!(read()?.unwrap(), recovered);
                assert_eq!(runtime::read_json(&file)?, recovered);
                std::fs::remove_dir_all(root)?;
            }
        }
        Ok(())
    }

    #[test]
    fn voice_withdrawal_cannot_promote_a_peer_error_or_replace_any_effect() -> io::Result<()> {
        use crate::ipc::field;
        for agent in ["codex", "claude"] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            let dir = root.join("session");
            let (_, composer, op) = voice_fixture(&root, agent)?;
            let admission = &composer["manager_admission"];
            let nonce = field(admission, "nonce");
            let binding = &admission["binding"];
            let mut proof = super::super::codex_proof::Ledger::open(&dir, binding)?;
            let refusal = || io::Error::other(VoiceWithdrawn);
            assert!(
                reject_voice(
                    io::Error::other(VoiceWithdrawn.to_string()),
                    &dir,
                    &mut proof,
                    &op,
                    &composer,
                    None
                )
                .is_err()
            );
            assert!(!path(&dir, &op)?.try_exists()?);
            assert!(proof.prepare(&op, nonce, "hello", 0)?);
            assert!(reject_voice(refusal(), &dir, &mut proof, &op, &composer, None).is_err());
            let pending = voice_result(&op, &composer);
            fence_for(
                &dir,
                &op,
                "ep/manager",
                "fixture",
                field(binding, "native_session_id"),
                agent,
            )?;
            for key in [
                "state",
                "operation_id",
                "native_session_id",
                "native_turn_id",
            ] {
                let mut changed = pending.clone();
                changed[key] = json!("submitted");
                save(&dir, &op, &hash("hello"), &changed)?;
                assert!(
                    reject_voice(refusal(), &dir, &mut proof, &op, &composer, Some(&pending))
                        .is_err()
                );
                assert_eq!(runtime::read_json(&path(&dir, &op)?)?["receipt"], changed);
            }
            save(&dir, &op, &hash("hello"), &pending)?;
            let mut changed = composer.clone();
            changed["origin"]["voice"]["generation"] = json!(2);
            assert!(
                reject_voice(refusal(), &dir, &mut proof, &op, &changed, Some(&pending)).is_err()
            );
            if agent == "claude" {
                proof.claude_guard(
                    "swarm-manager-input-fixture",
                    "/manager-prompt",
                    &json!({"text":super::super::codex_proof::claude::envelope(nonce,"hello")?}),
                )?;
                assert!(
                    reject_voice(refusal(), &dir, &mut proof, &op, &composer, Some(&pending))
                        .is_err()
                );
            } else {
                let result =
                    reject_voice(refusal(), &dir, &mut proof, &op, &composer, Some(&pending))?;
                assert_eq!(result["state"], "rejected");
                assert!(proof.prepare(&op, nonce, "hello", 0).is_err());
                assert!(proof.prepare(&operation()?, nonce, "hello", 0).is_err());
            }
            std::fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn selected_refusal_is_permanent_and_only_precedes_native_admission() -> io::Result<()> {
        for agent in ["codex", "claude"] {
            let root = crate::test_temp::root().join(runtime::random_id()?);
            let dir = root.join("dispatcher");
            runtime::private_dir(&root)?;
            runtime::private_dir(&dir)?;
            runtime::private_dir(&dir.join("semantic"))?;
            let session = "ep/dispatcher";
            let instance = provider_instance(agent, "token");
            let binding = json!({"session":session,"session_instance":instance,"provider":agent});
            let mut ledger = super::super::codex_proof::Ledger::open(&dir, &binding)?;
            let nonce = "a".repeat(64);
            let composer = json!({"session":session,"session_instance":instance,"text":"reply",
                "manager_admission":{"binding":binding,"nonce":nonce,"expected_external_input":0},
                "origin":{"request_id":"original","revision":"revision","decision":{"option":1}}});
            let refuse = |op: &str| reject_selected(&root, &dir, op, session, &instance, &composer);
            let op = operation()?;
            let receipt = refuse(&op)?;
            let saved = std::fs::read(operation_path(&root, &op))?;
            assert_eq!(refuse(&op)?, receipt);
            assert_eq!(
                unadmitted_rejection(&root, &op, session)?,
                Some(receipt.clone())
            );
            assert!(exact_selected_rejection(&op, &composer, &receipt)?);
            assert!(!exact_choice_rejection(&op, &composer, &receipt)?);
            assert!(!exact_selected_rejection(
                &operation()?,
                &composer,
                &receipt
            )?);
            for (field, value) in [
                ("state", "outcome_unknown"),
                ("session", "other"),
                ("session_instance", "other"),
                ("composer_hash", "other"),
                ("native_input_id", "possible"),
                ("native_turn_id", "possible"),
                ("rejection_code", STALE_CHOICE),
            ] {
                let mut uncertain = receipt.clone();
                uncertain[field] = json!(value);
                assert!(
                    !exact_selected_rejection(&op, &composer, &uncertain)?,
                    "{field}"
                );
            }
            let mut changed = composer.clone();
            changed["origin"]["decision"]["option"] = json!(2);
            assert!(!exact_selected_rejection(&op, &changed, &receipt)?);
            assert!(reject_selected(&root, &dir, &op, session, &instance, &changed).is_err());
            assert!(reject_choice(&root, &dir, &op, session, &instance, &composer).is_err());
            assert!(bind(&root, &op, session, &instance, "reply").is_err());
            assert!(manager_dispatch(&dir, &op, &composer, false).is_err());
            assert_eq!(std::fs::read(operation_path(&root, &op))?, saved);

            let bound = operation()?;
            bind(&root, &bound, session, &instance, "reply")?;
            let dispatched = operation()?;
            runtime::write_json(
                &manager_dispatch_path(&dir, &dispatched)?,
                &json!({"state":"dispatching"}),
            )?;
            let submitted = operation()?;
            save(
                &dir,
                &submitted,
                &hash("reply"),
                &json!({"state":"submitted"}),
            )?;
            let fenced = operation()?;
            runtime::write_json(&dir.join("semantic/pending.json"), &json!(fenced))?;
            let prepared = operation()?;
            ledger.prepare(&prepared, &"b".repeat(64), "reply", 0)?;
            for possible in [bound, dispatched, submitted, fenced, prepared] {
                assert!(refuse(&possible).is_err());
                assert!(unadmitted_rejection(&root, &possible, session)?.is_none());
            }
            ledger.prepare(&operation()?, &nonce, "reply", 0)?;
            assert!(refuse(&operation()?).is_err());
            std::fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn dispatcher_draft_receipt_cannot_overwrite_a_possible_native_effect() {
        let root = crate::test_temp::root().join(format!(
            "dispatcher-dispatch-{}",
            runtime::random_id().unwrap()
        ));
        let dir = root.join("dispatcher");
        runtime::private_dir(&root).unwrap();
        runtime::private_dir(&dir).unwrap();
        let held = operation().unwrap();
        let dispatched = operation().unwrap();
        let session = "ep/dispatcher";
        let instance = "instance";
        let composer = json!({"session":session,"session_instance":instance,"text":"message",
            "origin":{"request_id":"source"}});
        for op in [&held, &dispatched] {
            bind(&root, op, session, instance, "message").unwrap();
        }
        assert!(manager_dispatch(&dir, &held, &composer, true).unwrap());
        assert!(manager_dispatch(&dir, &held, &composer, false).unwrap());
        let mut altered = composer.clone();
        altered["origin"]["request_id"] = json!("other");
        assert!(manager_dispatch(&dir, &held, &altered, true).is_err());
        assert_eq!(
            manager_draft_rejection(&dir, &root, &held, session, instance)
                .unwrap()
                .unwrap()["rejection_code"],
            crate::shim::manager_terminal::CODE
        );

        assert!(!manager_dispatch(&dir, &dispatched, &composer, false).unwrap());
        assert!(manager_dispatch(&dir, &dispatched, &composer, true).is_err());
        assert!(
            manager_draft_rejection(&dir, &root, &dispatched, session, instance)
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_dispatcher_refusal_leaves_a_fresh_operation_available() {
        let root = crate::test_temp::root().join(format!(
            "dispatcher-refusal-{}",
            runtime::random_id().unwrap()
        ));
        let operation = operation().unwrap();
        let session = "ep/dispatcher";
        let mut body = json!({"session":session,"session_instance":"stale","text":"note"});
        let error = reject_unadmitted(&root, &operation, session, "current", &body).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(
            unadmitted_rejection(&root, &operation, session)
                .unwrap()
                .is_none()
        );

        body["session_instance"] = json!("current");
        reject_unadmitted(&root, &operation, session, "current", &body).unwrap();
        reject_unadmitted(&root, &operation, session, "replacement", &body).unwrap();
        assert_eq!(
            unadmitted_rejection(&root, &operation, session)
                .unwrap()
                .unwrap()["session_instance"],
            "current"
        );
        body["text"] = json!("different");
        assert!(reject_unadmitted(&root, &operation, session, "replacement", &body).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn submitted_claude_team_turn_allows_followup_only_with_matching_dispatch() {
        let root = crate::test_temp::root().join(runtime::random_id().unwrap());
        let dir = root.join("dispatcher");
        runtime::private_dir(&root).unwrap();
        runtime::private_dir(&dir).unwrap();
        let session = "ep/dispatcher";
        let instance = provider_instance("claude", "token");
        let thread = "01997f00-face-7000-8000-00000000cde0";
        let op = operation().unwrap();
        let origin = json!({"kind":"team_participant","guild_id":"1","channel_id":"2",
            "message_id":"3","actor_id":"4","requester_id":"4","request_id":"request",
            "installation_id":"install","discussion_id":"discussion","revision":"rev"});
        let composer =
            json!({"session":session,"session_instance":instance,"text":"first","origin":origin});
        let mut receipt = json!({"operation_id":op,"session":session,"session_instance":instance,
            "native_session_id":thread,"agent":"claude","native_generation":"a".repeat(32),
            "state":"submitted","origin":origin});
        bind(&root, &op, session, &instance, "first").unwrap();
        fence_for(&dir, &op, session, "token", thread, "claude").unwrap();
        save(&dir, &op, &hash("first"), &receipt).unwrap();
        let resolved = || require_resolved(&dir, session, "token", thread, "claude");
        assert!(resolved().is_err());
        assert!(!manager_dispatch(&dir, &op, &composer, false).unwrap());
        resolved().unwrap();
        receipt["origin"]["message_id"] = json!("5");
        save(&dir, &op, &hash("first"), &receipt).unwrap();
        assert!(resolved().is_err());
        receipt["origin"]["kind"] = json!("external");
        assert!(crate::providers::agy_input::origin(&receipt["origin"]).is_ok());
        save(&dir, &op, &hash("first"), &receipt).unwrap();
        assert!(resolved().is_err());
        receipt["origin"] = origin;
        save(&dir, &op, &hash("first"), &receipt).unwrap();
        let path = manager_dispatch_path(&dir, &op).unwrap();
        let mut dispatch = runtime::read_json(&path).unwrap();
        dispatch
            .as_object_mut()
            .unwrap()
            .shift_remove("origin_hash");
        runtime::write_json(&path, &dispatch).unwrap();
        resolved().unwrap();
        receipt["state"] = json!("outcome_unknown");
        save(&dir, &op, &hash("first"), &receipt).unwrap();
        assert!(resolved().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accepted_receipt_requires_all_authority_fields_and_native_turn() {
        let thread = "01997f00-face-7000-8000-00000000cde0";
        let mut record = json!({"intent":hash("message"),"receipt":{
            "operation_id":"fixture","session":"ep/s","session_instance":instance("token"),
            "native_session_id":thread,"agent":"codex","state":"native_accepted","native_turn_id":"turn",
        }});
        assert!(valid(&record, "fixture", "ep/s", "token", thread, "codex"));
        assert!(!valid(
            &record, "fixture", "ep/other", "token", thread, "codex"
        ));
        assert!(!valid(
            &record,
            "fixture",
            "ep/s",
            "other-token",
            thread,
            "codex"
        ));
        record["receipt"]["native_turn_id"] = Value::Null;
        assert!(!valid(&record, "fixture", "ep/s", "token", thread, "codex"));
        record["receipt"]["state"] = json!("outcome_unknown");
        assert!(valid(&record, "fixture", "ep/s", "token", thread, "codex"));
        record["intent"] = json!("z".repeat(64));
        assert!(!valid(&record, "fixture", "ep/s", "token", thread, "codex"));
    }
}
