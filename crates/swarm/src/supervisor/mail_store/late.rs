//! Late grants and text notes share a transaction without using legacy mail indexes.
use super::*;
use crate::ipc::{field, spawn::now_ms};

const GRANTS: &[u8] = b"late-grants-v1";
const NOTES: &[u8] = b"late-notes-v1";
const PENDING: &[u8] = b"late-pending-v1";
const QUEUE_LIMIT: i64 = 128;
const GRANT_LIMIT: usize = 4096;
pub(crate) const RETENTION: u64 = 7 * 24 * 60 * 60 * 1_000;
pub(crate) const OFFER_LIFETIME: u64 = 10 * 60 * 1_000;

pub(crate) fn is_attempt(id: &str) -> bool {
    id.strip_prefix("late-v1-").is_some_and(|suffix| {
        suffix.len() == 64
            && suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn row<'tx>(tx: &impl TxApi<'tx>, bucket: &[u8], key: &[u8]) -> io::Result<Value> {
    tx.bucket(bucket)
        .and_then(|b| b.get(key).map(serde_json::from_slice))
        .transpose()
        .map(|row| row.unwrap_or(Value::Null))
        .map_err(io_error)
}

fn rows<'tx>(tx: &impl TxApi<'tx>, bucket: &[u8]) -> io::Result<Vec<Value>> {
    let Some(bucket) = tx.bucket(bucket) else {
        return Ok(Vec::new());
    };
    let mut cursor = bucket.cursor();
    let mut item = cursor.first();
    let mut values = Vec::new();
    while let Some((_, bytes)) = item {
        values.push(serde_json::from_slice(bytes.ok_or_else(absent)?)?);
        item = cursor.next();
    }
    Ok(values)
}

fn update<T>(
    root: &Path,
    action: impl FnOnce(&mut bbolt_rs::TxRwRef<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let mut db = Bolt::open(open_path(root, true)?).map_err(io_error)?;
    let mut action = Some(action);
    let mut result = None;
    db.update(|mut tx| {
        for name in [b"notes".as_slice(), b"pending", GRANTS, NOTES, PENDING] {
            tx.create_bucket_if_not_exists(name)?;
        }
        result = Some(action.take().expect("one Bolt transaction")(&mut tx)?);
        Ok(())
    })
    .map_err(|error| match error {
        bbolt_rs::Error::IO(error) => error,
        error => io_error(error),
    })?;
    Ok(result.expect("committed Bolt transaction"))
}

fn read<T>(
    root: &Path,
    empty: T,
    action: impl FnOnce(&bbolt_rs::TxRef<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let path = match open_path(root, false) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(empty),
        Err(error) => return Err(error),
    };
    let db = Bolt::open_ro(path).map_err(io_error)?;
    let mut action = Some(action);
    let mut result = None;
    db.view(|tx| {
        result = Some(action.take().expect("one Bolt view")(&tx));
        Ok(())
    })
    .map_err(io_error)?;
    result.expect("completed Bolt view")
}

fn put<'tx>(
    tx: &mut impl TxRwRefApi<'tx>,
    bucket: &[u8],
    key: &[u8],
    value: &Value,
) -> io::Result<()> {
    tx.bucket_mut(bucket)
        .ok_or_else(absent)?
        .put(key, serde_json::to_vec(value)?)
        .map_err(io_error)
}

fn remove<'tx>(tx: &mut impl TxRwRefApi<'tx>, bucket: &[u8], key: &[u8]) -> io::Result<()> {
    tx.bucket_mut(bucket)
        .ok_or_else(absent)?
        .delete(key)
        .map_err(io_error)
}

fn active(grant: &Value) -> bool {
    grant["state"] == "accepted"
}

fn outstanding(grant: &Value, now: u64) -> bool {
    active(grant)
        || matches!(field(grant, "state"), "offered" | "pending confirmation")
            && expires(grant) > now
}

fn expires(grant: &Value) -> u64 {
    grant["expires"].as_u64().unwrap_or(0)
}

