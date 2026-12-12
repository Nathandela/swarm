//! Expire legacy worker receipts only in the transaction admitting a fresh note.
use super::*;
use crate::supervisor::{mail_files, runtime};
use std::collections::HashSet;

fn timestamp(value: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()
}

fn expired(root: &Path, raw: &[u8], stored: &[u8], cutoff: OffsetDateTime) -> Option<Value> {
    if raw.len() > 128 << 10 {
        return None;
    }
    let fields = crate::json_fields::object_fields(std::str::from_utf8(raw).ok()?).ok()?;
    // Unknown fields could carry holds from a newer writer.
    let known = [
        "Discussion",
        "Parent",
        "Session",
        "Instance",
        "Attempt",
        "Agent",
        "Project",
        "ParentInputHash",
        "ID",
        "Kind",
        "Text",
        "State",
        "Answer",
        "Sequence",
        "Created",
        "Settled",
    ];
    if fields.keys().any(|key| !known.contains(&key.as_str())) {
        return None;
    }
    let note: Value = serde_json::from_slice(raw).ok()?;
    let kind = note["Kind"].as_str()?;
    let answer = note["Answer"].as_str()?;
    let created = timestamp(&note["Created"])?;
    let settled = timestamp(&note["Settled"])?;
    let terminal = match note["State"].as_str()? {
        "superseded" => answer.is_empty(),
        "ingested" => kind != "needs-input" && answer.is_empty(),
        "answered" => kind == "needs-input" && crate::teammate::valid_text(answer),
        _ => false,
    };
    if !terminal
        || created <= OffsetDateTime::UNIX_EPOCH
        || created > settled
        || settled > cutoff
        || key(&note, note["ID"].as_str()?).ok()? != stored
        || note["Parent"].as_str()?.is_empty()
        || !note["Project"].is_string()
        || !note["Agent"].is_string()
        || note
            .get("ParentInputHash")
            .is_some_and(|hash| !hash.is_string())
        || !crate::teammate::valid_text(note["Text"].as_str()?)
        || !crate::teammate::valid_kind(kind)
        || late::is_attempt(note["Attempt"].as_str()?)
    {
        return None;
    }
    // Enrolled reply recovery uses the absence of a note as negative evidence.
    let local = note["Session"].as_str()?.rsplit('/').next()?;
    if runtime::valid_id(local) {
        let dir = root.join("rust-v1").join(local);
        if dir.try_exists().ok()? {
            let session = runtime::read_json(&dir.join("session.json")).ok()?;
            if session["id"] != local || session["mailbox"]["structured"] == true {
                return None;
            }
        }
    }
    Some(note)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Manifest {
    files: Vec<Descriptor>,
    #[serde(default)]
    pins: std::collections::BTreeMap<String, Vec<String>>,
    settled: Value,
}

fn files_expired<'tx>(bucket: &impl BucketApi<'tx>, cutoff: OffsetDateTime) -> Option<()> {
    let data = bucket.get(b"manifest")?;
    if data.len() > 128 << 10 {
        return None;
    }
    let manifest: Manifest = serde_json::from_slice(data).ok()?;
    let settled = timestamp(&manifest.settled)?;
    if settled <= OffsetDateTime::UNIX_EPOCH
        || settled > cutoff
        || !manifest.pins.is_empty()
        || manifest.files.is_empty()
        || manifest.files.len() > mail_files::MAX_FILES
        || bucket.stats().key_n() != manifest.files.len() as i64 + 1
    {
        return None;
    }
    let mut ids = HashSet::new();
    let mut left = MAX_BYTES;
    for file in &manifest.files {
        left = left.checked_sub(file.size)?;
        if !ids.insert(&file.id)
            || file.id == "manifest"
            || !mail_files::verify_publication(file, bucket.get(&file.id)?)
        {
            return None;
        }
    }
    Some(())
}

