//! Only a newly withdrawn or cancelled, never dispatched personal DM can surrender its bundle.
use super::*;
use crate::discord::{config::Config, receipt::Inbox, schedule_notice};
use std::collections::BTreeMap;

const GRACE: u64 = 7 * 24 * 60 * 60 * 1000;
type Inventory = BTreeMap<String, (u64, u64, String)>;

fn hold() -> io::Error {
    io::Error::other("Discord attachment retirement lacks exclusive custody")
}

fn check_owner(place: &Path, inbox: &Inbox, store: &File) -> io::Result<()> {
    let lease = inbox
        .retention_lease
        .as_ref()
        .ok_or_else(hold)?
        .metadata()?;
    let root = fs::symlink_metadata(place.join("received-files-v1"))?;
    let pinned = store.metadata()?;
    if runtime::held_lock_identity(&place.join("bridge.lock"))? != Some([lease.dev(), lease.ino()])
        || (root.dev(), root.ino()) != (pinned.dev(), pinned.ino())
        || root.uid() != runtime::uid()
        || root.mode() & 0o077 != 0
        || &runtime::read_json(&place.join("rust-text-v1.json"))? != inbox.late_data()
    {
        return Err(hold());
    }
    Ok(())
}

fn open_store(place: &Path, inbox: &Inbox) -> io::Result<File> {
    let data = inbox.late_data();
    let cfg = Config(runtime::read_json(&place.join("config.json"))?);
    cfg.validate()?;
    if !cfg.enabled()
        || cfg.text("mode") != "personal"
        || !cfg.0["previous_supervisor"].is_null()
        || runtime::read_json(&place.join(".rust-offline-owner.json"))? != cfg.0["installation_id"]
        || data["identity"]
            != json!([
                cfg.text("installation_id"),
                cfg.text("application_id"),
                cfg.text("owner_id"),
                cfg.text("dm_channel_id"),
                cfg.text("daemon_socket")
            ])
        || !data["team_discussion"].is_null()
        || !schedule_notice::native_database(&place.join("discord.db"))?
    {
        return Err(hold());
    }
    let path = place.join("received-files-v1");
    existing_private(&path)?;
    let store = File::from(rustix::fs::open(path, DIRECTORY, Mode::empty())?);
    flock(&store, FlockOperation::NonBlockingLockExclusive)?;
    check_owner(place, inbox, &store)?;
    Ok(store)
}