pub(crate) fn grant(root: &Path, attempt: &str) -> io::Result<Value> {
    read(root, Value::Null, |tx| row(tx, GRANTS, attempt.as_bytes()))
}

pub(crate) fn grants(root: &Path) -> io::Result<Vec<Value>> {
    read(root, Vec::new(), |tx| rows(tx, GRANTS))
}

pub(crate) fn offer(root: &Path, proposed: &Value) -> io::Result<Value> {
    let attempt = field(proposed, "attempt");
    if !is_attempt(attempt) {
        return Err(io_error("invalid late mailbox attempt"));
    }
    update(root, |tx| {
        let prior = row(tx, GRANTS, attempt.as_bytes())?;
        if !prior.is_null() {
            if prior["anchor"] != proposed["anchor"] || prior["worker"] != proposed["worker"] {
                return Err(io_error("late offer coordinates conflict"));
            }
            return Ok(prior);
        }
        let now = now_ms();
        prune(tx, now)?;
        let grants = rows(tx, GRANTS)?;
        if grants.iter().any(|grant| {
            grant["worker"]["session"] == proposed["worker"]["session"] && outstanding(grant, now)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "worker already has a mailbox attempt",
            ));
        }
        if grants.len() >= GRANT_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "late mailbox attempt capacity reached",
            ));
        }
        let mut grant = proposed.clone();
        grant["state"] = json!("offered");
        grant["expires"] = json!(now + OFFER_LIFETIME);
        put(tx, GRANTS, attempt.as_bytes(), &grant)?;
        Ok(grant)
    })
}

pub(crate) fn transition(root: &Path, expected: &Value, next: &str) -> io::Result<Value> {
    change(root, expected, next, None)
}

pub(crate) fn revoke(root: &Path, expected: &Value, operation: &Value) -> io::Result<Value> {
    change(root, expected, "revoked", Some(operation))
}

fn change(
    root: &Path,
    expected: &Value,
    next: &str,
    operation: Option<&Value>,
) -> io::Result<Value> {
    let attempt = field(expected, "attempt");
    update(root, |tx| {
        let mut grant = row(tx, GRANTS, attempt.as_bytes())?;
        if grant != *expected || !outstanding(&grant, now_ms()) && next != "expired" {
            return Ok(grant);
        }
        let previous = field(&grant, "state");
        if !match next {
            "accepted" => previous == "pending confirmation",
            "expired" => {
                matches!(previous, "offered" | "pending confirmation")
                    && expires(&grant) <= now_ms()
            }
            "withdrawn" | "revoked" => {
                matches!(previous, "offered" | "pending confirmation" | "accepted")
            }
            _ => false,
        } {
            return Ok(grant);
        }
        grant["state"] = json!(next);
        if let Some(operation) = operation {
            grant["revocation"] = operation.clone();
        }
        if next != "accepted" {
            grant["terminal_at"] = json!(now_ms());
            retire_notes(tx, attempt)?;
        }
        put(tx, GRANTS, attempt.as_bytes(), &grant)?;
        Ok(grant)
    })
}

fn prune<'tx>(tx: &mut impl TxRwRefApi<'tx>, now: u64) -> io::Result<()> {
    let old = |timestamp: &Value| {
        timestamp
            .as_u64()
            .is_some_and(|time| now.saturating_sub(time) >= RETENTION)
    };
    let notes = rows(tx, NOTES)?;
    let held: std::collections::HashSet<_> = notes
        .iter()
        .filter(|note| !note["WakeOperation"].is_null())
        .map(|note| field(note, "Attempt"))
        .collect();
    for grant in rows(tx, GRANTS)? {
        if old(&grant["terminal_at"]) && !held.contains(field(&grant, "attempt")) {
            remove(tx, GRANTS, field(&grant, "attempt").as_bytes())?;
        }
    }
    for mut note in notes {
        if note["WakeOperation"].is_null() && old(&note["TerminalAt"]) {
            remove(tx, NOTES, &key(&note, field(&note, "ID"))?)?;
        } else {
            let note_key = key(&note, field(&note, "ID"))?;
            retire_unanswered(tx, &note_key, &mut note, now)?;
        }
    }
    Ok(())
}