pub(super) fn prune<'tx>(
    tx: &mut impl TxRwRefApi<'tx>,
    root: &Path,
    now: OffsetDateTime,
) -> io::Result<i64> {
    let (Some(index), Some(notes), Some(queue)) = (
        tx.bucket(b"settled"),
        tx.bucket(b"notes"),
        tx.bucket(b"pending"),
    ) else {
        return Ok(0);
    };
    let cutoff = now - time::Duration::days(7);
    let cutoff_ms = u64::try_from(cutoff.unix_timestamp_nanos() / 1_000_000).unwrap_or_default();
    let mut candidates = Vec::new();
    let files = tx.bucket(b"note-files");
    let mut blocked = None;
    for (entry, stored) in index.iter_entries() {
        let Some((stamp, suffix)) = entry.split_first_chunk::<8>() else {
            continue;
        };
        let stamp = u64::from_be_bytes(*stamp);
        if stamp > cutoff_ms {
            break;
        }
        if stamp == 0 || stored != suffix {
            continue;
        }
        let Some(raw) = notes.get(stored) else {
            continue;
        };
        let Some(note) = expired(root, raw, stored, cutoff) else {
            continue;
        };
        let Ok(order) = order(&note) else { continue };
        // Any pending reference or duplicate settlement stamp makes the evidence ambiguous.
        let held = blocked.get_or_insert_with(|| {
            let mut seen = HashSet::new();
            let mut held: HashSet<_> = queue.iter_entries().map(|(_, key)| key).collect();
            for (_, key) in index.iter_entries() {
                if !seen.insert(key) {
                    held.insert(key);
                }
            }
            held
        });
        if queue.get(&order).is_some() || held.contains(stored) {
            continue;
        }
        let mut has_files = false;
        if let Some(files) = &files {
            if files.get(stored).is_some() {
                continue;
            }
            if let Some(bucket) = files.bucket(stored) {
                if note["Kind"] != "complete" || files_expired(&bucket, cutoff).is_none() {
                    continue;
                }
                has_files = true;
            }
        }
        candidates.push((entry.to_vec(), has_files));
        if candidates.len() == 64 {
            break;
        }
    }
    // Copy the bounded batch before mutation; deleting invalidates Bolt cursors.
    let removed = candidates.len() as i64;
    for (entry, has_files) in candidates {
        let stored = &entry[8..];
        if has_files {
            tx.bucket_mut(b"note-files")
                .ok_or_else(absent)?
                .delete_bucket(stored)
                .map_err(io_error)?;
        }
        tx.bucket_mut(b"notes")
            .ok_or_else(absent)?
            .delete(stored)
            .map_err(io_error)?;
        tx.bucket_mut(b"settled")
            .ok_or_else(absent)?
            .delete(&entry)
            .map_err(io_error)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const AT: u64 = 1_600_000_000_000;

    fn time(ms: u64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).unwrap()
    }

    fn fixture() -> (PathBuf, Value) {
        let root =
            crate::test_temp::root().join(format!("mail-gc-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let binding = json!({"Discussion":"d","Parent":"manager","Session":"endpoint/worker","Instance":"worker",
            "Attempt":"one","Agent":"codex","Project":root,"ParentInputHash":"input"});
        (root, binding)
    }

    fn receipt(binding: &Value, seq: u64) -> Value {
        let mut note = binding.clone();
        let fields = json!({"ID":format!("n{seq:05}"),"Kind":"complete","Text":"Done","State":"ingested",
            "Answer":"","Sequence":seq,"Created":"2020-09-01T00:00:00Z","Settled":time(AT).format(&Rfc3339).unwrap()});
        note.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        note
    }

    fn seed<'tx>(tx: &mut impl TxRwRefApi<'tx>, note: &Value, stamp: u64) -> Vec<u8> {
        let key = key(note, note["ID"].as_str().unwrap()).unwrap();
        tx.create_bucket_if_not_exists(b"notes")
            .unwrap()
            .put(&key, serde_json::to_vec(note).unwrap())
            .unwrap();
        tx.create_bucket_if_not_exists(b"settled")
            .unwrap()
            .put([stamp.to_be_bytes().as_slice(), &key].concat(), &key)
            .unwrap();
        key
    }

    #[test]
    fn only_fresh_admission_can_reclaim_a_full_store() {
        let (root, binding) = fixture();
        {
            let mut db = Bolt::open(open_path(&root, true).unwrap()).unwrap();
            let mut tx = db.begin_rw().unwrap();
            tx.create_bucket(b"pending")
                .unwrap()
                .set_sequence(8192)
                .unwrap();
            for seq in 1..=8192 {
                seed(&mut tx, &receipt(&binding, seq), AT);
            }
            tx.commit().unwrap();
        }
        let admit = |id, text, fresh| submit(&root, &binding, id, "complete", text, fresh, &[]);
        assert_eq!(admit("n00001", "Done", false).unwrap()["Sequence"], 1);
        assert!(admit("n00001", "Different", true).is_err());
        assert!(admit("new", "Done", false).is_err());
        assert!(lookup(&root, &binding, "n00001").is_ok());
        assert_eq!(admit("new", "Done", true).unwrap()["Sequence"], 8193);
        assert!(lookup(&root, &binding, "n00064").is_err());
        assert!(lookup(&root, &binding, "n00065").is_ok());
        assert!(lookup(&root, &binding, "n08192").is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn both_clocks_must_expire_and_ambiguous_evidence_survives() {
        let (root, binding) = fixture();
        let mut db = Bolt::open(open_path(&root, true).unwrap()).unwrap();
        let mut tx = db.begin_rw().unwrap();
        tx.create_bucket(b"pending").unwrap();
        seed(&mut tx, &receipt(&binding, 1), AT - 1);
        seed(&mut tx, &receipt(&binding, 2), AT);
        seed(&mut tx, &receipt(&binding, 3), AT + 1);
        let mut note = receipt(&binding, 4);
        note["Kind"] = json!("needs-input");
        seed(&mut tx, &note, AT);
        let mut note = receipt(&binding, 5);
        note["Settled"] = json!(ZERO);
        note["State"] = json!("answered");
        note["Kind"] = json!("needs-input");
        note["Answer"] = json!("Yes");
        seed(&mut tx, &note, AT);
        let note = receipt(&binding, 6);
        let held = seed(&mut tx, &note, AT);
        tx.bucket_mut(b"pending")
            .unwrap()
            .put(order(&note).unwrap(), &held)
            .unwrap();
        let dup = seed(&mut tx, &receipt(&binding, 7), AT);
        tx.bucket_mut(b"settled")
            .unwrap()
            .put([AT.to_be_bytes().as_slice(), b"wrong"].concat(), &dup)
            .unwrap();
        let mut other = receipt(&binding, 1);
        other["Attempt"] = json!("two");
        other["WakeOperation"] = json!("held");
        let other_key = seed(&mut tx, &other, AT);
        tx.commit().unwrap();
        let now = time(AT + late::RETENTION);
        let mut tx = db.begin_rw().unwrap();
        assert_eq!(prune(&mut tx, &root, time(AT - 1)).unwrap(), 0);
        assert_eq!(
            prune(&mut tx, &root, time(AT + late::RETENTION - 1)).unwrap(),
            0
        );
        assert_eq!(prune(&mut tx, &root, now).unwrap(), 2);
        tx.rollback().unwrap();
        let mut tx = db.begin_rw().unwrap();
        assert_eq!(prune(&mut tx, &root, now).unwrap(), 2);
        tx.commit().unwrap();
        let mut tx = db.begin_rw().unwrap();
        assert_eq!(
            prune(&mut tx, &root, time(AT + late::RETENTION + 1)).unwrap(),
            1
        );
        assert!(tx.bucket(b"notes").unwrap().get(&other_key).is_some());
        tx.commit().unwrap();
        drop(db);
        for seq in 4..=7 {
            assert!(lookup(&root, &binding, &format!("n{seq:05}")).is_ok());
        }
        fs::remove_dir_all(root).unwrap();
    }

    fn capture(root: &Path, bytes: &[u8]) -> Vec<Captured> {
        let path = root.join("result.csv");
        fs::write(&path, bytes).unwrap();
        let meta = root.metadata().unwrap();
        mail_files::capture(root, (meta.dev(), meta.ino()), &[path.to_str().unwrap()]).unwrap()
    }

    #[test]
    fn file_settlement_and_every_publication_pin_block_expiry_independently() {
        let (root, binding) = fixture();
        let files = capture(&root, b"a,b\n1,2\n");
        let mut db = Bolt::open(open_path(&root, true).unwrap()).unwrap();
        let mut tx = db.begin_rw().unwrap();
        tx.create_bucket(b"pending").unwrap();
        tx.create_bucket(b"note-files").unwrap();
        let mut keys = Vec::new();
        for seq in 1..=70 {
            let note = receipt(&binding, seq);
            let key = seed(&mut tx, &note, AT);
            let mut root = tx.bucket_mut(b"note-files").unwrap();
            let mut bucket = root.create_bucket(&key).unwrap();
            bucket.put(&files[0].file.id, &files[0].data).unwrap();
            let mut manifest = json!({"Files":[files[0].file],"Settled":note["Settled"]});
            match seq {
                1 => manifest["Settled"] = json!(ZERO),
                2 => manifest["Settled"] = json!(time(AT + 1).format(&Rfc3339).unwrap()),
                3 => manifest["Pins"] = json!([]),
                4..=69 => manifest["Pins"] = json!({"nonce":[files[0].file.id]}),
                _ => (),
            }
            bucket
                .put(b"manifest", serde_json::to_vec(&manifest).unwrap())
                .unwrap();
            keys.push(key);
        }
        tx.commit().unwrap();
        let mut tx = db.begin_rw().unwrap();
        assert_eq!(
            prune(&mut tx, &root, time(AT + late::RETENTION)).unwrap(),
            1
        );
        tx.commit().unwrap();
        {
            let tx = db.begin().unwrap();
            let root_bucket = tx.bucket(b"note-files").unwrap();
            for key in &keys[..69] {
                assert!(root_bucket.bucket(key).is_some());
            }
            assert!(root_bucket.bucket(&keys[69]).is_none());
            assert!(tx.bucket(b"notes").unwrap().get(&keys[69]).is_none());
        }
        drop(db);
        let source = json!({"id":"n00004","binding":binding,"files":[files[0].file]});
        release_publications(&root, &[(&source, "nonce")]).unwrap();
        submit(&root, &binding, "new", "complete", "Done", true, &[]).unwrap();
        assert!(lookup(&root, &binding, "n00004").is_err());
        assert!(lookup(&root, &binding, "n00005").is_ok());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn never_clear_negative_evidence_or_unstamped_wakes() {
        let (root, binding) = fixture();
        let mut note = receipt(&binding, 1);
        let id = "a".repeat(24);
        note["Session"] = json!(format!("ep/{id}"));
        let dir = root.join("rust-v1").join(&id);
        fs::create_dir_all(&dir).unwrap();
        let meta = dir.join("session.json");
        let eligible = |note: &Value| {
            let id = key(note, "n00001").unwrap();
            expired(&root, &serde_json::to_vec(note).unwrap(), &id, time(AT)).is_some()
        };
        assert!(!eligible(&note));
        fs::write(
            &meta,
            json!({"id":id,"mailbox":{"structured":true}}).to_string(),
        )
        .unwrap();
        assert!(!eligible(&note));
        fs::remove_dir_all(&dir).unwrap();
        assert!(eligible(&note));
        note["Attempt"] = json!(format!("late-v1-{}", "0".repeat(64)));
        assert!(!eligible(&note));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "writes a full 256 MiB worker mailbox on a disposable volume"]
    fn file_capacity_after_settlement() {
        let (root, binding) = fixture();
        let files = capture(&root, &vec![b'A'; MAX_BYTES]);
        let admit = |id: &str| submit(&root, &binding, id, "complete", "Done", true, &files);
        let mut count = 0;
        for seq in 1..=33 {
            if let Err(err) = admit(&format!("n{seq:05}")) {
                assert_eq!(err.to_string(), "worker file storage full");
                break;
            }
            count += 1;
        }
        assert!((1..=32).contains(&count));
        let path = open_path(&root, false).unwrap();
        let report = |phase| {
            let meta = path.metadata().unwrap();
            eprintln!(
                "{phase}: files={count}, logical={}, allocated={}",
                meta.len(),
                meta.blocks() * 512
            );
        };
        report("full");
        {
            let mut db = Bolt::open(&path).unwrap();
            for seq in 1..=count {
                let mut tx = db.begin_rw().unwrap();
                let note = receipt(&binding, seq);
                let key = seed(&mut tx, &note, AT);
                tx.bucket_mut(b"pending")
                    .unwrap()
                    .delete(order(&note).unwrap())
                    .unwrap();
                let manifest = json!({"Files":[files[0].file],"Settled":note["Settled"]});
                tx.bucket_mut(b"note-files")
                    .unwrap()
                    .bucket_mut(&key)
                    .unwrap()
                    .put(b"manifest", serde_json::to_vec(&manifest).unwrap())
                    .unwrap();
                tx.commit().unwrap();
            }
        }
        report("settled");
        submit(&root, &binding, "plain", "complete", "Done", true, &[]).unwrap();
        assert!(lookup(&root, &binding, "n00001").is_err());
        report("pruned");
        match admit("new") {
            Ok(_) => report("reused"),
            Err(err) => {
                assert_eq!(err.to_string(), "worker file storage full");
                assert!(lookup(&root, &binding, "new").is_err());
                report("held by file guard");
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}
