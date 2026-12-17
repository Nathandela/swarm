//! Shared durable journal format and read-only validators for live-switch activation.
use super::{archive, invalid, owner_file};
use crate::supervisor::runtime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::FromRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};

pub(crate) const MANIFEST: &str = "live-switch.json";
pub(crate) const GRANT_FILE: &str = "live-switch.grant";
pub(crate) const SCHEMA: u8 = 1;
const JOURNAL_LIMIT: usize = 256 * 1024;
const GRANT_LIMIT: usize = 256;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExpectedSession {
    pub id: String,
    pub pid: u32,
    pub birth: u64,
    pub token_sha256: String,
    pub agent: String,
    pub inflight: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub(crate) struct Journal {
    pub schema: u8,
    pub tx_id: String,
    /// prepared | quiesced | retired | committed | adopting | recovering-source | done
    pub phase: String,
    pub source: String,
    pub target: String,
    pub old_route: String,
    pub endpoint: String,
    pub state_root: String,
    pub state_identity: [u64; 2],
    pub daemon_pid: u32,
    pub daemon_birth: u64,
    pub grant_token_sha256: String,
    pub sessions: Vec<ExpectedSession>,
    pub recorded_at: String,
    pub finished_at: String,
    pub detail: String,
}

pub(crate) fn load(root: &Path) -> io::Result<Option<Journal>> {
    let path = root.join(MANIFEST);
    let file = match owner_file(&path, false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let bytes = archive::read_bounded(file, JOURNAL_LIMIT)?;
    let journal: Journal = serde_json::from_slice(&bytes)?;
    validate(&journal)?;
    Ok(Some(journal))
}

pub(crate) fn validate(journal: &Journal) -> io::Result<()> {
    if journal.schema != SCHEMA
        || !runtime::valid_id(&journal.tx_id)
        || !matches!(
            journal.phase.as_str(),
            "prepared"
                | "quiesced"
                | "retired"
                | "committed"
                | "adopting"
                | "recovering-source"
                | "done"
        )
        || journal.source.is_empty()
        || journal.target.is_empty()
        || journal.endpoint.is_empty()
        || !Path::new(&journal.state_root).is_absolute()
        || journal.sessions.len() > 64
    {
        return Err(invalid("corrupt live-switch journal"));
    }
    Ok(())
}

pub(crate) fn save(root: &Path, journal: &Journal) -> io::Result<()> {
    validate(journal)?;
    let path = root.join(MANIFEST);
    let tmp = root.join(format!(".swarm-live-switch-{}", runtime::random_id()?));
    let bytes = serde_json::to_vec(journal)?;
    let write = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        File::open(root)?.sync_all()
    })();
    if write.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write
}