fn retire_unanswered<'tx>(
    tx: &mut impl TxRwRefApi<'tx>,
    note_key: &[u8],
    note: &mut Value,
    now: u64,
) -> io::Result<()> {
    if note["Kind"] == "needs-input"
        && note["State"] == "admitted"
        && note["AdmittedAt"]
            .as_u64()
            .is_some_and(|at| now.saturating_sub(at) >= RETENTION)
    {
        note["State"] = json!("superseded");
        note["TerminalAt"] = json!(now);
        put(tx, NOTES, note_key, note)?;
    }
    Ok(())
}

fn retire_notes<'tx>(tx: &mut impl TxRwRefApi<'tx>, attempt: &str) -> io::Result<()> {
    for mut note in rows(tx, NOTES)? {
        if note["Attempt"] != attempt {
            continue;
        }
        if note["State"] == "queued" || note["State"] == "admitted" && note["Kind"] == "needs-input"
        {
            if note["State"] == "queued" {
                remove(tx, PENDING, &order(&note)?)?;
            }
            note["State"] = json!("superseded");
            note["TerminalAt"] = json!(now_ms());
            put(tx, NOTES, &key(&note, field(&note, "ID"))?, &note)?;
        }
    }
    Ok(())
}

pub(crate) fn receipt(grant: &Value) -> Value {
    let mut receipt = json!({"attempt":grant["attempt"],"discussion":grant["binding"]["Discussion"],
        "state":grant["state"],"rights":"text notes and answers","expires":grant["expires"]});
    if matches!(field(grant, "state"), "offered" | "pending confirmation")
        && expires(grant) <= now_ms()
    {
        receipt["state"] = json!("expired");
    }
    receipt
}

pub(in crate::supervisor) fn worker(
    root: &Path,
    worker: &Value,
    input: &Value,
    caller: u32,
) -> io::Result<Value> {
    use crate::supervisor::late_mail_peer::{snapshot, verify};
    worker_request(root, worker, input, || {
        verify(worker, Some(caller))?;
        Ok(serde_json::to_value(snapshot(caller)?)?)
    })
}