fn unreferenced(data: &Value, id: &str, key: &str, slots: &[(PathBuf, Value)]) -> bool {
    let source = &data["messages"][id];
    let referenced = |v: &Value| {
        let bytes = v.to_string();
        bytes.to_ascii_lowercase().contains(key)
            || [
                id,
                source["revision"].as_str().unwrap_or_default(),
                source["operation_id"].as_str().unwrap_or_default(),
            ]
            .iter()
            .any(|token| token.is_empty() || bytes.contains(&format!(r#""{token}""#)))
    };
    !slots.iter().any(|(_, snapshot)| referenced(snapshot))
        && data.as_object().is_some_and(|rows| {
            rows.iter().all(|(field, value)| match field.as_str() {
                "version"
                | "identity"
                | "history_cursor"
                | "consent_floor"
                | "replies_enabled_after_message_id"
                | "reply_deliveries"
                | "reply_guidance" => true,
                "messages" => value.as_object().is_some_and(|messages| {
                    messages
                        .iter()
                        .all(|(other, row)| other == id || !referenced(row))
                }),
                "manager" | "outbox" | "worker_inputs" | "worker_delivery" | "worker_excluded"
                | "late_invalidations" | "late_operations" | "reply_routes" | "decisions"
                | "watches" | "incidents" | "views" => !referenced(value),
                _ => false,
            })
        })
}

fn inventory(dir: &File) -> io::Result<Inventory> {
    let device = dir.metadata()?.dev();
    let mut members = BTreeMap::new();
    for item in Dir::read_from(dir)? {
        let item = item?;
        let name = item.file_name().to_str().map_err(io::Error::other)?;
        if matches!(name, "." | "..") {
            continue;
        }
        let manifest = name == "manifest.json";
        if members.len() >= 11 || !manifest && !name.strip_suffix(".bin").is_some_and(snowflake) {
            return Err(hold());
        }
        let file = File::from(openat(
            dir,
            name,
            OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::RDONLY,
            Mode::empty(),
        )?);
        let m = file.metadata()?;
        if !m.is_file()
            || m.uid() != runtime::uid()
            || m.nlink() != 1
            || m.dev() != device
            || m.mode() & 0o7777 != if manifest { 0o600 } else { 0o400 }
            || m.len() > if manifest { 1 << 20 } else { MAX_FILE }
        {
            return Err(hold());
        }
        let mut sha = Sha256::new();
        if io::copy(&mut file.take(m.len() + 1), &mut sha)? != m.len() {
            return Err(hold());
        }
        members.insert(
            name.into(),
            (m.ino(), m.len(), format!("{:x}", sha.finalize())),
        );
    }
    Ok(members)
}

fn identity(dir: &File) -> io::Result<Value> {
    let m = dir.metadata()?;
    Ok(json!([m.dev(), m.ino()]))
}

// Caller has durably terminated the source and locked and reread that exact inbox.
pub(in crate::discord) fn certify(
    place: &Path,
    inbox: &Inbox,
    id: &str,
    old: &Value,
) -> io::Result<Value> {
    let place = place.canonicalize()?;
    let data = inbox.late_data();
    let store = open_store(&place, inbox)?;
    let identity_fields = &data["identity"];
    let author = &identity_fields[2];
    let channel = &identity_fields[3];
    let files = &old["received_files"];
    let text = old["text"].as_str().ok_or_else(hold)?;
    let row = &data["messages"][id];
    let revision = hash(&json!([author, text, channel, "", id, null, "", files]))?;
    let operation = format!("da_{}", &hash(&json!([identity_fields[0], id]))?[..32]);
    if !snowflake(id)
        || old["state"] != "prepared"
        || !matches!(row["state"].as_str(), Some("withdrawn" | "cancelled"))
        || !text.ends_with(&format!("{PROMPT_HEADER}{}", prompt_files(files)))
        || row
            != &json!({"operation_id":operation, "revision":revision,
            "route":{"guild_id":"","channel_id":channel,"message_id":id},
            "author":{"id":author},"authority":"owner_direct","supervisor_socket":identity_fields[4],
            "state":row["state"],"edited_at":null,"received_files":files})
    {
        return Err(hold());
    }
    let assets = files
        .as_array()
        .filter(|rows| (1..=10).contains(&rows.len()))
        .ok_or_else(hold)?;
    let mut coordinates = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    for file in assets {
        if !ids.insert(file["id"].as_str().ok_or_else(hold)?)
            || file.as_object().is_none_or(|m| m.len() != 5)
            || file["filename"].as_str().is_none()
            || !file["forwarded"].is_null()
        {
            return Err(hold());
        }
        coordinates.push(json!([file["id"], file["filename"], file["size"]]));
    }
    let key = hash(&json!([channel, id, author, coordinates]))?;
    let path = place.join("received-files-v1").join(&key);
    let dir = File::from(openat(&store, &key, DIRECTORY, Mode::empty())?);
    check_stage(&store, &key, &dir)?;
    let members = inventory(&dir)?;
    if !unreferenced(data, id, &key, &slot_snapshots(&place)?)
        || members.len() != assets.len() + 1
        || runtime::read_json(&path.join("manifest.json"))? != *files
    {
        return Err(hold());
    }
    for file in assets {
        let (p, size) = receipt_path(&place, file)?;
        let label = p.file_name().and_then(|s| s.to_str()).ok_or_else(hold)?;
        let (_, actual, sha) = members.get(label).ok_or_else(hold)?;
        if p.parent() != Some(path.as_path()) || size != *actual || file["sha256"] != *sha {
            return Err(hold());
        }
    }
    check_owner(&place, inbox, &store)?;
    check_stage(&store, &key, &dir)?;
    let mut terminal = row.clone();
    terminal
        .as_object_mut()
        .unwrap()
        .shift_remove("received_files");
    terminal["retired_attachments"] = json!({"key":key,"store":identity(&store)?,
        "directory":identity(&dir)?,"files":members,"content":hash(&old["text"])?,
        "at":crate::ipc::spawn::now_ms()});
    terminal["retirement_digest"] = json!(hash(&json!([identity_fields, id, terminal]))?);
    Ok(terminal)
}

pub(in crate::discord) fn collect(inbox: &Inbox, place: &Path, now: u64) -> io::Result<()> {
    let data = inbox.late_data();
    let mut due = data["messages"]
        .as_object()
        .ok_or_else(hold)?
        .iter()
        .filter(|(_, row)| {
            matches!(row["state"].as_str(), Some("withdrawn" | "cancelled"))
                && row["retired_attachments"]["at"]
                    .as_u64()
                    .is_some_and(|at| at > 0 && now.saturating_sub(at) >= GRACE)
        })
        .peekable();
    if due.peek().is_none() {
        return Ok(());
    }
    let _writer = inbox.late_writer()?;
    let store = open_store(place, inbox)?;
    let slots = slot_snapshots(&place.canonicalize()?)?;
    for (id, row) in due {
        let proof = &row["retired_attachments"];
        let key = proof["key"].as_str().ok_or_else(hold)?;
        if key.len() != 64 || !key.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(hold());
        }
        let quarantine = format!(".retiring-{key}");
        let existing = |name: &str| match statat(&store, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(e) => Err(io::Error::from(e)),
        };
        let name = match (existing(key)?, existing(&quarantine)?) {
            (false, false) => continue,
            (true, false) => key,
            (false, true) => quarantine.as_str(),
            (true, true) => return Err(hold()),
        };
        let mut terminal = row.clone();
        let seal = terminal
            .as_object_mut()
            .ok_or_else(hold)?
            .shift_remove("retirement_digest")
            .ok_or_else(hold)?;
        if seal != hash(&json!([data["identity"], id, terminal]))?
            || proof["store"] != identity(&store)?
            || !unreferenced(data, id, key, &slots)
        {
            continue;
        }
        let dir = File::from(openat(&store, name, DIRECTORY, Mode::empty())?);
        check_stage(&store, name, &dir)?;
        if proof["directory"] != identity(&dir)? {
            continue;
        }
        let pinned: Inventory = serde_json::from_value(proof["files"].clone())?;
        let actual = inventory(&dir)?;
        if actual
            .iter()
            .any(|(label, file)| pinned.get(label) != Some(file))
        {
            continue;
        }
        check_owner(place, inbox, &store)?;
        if name == key {
            if actual != pinned {
                continue;
            }
            check_stage(&store, key, &dir)?;
            renameat_with(&store, key, &store, &quarantine, RenameFlags::NOREPLACE)?;
        }
        store.sync_all()?;
        check_owner(place, inbox, &store)?;
        check_stage(&store, &quarantine, &dir)?;
        for (label, (ino, _, _)) in actual {
            if statat(&dir, &label, AtFlags::SYMLINK_NOFOLLOW)?.st_ino != ino {
                return Err(hold());
            }
            unlinkat(&dir, label, AtFlags::empty())?;
        }
        dir.sync_all()?;
        check_stage(&store, &quarantine, &dir)?;
        unlinkat(&store, &quarantine, AtFlags::REMOVEDIR)?;
        return store.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (std::path::PathBuf, Config, Inbox, Value, std::path::PathBuf) {
        let place = crate::test_temp::root()
            .join(format!("swarm-retire-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&place).unwrap();
        let cfg = Config(json!({"version":1,"enabled":true,"mode":"personal",
            "name":"Fixture","installation_id":"fixture","manager_cli":"codex",
            "owner_id":"15","application_id":"44","dm_channel_id":"33",
            "token_file":"/tmp/token","daemon_socket":"/tmp/swarm.sock","work_dir":"/tmp"}));
        runtime::write_json(&place.join("config.json"), &cfg.0).unwrap();
        runtime::write_json(&place.join(".rust-offline-owner.json"), &json!("fixture")).unwrap();
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.retention_lease = Some(runtime::lock(&place.join("bridge.lock")).unwrap());
        inbox.checkpoint("10").unwrap();
        let source = json!({"id":"11","author":{"id":"15"},"channel_id":"33","type":0,"content":"a",
            "attachments":[{"id":"22","filename":"a.csv","size":4,
            "url":"https://cdn.discordapp.com/attachments/33/22/a.csv?sig=fixture"}]});
        let files = fixture_capture_bytes(&place, &source, "33", b"a,b\n").unwrap();
        inbox.admit(&source).unwrap().unwrap();
        let path = Path::new(files[0]["path"].as_str().unwrap())
            .parent()
            .unwrap()
            .to_owned();
        (place, cfg, inbox, source, path)
    }

    #[test]
    fn retired_dm_needs_the_full_grace_and_no_reference() {
        let (place, cfg, mut inbox, source, path) = fixture();
        let rev = inbox.late_source("11")["revision"].clone();
        inbox.withdraw("11").unwrap();
        drop(inbox);
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        assert!(collect(&inbox, &place, u64::MAX).is_err());
        inbox.retention_lease = Some(runtime::lock(&place.join("bridge.lock")).unwrap());
        let terminal = inbox.late_source("11").clone();
        assert_eq!(terminal["revision"], rev);
        assert!(terminal["received_files"].is_null());
        let at = terminal["retired_attachments"]["at"].as_u64().unwrap();
        collect(&inbox, &place, at + GRACE - 1).unwrap();
        assert!(path.exists());
        inbox
            .set_manager(json!({"input":{"source_id":"11"}}))
            .unwrap();
        collect(&inbox, &place, at + GRACE).unwrap();
        assert!(path.exists());
        inbox.set_manager(Value::Null).unwrap();
        collect(&inbox, &place, at + GRACE).unwrap();
        assert!(!path.exists());
        collect(&inbox, &place, at + GRACE + 1).unwrap();
        assert!(inbox.admit(&source).unwrap().is_none());
        assert_eq!(inbox.late_source("11"), &terminal);
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn cancelled_dm_pins_attachments_through_grace_and_live_references() {
        use crate::discord::receipt::queue::{Outcome, Tickets};

        let (place, cfg, mut inbox, source, path) = fixture();
        let mut tickets = Tickets::default();
        let view = tickets.snapshot(&inbox, &cfg, "primary", "grant").unwrap();
        let code = view.items[0].code.as_ref().unwrap();
        let outcome = tickets
            .cancel(
                &mut inbox,
                &cfg,
                ("primary", "grant"),
                code,
                |_| Ok(Some(source.clone())),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(outcome, Outcome::Cancelled);
        drop(inbox);
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.retention_lease = Some(runtime::lock(&place.join("bridge.lock")).unwrap());
        let terminal = inbox.message("11").clone();
        assert_eq!(terminal["state"], "cancelled");
        let at = terminal["retired_attachments"]["at"].as_u64().unwrap();
        collect(&inbox, &place, at + GRACE - 1).unwrap();
        assert!(path.exists());
        for key in ["decisions", "watches"] {
            inbox
                .set_manager(json!({(key):{"source_id":"11"}}))
                .unwrap();
            collect(&inbox, &place, at + GRACE).unwrap();
            assert!(path.exists());
        }
        inbox.set_manager(Value::Null).unwrap();
        collect(&inbox, &place, at + GRACE).unwrap();
        assert!(!path.exists());
        assert!(inbox.admit(&source).unwrap().is_none());
        assert_eq!(inbox.message("11"), &terminal);
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn unrelated_retired_card_does_not_permanently_pin_a_cancelled_bundle() {
        use crate::discord::receipt::queue::{Outcome, Tickets};
        let (place, cfg, mut inbox, source, path) = fixture();
        let mut tickets = Tickets::default();
        let view = tickets.snapshot(&inbox, &cfg, "primary", "grant").unwrap();
        let code = view.items[0].code.as_ref().unwrap();
        assert_eq!(
            tickets
                .cancel(
                    &mut inbox,
                    &cfg,
                    ("primary", "grant"),
                    code,
                    |_| Ok(Some(source.clone())),
                    || Ok(())
                )
                .unwrap(),
            Outcome::Cancelled
        );
        let at = inbox.message("11")["retired_attachments"]["at"]
            .as_u64()
            .unwrap();
        let mut data = inbox.late_data().clone();
        drop(inbox);
        data["decisions"]["other"] = json!({"state":"retired","message_id":"19","revision":1,"task":"a".repeat(64),"scope":"b".repeat(64)});
        data["incidents"] = json!({});
        data["views"] = json!({});
        data["watches"] = json!({});
        runtime::write_json(&place.join("rust-text-v1.json"), &data).unwrap();
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.retention_lease = Some(runtime::lock(&place.join("bridge.lock")).unwrap());
        collect(&inbox, &place, at + GRACE - 1).unwrap();
        assert!(path.exists());
        collect(&inbox, &place, at + GRACE).unwrap();
        assert!(!path.exists());
        assert_eq!(inbox.message("11")["state"], "cancelled");
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn quarantine_survives_restart_and_resumes_only_for_the_same_files() {
        let (place, cfg, mut inbox, mut other, path) = fixture();
        inbox.withdraw("11").unwrap();
        let proof = &inbox.late_source("11")["retired_attachments"];
        let quarantine =
            path.with_file_name(format!(".retiring-{}", proof["key"].as_str().unwrap()));
        fs::rename(&path, &quarantine).unwrap();
        fs::remove_file(quarantine.join("22.bin")).unwrap();
        let stale = quarantine.join("manifest.json");
        fs::rename(&stale, place.join("held")).unwrap();
        let replacement = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&stale)
            .unwrap();
        drop(inbox);
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.retention_lease = Some(runtime::lock(&place.join("bridge.lock")).unwrap());
        collect(&inbox, &place, u64::MAX).unwrap();
        assert!(stale.exists());
        other["id"] = json!("12");
        fixture_capture_bytes(&place, &other, "33", b"a,b\n").unwrap();
        assert!(stale.exists());
        drop(replacement);
        fs::rename(place.join("held"), &stale).unwrap();
        collect(&inbox, &place, u64::MAX).unwrap();
        assert!(!quarantine.exists());
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn a_prior_cutover_must_preserve_the_attachment() {
        let (place, _, mut inbox, _, path) = fixture();
        let rev = inbox.late_source("11")["revision"]
            .as_str()
            .unwrap()
            .to_owned();
        inbox
            .cutover(
                "11",
                &rev,
                json!({"binding":{"provider":"codex"},"input":{
            "source_id":"11","composer":{"manager_admission":{"nonce":"a".repeat(64)}}}}),
            )
            .unwrap();
        inbox.withdraw("11").unwrap();
        assert!(inbox.late_source("11")["received_files"].is_array());
        collect(&inbox, &place, u64::MAX).unwrap();
        assert!(path.exists());
        fs::remove_dir_all(place).unwrap();
    }
}