pub(crate) fn remove(root: &Path) -> io::Result<()> {
    match fs::remove_file(root.join(MANIFEST)) {
        Ok(()) => File::open(root)?.sync_all(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn is_pending(root: &Path) -> io::Result<bool> {
    Ok(load(root)?.is_some_and(|journal| journal.phase != "done"))
}

pub(crate) fn summary_readonly(root: &Path) -> Value {
    match load(root) {
        Ok(Some(journal)) => json!({
            "tx_id": journal.tx_id,
            "phase": journal.phase,
            "source": journal.source,
            "target": journal.target,
            "endpoint": journal.endpoint,
            "sessions": journal.sessions.len(),
            "recorded_at": journal.recorded_at,
            "finished_at": journal.finished_at,
            "detail": journal.detail,
        }),
        _ => Value::Null,
    }
}

/// Validates a private inherited one-use adoption grant descriptor against `live-switch.json`
/// and `<root>/live-switch.grant`. Consumes and closes the descriptor.
pub(crate) fn verify_inherited_grant(
    root: &Path,
    expected_slot: &str,
    tx_id: &str,
    fd_text: &str,
) -> io::Result<()> {
    let fd: i32 = fd_text
        .parse()
        .ok()
        .filter(|fd| *fd >= 3)
        .ok_or_else(|| invalid("invalid live-switch grant descriptor"))?;
    // SAFETY: the adopting child exclusively owns this inherited descriptor from its launcher.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != runtime::uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(invalid("unsafe live-switch grant descriptor"));
    }
    let grant_path = root.join(GRANT_FILE);
    let disk = fs::symlink_metadata(&grant_path)?;
    if (meta.dev(), meta.ino()) != (disk.dev(), disk.ino()) {
        return Err(invalid(
            "live-switch grant descriptor does not match installation",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(GRANT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.is_empty() || bytes.len() > GRANT_LIMIT {
        return Err(invalid("invalid live-switch grant payload"));
    }
    let journal =
        load(root)?.ok_or_else(|| invalid("no active live-switch journal for adoption grant"))?;
    let expected_slot_ok = match journal.phase.as_str() {
        "adopting" => journal.target == expected_slot,
        "recovering-source" => journal.source == expected_slot,
        _ => false,
    };
    if journal.tx_id != tx_id
        || !expected_slot_ok
        || journal.grant_token_sha256.is_empty()
        || archive::sha(&bytes) != journal.grant_token_sha256
    {
        return Err(invalid("live-switch adoption grant mismatch"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::IntoRawFd;

    #[test]
    fn journal_and_one_use_grant_verify_slot_phase_and_digest() {
        let root = crate::test_temp::root().join(format!(
            "swarm-live-journal-{}",
            runtime::random_id().unwrap()
        ));
        runtime::private_dir(&root).unwrap();
        assert!(!is_pending(&root).unwrap());
        let token = b"synthetic-one-use-grant-token";
        let grant_path = root.join(GRANT_FILE);
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&grant_path)
                .unwrap();
            f.write_all(token).unwrap();
        }
        let tx_id = runtime::random_id().unwrap();
        let other_tx = runtime::random_id().unwrap();
        let mut journal = Journal {
            schema: SCHEMA,
            tx_id: tx_id.clone(),
            phase: "adopting".into(),
            source: format!("1.0.20-{}", "a".repeat(40)),
            target: format!("1.0.21-{}", "b".repeat(40)),
            old_route: "routes/route-1".into(),
            endpoint: "ep-12345678".into(),
            state_root: root.to_str().unwrap().into(),
            state_identity: [1, 2],
            daemon_pid: 100,
            daemon_birth: 200,
            grant_token_sha256: archive::sha(token),
            sessions: Vec::new(),
            recorded_at: "2026-12-17T00:00:00Z".into(),
            finished_at: String::new(),
            detail: String::new(),
        };
        save(&root, &journal).unwrap();
        assert!(is_pending(&root).unwrap());
        assert_eq!(summary_readonly(&root)["phase"], "adopting");

        // Valid adopting grant for target slot succeeds.
        let fd = owner_file(&grant_path, false).unwrap().into_raw_fd();
        verify_inherited_grant(&root, &journal.target, &tx_id, &fd.to_string()).unwrap();

        // Wrong slot (source instead of target) fails in adopting phase.
        let fd = owner_file(&grant_path, false).unwrap().into_raw_fd();
        assert!(verify_inherited_grant(&root, &journal.source, &tx_id, &fd.to_string()).is_err());

        // Wrong tx_id fails.
        let fd = owner_file(&grant_path, false).unwrap().into_raw_fd();
        assert!(
            verify_inherited_grant(&root, &journal.target, &other_tx, &fd.to_string()).is_err()
        );

        // In recovering-source phase, source succeeds and target fails.
        journal.phase = "recovering-source".into();
        save(&root, &journal).unwrap();
        let fd = owner_file(&grant_path, false).unwrap().into_raw_fd();
        verify_inherited_grant(&root, &journal.source, &tx_id, &fd.to_string()).unwrap();
        let fd = owner_file(&grant_path, false).unwrap().into_raw_fd();
        assert!(verify_inherited_grant(&root, &journal.target, &tx_id, &fd.to_string()).is_err());

        // Done phase is no longer pending and refuses grants.
        journal.phase = "done".into();
        save(&root, &journal).unwrap();
        assert!(!is_pending(&root).unwrap());
        let fd = owner_file(&grant_path, false).unwrap().into_raw_fd();
        assert!(verify_inherited_grant(&root, &journal.target, &tx_id, &fd.to_string()).is_err());

        remove(&root).unwrap();
        assert!(load(&root).unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }
}