fn worker_request(
    root: &Path,
    worker: &Value,
    input: &Value,
    prove: impl FnOnce() -> io::Result<Value>,
) -> io::Result<Value> {
    let action = field(input, "action");
    if action == "pending" {
        prove()?;
        return Ok(json!({"offers":grants(root)?.into_iter().filter(|grant| {
            grant["worker"] == *worker && matches!(field(grant, "state"), "offered" | "pending confirmation")
                && expires(grant) > now_ms()
        }).map(|grant| receipt(&grant)).collect::<Vec<_>>()}));
    }
    let attempt = field(input, "attempt");
    if !is_attempt(attempt) {
        return Err(io_error("invalid late mailbox attempt"));
    }
    update(root, |tx| {
        let caller = prove()?;
        let mut grant = row(tx, GRANTS, attempt.as_bytes())?;
        if grant["worker"] != *worker {
            return Err(io_error("unknown late mailbox attempt for this worker"));
        }
        if action == "accept" {
            if input["discussion"] != grant["binding"]["Discussion"] {
                return Err(io_error("late mailbox discussion does not match"));
            }
            if grant["state"] == "offered" && expires(&grant) > now_ms() {
                grant["state"] = json!("pending confirmation");
                grant["caller"] = caller;
                put(tx, GRANTS, attempt.as_bytes(), &grant)?;
            }
            return Ok(receipt(&grant));
        }
        let binding = &grant["binding"];
        let id = field(input, "id");
        let note_key = key(binding, id)?;
        let mut note = row(tx, NOTES, &note_key)?;
        retire_unanswered(tx, &note_key, &mut note, now_ms())?;
        if action == "receipt" && !note.is_null() && (active(&grant) || note["AdmittedAt"].is_u64())
        {
            return Ok(json!({"id":id,"attempt":attempt,"state":note["State"]}));
        }
        if !active(&grant) {
            return Err(io_error("late mailbox attempt is not accepted"));
        }
        if action == "reply" && !note.is_null() {
            return Ok(match field(&note, "State") {
                "answered" => {
                    json!({"id":id,"attempt":attempt,"state":"available","text":note["Answer"]})
                }
                "superseded" => json!({"id":id,"attempt":attempt,"state":"superseded"}),
                _ => json!({"id":id,"attempt":attempt,"state":"pending"}),
            });
        }
        let kind = field(input, "kind");
        let text = field(input, "text");
        if action != "message"
            || !crate::teammate::valid_text(text)
            || !crate::teammate::valid_kind(kind)
        {
            return Err(io_error("invalid late worker note request"));
        }
        if !note.is_null() {
            if note["Text"] != text || note["Kind"] != kind {
                return Err(io_error("late worker note ID has different content"));
            }
            return Ok(json!({"id":id,"attempt":attempt,"state":note["State"]}));
        }
        if !crate::providers::codex_receipt::timely(id) {
            return Err(io_error("expired new late worker note"));
        }
        let sequence = {
            let mut pending = tx.bucket_mut(PENDING).ok_or_else(absent)?;
            if pending.stats().key_n() >= QUEUE_LIMIT {
                return Err(io_error("late mailbox backlog full"));
            }
            pending.next_sequence().map_err(io_error)?
        };
        if tx.bucket(NOTES).ok_or_else(absent)?.stats().key_n() >= 16_384 {
            prune(tx, now_ms())?;
            if tx.bucket(NOTES).ok_or_else(absent)?.stats().key_n() >= 16_384 {
                return Err(io_error("late mailbox receipt capacity reached"));
            }
        }
        let mut note = binding.clone();
        for (name, value) in [
            ("ID", json!(id)),
            ("Sequence", json!(sequence)),
            ("Kind", json!(kind)),
            ("Text", json!(text)),
            ("State", json!("queued")),
        ] {
            note[name] = value;
        }
        put(tx, NOTES, &note_key, &note)?;
        tx.bucket_mut(PENDING)
            .ok_or_else(absent)?
            .put(order(&note)?, &note_key)
            .map_err(io_error)?;
        Ok(json!({"id":id,"attempt":attempt,"state":"queued"}))
    })
}

pub(crate) fn pending(root: &Path, discussion: &str) -> io::Result<Vec<Value>> {
    read(root, Vec::new(), |tx| {
        let Some(bucket) = tx.bucket(PENDING) else {
            return Ok(Vec::new());
        };
        let prefix = format!("{discussion}\0");
        let mut cursor = bucket.cursor();
        let mut item = cursor.seek(&prefix);
        let mut notes = Vec::new();
        while let Some((key, note_key)) = item {
            if !key.starts_with(prefix.as_bytes()) {
                break;
            }
            let note = row(tx, NOTES, note_key.ok_or_else(absent)?)?;
            let grant = row(tx, GRANTS, field(&note, "Attempt").as_bytes())?;
            if active(&grant) {
                notes.push(note);
            }
            item = cursor.next();
        }
        Ok(notes)
    })
}

pub(crate) fn queued(root: &Path, binding: &Value, id: &str) -> io::Result<Value> {
    read(root, Value::Null, |tx| {
        let note = row(tx, NOTES, &key(binding, id)?)?;
        let grant = row(tx, GRANTS, field(binding, "Attempt").as_bytes())?;
        if !active(&grant) || grant["binding"] != *binding || note["State"] != "queued" {
            return Err(io_error("late note is outside its accepted grant"));
        }
        Ok(note)
    })
}

pub(crate) fn hold(root: &Path, binding: &Value, id: &str, operation: &str) -> io::Result<()> {
    update(root, |tx| {
        let key = key(binding, id)?;
        let mut note = row(tx, NOTES, &key)?;
        let grant = row(tx, GRANTS, field(binding, "Attempt").as_bytes())?;
        if !active(&grant)
            || grant["binding"] != *binding
            || note["State"] != "queued"
            || !note["WakeOperation"].is_null() && note["WakeOperation"] != operation
        {
            return Err(io_error("late note changed before native preparation"));
        }
        note["WakeOperation"] = json!(operation);
        put(tx, NOTES, &key, &note)
    })
}

pub(crate) fn reject(root: &Path, binding: &Value, id: &str, operation: &str) -> io::Result<()> {
    update(root, |tx| {
        let key = key(binding, id)?;
        let mut note = row(tx, NOTES, &key)?;
        if note.is_null()
            || !note["Admission"].is_null()
            || !note["WakeOperation"].is_null() && note["WakeOperation"] != operation
        {
            return Err(io_error("late note changed before native refusal"));
        }
        remove(tx, PENDING, &order(&note)?)?;
        note["State"] = json!("superseded");
        note["WakeOperation"] = Value::Null;
        if note["TerminalAt"].is_null() {
            note["TerminalAt"] = json!(now_ms());
        }
        put(tx, NOTES, &key, &note)
    })
}

pub(crate) fn admitted(
    root: &Path,
    binding: &Value,
    id: &str,
    admission: &Value,
) -> io::Result<()> {
    update(root, |tx| {
        let note_key = key(binding, id)?;
        let mut note = row(tx, NOTES, &note_key)?;
        if note["Admission"] == *admission {
            return Ok(());
        }
        if note.is_null() || !note["Admission"].is_null() {
            return Err(io_error("late note has a different native admission"));
        }
        remove(tx, PENDING, &order(&note)?)?;
        let grant = row(tx, GRANTS, field(binding, "Attempt").as_bytes())?;
        note["Admission"] = admission.clone();
        note["WakeOperation"] = Value::Null;
        note["AdmittedAt"] = json!(now_ms());
        note["State"] = json!(if active(&grant) {
            "admitted"
        } else {
            "superseded"
        });
        if !active(&grant) || note["Kind"] != "needs-input" {
            note["TerminalAt"] = json!(now_ms());
        }
        put(tx, NOTES, &note_key, &note)
    })
}

pub(crate) fn manager_note(
    root: &Path,
    binding: &Value,
    id: &str,
    answer: Option<&str>,
) -> io::Result<Value> {
    update(root, |tx| {
        let note_key = key(binding, id)?;
        let mut note = row(tx, NOTES, &note_key)?;
        let grant = row(tx, GRANTS, field(binding, "Attempt").as_bytes())?;
        retire_unanswered(tx, &note_key, &mut note, now_ms())?;
        if !note["Admission"].is_object() || grant["binding"] != *binding {
            return Err(io_error("late note has no exact native admission"));
        }
        if let Some(answer) = answer {
            if !active(&grant)
                || note["Kind"] != "needs-input"
                || !matches!(field(&note, "State"), "admitted" | "answered")
                || !crate::teammate::valid_text(answer)
                || !note["Answer"].is_null() && note["Answer"] != answer
            {
                return Err(io_error("late worker answer is unavailable or conflicts"));
            }
            note["Answer"] = json!(answer);
            note["State"] = json!("answered");
            note["TerminalAt"] = json!(now_ms());
            put(tx, NOTES, &note_key, &note)?;
        }
        Ok(
            json!({"id":id,"attempt":binding["Attempt"],"kind":note["Kind"],"state":note["State"],
            "session":note["Session"],"session_instance":note["Instance"],"text":note["Text"]}),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposed(mark: char) -> Value {
        let attempt = format!("late-v1-{}", mark.to_string().repeat(64));
        json!({"attempt":attempt,"worker":{"session":"ep/worker","incarnation":"worker-birth"},
            "installation":"installed","anchor":{"source":"source-1"},
            "binding":{"Discussion":"discussion","Parent":"manager","Session":"ep/worker","Instance":"worker-birth",
            "Attempt":attempt,"Agent":"agy","Project":"/test","ParentInputHash":"parent"}})
    }

    fn worker(root: &Path, grant: &Value, input: &Value) -> io::Result<Value> {
        worker_request(root, &grant["worker"], input, || Ok(json!({"proved":true})))
    }

    fn accept(root: &Path, offered: &Value) -> Value {
        let attempt = field(offered, "attempt");
        let request = json!({"action":"accept","attempt":attempt,"discussion":"discussion"});
        assert_eq!(
            worker(root, offered, &request).unwrap()["state"],
            "pending confirmation"
        );
        assert_eq!(
            worker(root, offered, &request).unwrap()["state"],
            "pending confirmation"
        );
        let pending = grant(root, attempt).unwrap();
        assert_eq!(pending["caller"], json!({"proved":true}));
        assert_eq!(transition(root, offered, "accepted").unwrap(), pending);
        transition(root, &pending, "accepted").unwrap()
    }

    #[test]
    fn pruning_preserves_only_grants_with_outstanding_wakes_after_retention() -> io::Result<()> {
        let root = crate::test_temp::root().join(format!(
            "late-prune-{}",
            crate::supervisor::runtime::random_id()?
        ));
        crate::supervisor::runtime::private_dir(&root)?;
        let a = proposed('a');
        let b = proposed('b');
        update(&root, |tx| {
            for grant in [&a, &b] {
                let mut retired = grant.clone();
                retired["terminal_at"] = json!(1);
                put(tx, GRANTS, field(grant, "attempt").as_bytes(), &retired)?;
            }
            let note = json!({"Attempt":a["attempt"],"WakeOperation":"held", "ID":"note",
                "Discussion":"discussion", "Session":"ep/worker", "Instance":"worker-birth"});
            put(tx, NOTES, &key(&note, "note")?, &note)?;
            prune(tx, RETENTION + 1)
        })?;
        assert!(!grant(&root, field(&a, "attempt"))?.is_null());
        assert!(grant(&root, field(&b, "attempt"))?.is_null());
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn consent_is_exact_and_revocation_retires_only_the_named_attempt() {
        let dir = crate::test_temp::root().join(format!(
            "late-consent-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&dir).unwrap();
        let root = dir.as_path();
        let proposed = proposed('a');
        let offered = offer(root, &proposed).unwrap();
        assert_eq!(offer(root, &proposed).unwrap(), offered);
        assert!(offer(root, &super::tests::proposed('b')).is_err());
        let attempt = field(&offered, "attempt");
        let id = crate::providers::codex_receipt::operation().unwrap();
        let question = json!({"action":"message","attempt":attempt,"id":id,"kind":"needs-input","text":"Which path?"});
        assert!(worker(root, &offered, &question).is_err());
        assert!(
            worker(
                root,
                &offered,
                &json!({"action":"accept","attempt":attempt,"discussion":"wrong"})
            )
            .is_err()
        );
        let accepted = accept(root, &offered);
        assert_eq!(
            worker(root, &accepted, &question).unwrap()["state"],
            "queued"
        );
        assert_eq!(
            worker(root, &accepted, &question).unwrap()["state"],
            "queued"
        );
        let binding = &accepted["binding"];
        assert!(manager_note(root, binding, &id, None).is_err());
        hold(root, binding, &id, "exact-operation").unwrap();
        let revoked = transition(root, &accepted, "revoked").unwrap();
        assert_eq!(revoked["state"], "revoked");
        assert!(pending(root, "discussion").unwrap().is_empty());
        assert!(worker(root, &accepted, &question).is_err());
        assert_eq!(offer(root, &proposed).unwrap(), revoked);
        admitted(
            root,
            binding,
            &id,
            &json!({"operation":"exact-operation","turn":"admitted-before-cutoff"}),
        )
        .unwrap();
        assert!(manager_note(root, binding, &id, None).is_ok());
        assert!(manager_note(root, binding, &id, Some("No late answer")).is_err());
        let replacement = offer(root, &super::tests::proposed('b')).unwrap();
        assert_eq!(replacement["state"], "offered");
        assert_eq!(
            worker(
                root,
                &accepted,
                &json!({"action":"accept","attempt":attempt,"discussion":"discussion"})
            )
            .unwrap()["state"],
            "revoked"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn competing_offers_and_worker_ipc_observe_one_revocation_cutoff() {
        use std::sync::Barrier;
        let root = crate::test_temp::root().join(format!(
            "late-race-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let start = Barrier::new(2);
        let offered = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                offer(&root, &proposed('e'))
            });
            start.wait();
            let second = offer(&root, &proposed('f'));
            let first = first.join().unwrap();
            match (first, second) {
                (Ok(granted), Err(error)) | (Err(error), Ok(granted)) => {
                    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
                    granted
                }
                other => panic!("expected exactly one outstanding offer: {other:?}"),
            }
        });
        let request =
            json!({"action":"accept","attempt":offered["attempt"],"discussion":"discussion"});
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                worker(&root, &offered, &request)
            });
            start.wait();
            let second = worker(&root, &offered, &request).unwrap();
            assert_eq!(first.join().unwrap().unwrap(), second);
        });
        let staged = grant(&root, field(&offered, "attempt")).unwrap();
        let active = transition(&root, &staged, "accepted").unwrap();
        let id = crate::providers::codex_receipt::operation().unwrap();
        let message =
            json!({"action":"message","attempt":active["attempt"],"id":id,"text":"racing cutoff"});
        std::thread::scope(|scope| {
            let note = scope.spawn(|| {
                start.wait();
                worker(&root, &active, &message)
            });
            start.wait();
            assert_eq!(
                revoke(&root, &active, &json!({"operation":"exact-revoke"})).unwrap()["state"],
                "revoked"
            );
            if let Ok(receipt) = note.join().unwrap() {
                assert_eq!(receipt["state"], "queued");
            }
        });
        assert!(pending(&root, "discussion").unwrap().is_empty());
        assert!(worker(&root, &active, &message).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "requires the pinned Go worker mailbox oracle"]
    fn old_go_reader_sees_an_empty_legacy_queue_after_a_late_first_write() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let oracle = std::env::var_os("SWARM_GO_WORKER_MAIL_FIXTURE").unwrap();
        let root = crate::test_temp::root().join(format!(
            "late-go-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let accepted = accept(&root, &offer(&root, &proposed('d')).unwrap());
        let id = crate::providers::codex_receipt::operation().unwrap();
        worker(
            &root,
            &accepted,
            &json!({"action":"message","attempt":accepted["attempt"],"id":id,"text":"late-only"}),
        )
        .unwrap();
        let mut peer = Command::new(oracle)
            .args(["pending"])
            .arg(&root)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            peer.stdin.take().unwrap(),
            "{}",
            json!({"Binding":{"Discussion":"discussion"}})
        )
        .unwrap();
        let output = peer.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let legacy: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(legacy.is_null() || legacy.as_array().is_some_and(Vec::is_empty));
        assert_eq!(pending(&root, "discussion").unwrap()[0]["ID"], id);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_admission_frees_queue_capacity_without_manager_reads() {
        let dir = crate::test_temp::root().join(format!(
            "late-queue-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&dir).unwrap();
        let root = dir.as_path();
        let accepted = accept(root, &offer(root, &proposed('c')).unwrap());
        let binding = &accepted["binding"];
        for sequence in 0..QUEUE_LIMIT + 5 {
            let id = crate::providers::codex_receipt::operation().unwrap();
            let note = json!({"action":"message","attempt":accepted["attempt"],"id":id,"text":"done","kind":"complete"});
            worker(root, &accepted, &note).unwrap();
            let exact = json!({"operation":format!("operation-{sequence}"),"turn":format!("turn-{sequence}")});
            admitted(root, binding, &id, &exact).unwrap();
            admitted(root, binding, &id, &exact).unwrap();
            assert_eq!(worker(root, &accepted, &note).unwrap()["state"], "admitted");
        }
        assert!(pending(root, "discussion").unwrap().is_empty());
        assert!(
            super::super::pending(root, "discussion", 0, |_| true)
                .unwrap()
                .is_empty()
        );
        let db = Bolt::open_ro(open_path(root, false).unwrap()).unwrap();
        let read = db.begin().unwrap();
        assert!(read.bucket(b"notes").is_some());
        assert!(read.bucket(b"pending").is_some());
        assert_eq!(read.bucket(NOTES).unwrap().stats().key_n(), QUEUE_LIMIT + 5);
        drop(read);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
