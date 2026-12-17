//! Lifetime-locked generation pins for roles eligible to drop the live-switch admission gate.
use super::{archive, invalid, owner_file};
use crate::supervisor::runtime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::fd::AsRawFd,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

pub(crate) const DIR: &str = "pins";
const SCHEMA: u8 = 1;
const PIN_LIMIT: usize = 16 * 1024;

pub(crate) enum PinSpec {
    Daemon {
        state_root: PathBuf,
        state_identity: [u64; 2],
        endpoint: String,
        lock_identity: [u64; 2],
        socket_identity: [u64; 2],
    },
    Shim {
        state_root: PathBuf,
        state_identity: [u64; 2],
        endpoint: String,
        session_id: String,
        inflight: String,
        owner_identity: [u64; 2],
        token_sha256: String,
    },
    Board {
        state_root: PathBuf,
        state_identity: [u64; 2],
        endpoint: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinRecord {
    pub schema: u8,
    pub role: String,
    pub slot: String,
    pub state_root: String,
    pub state_identity: [u64; 2],
    pub endpoint: String,
    pub boot_id: Option<String>,
    pub pid: u32,
    pub birth: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_identity: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_identity: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inflight: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_identity: Option<[u64; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_sha256: Option<String>,
}

pub(crate) struct ActivePin {
    path: PathBuf,
    _lock: File,
}

impl ActivePin {
    pub(crate) fn remove(mut self) {
        self.cleanup();
    }

    fn cleanup(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        let path = std::mem::take(&mut self.path);
        let _ = fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            let _ = File::open(parent).and_then(|dir| dir.sync_all());
        }
    }
}

impl Drop for ActivePin {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        self.cleanup();
    }
}

pub(crate) struct VerifiedPin {
    pub record: PinRecord,
    pub _lock: File,
}

fn ensure_pins_dir(root: &Path) -> io::Result<PathBuf> {
    let dir = root.join(DIR);
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {
            File::open(root)?.sync_all()?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid(
            "pins directory must belong to this user and be private",
        ));
    }
    Ok(dir)
}

fn pin_filename(role: &str, pid: u32, birth: u64) -> String {
    format!("{role}-{pid}-{birth}.json")
}

pub(crate) fn publish(root: &Path, slot: &str, spec: PinSpec) -> io::Result<ActivePin> {
    let dir = ensure_pins_dir(root)?;
    let pid = std::process::id();
    let birth = runtime::birth(pid)?;
    let boot_id = crate::supervisor::session::boot_id();
    let record = match spec {
        PinSpec::Daemon {
            state_root,
            state_identity,
            endpoint,
            lock_identity,
            socket_identity,
        } => PinRecord {
            schema: SCHEMA,
            role: "daemon".into(),
            slot: slot.into(),
            state_root: state_root
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 state root"))?
                .into(),
            state_identity,
            endpoint,
            boot_id,
            pid,
            birth,
            lock_identity: Some(lock_identity),
            socket_identity: Some(socket_identity),
            session_id: None,
            inflight: None,
            owner_identity: None,
            token_sha256: None,
        },
        PinSpec::Shim {
            state_root,
            state_identity,
            endpoint,
            session_id,
            inflight,
            owner_identity,
            token_sha256,
        } => PinRecord {
            schema: SCHEMA,
            role: "shim".into(),
            slot: slot.into(),
            state_root: state_root
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 state root"))?
                .into(),
            state_identity,
            endpoint,
            boot_id,
            pid,
            birth,
            lock_identity: None,
            socket_identity: None,
            session_id: Some(session_id),
            inflight: Some(inflight),
            owner_identity: Some(owner_identity),
            token_sha256: Some(token_sha256),
        },
        PinSpec::Board {
            state_root,
            state_identity,
            endpoint,
        } => PinRecord {
            schema: SCHEMA,
            role: "board".into(),
            slot: slot.into(),
            state_root: state_root
                .to_str()
                .ok_or_else(|| invalid("non-UTF-8 state root"))?
                .into(),
            state_identity,
            endpoint,
            boot_id,
            pid,
            birth,
            lock_identity: None,
            socket_identity: None,
            session_id: None,
            inflight: None,
            owner_identity: None,
            token_sha256: None,
        },
    };
    validate_record(&record)?;
    let name = pin_filename(&record.role, pid, birth);
    let path = dir.join(&name);
    let tmp = dir.join(format!(".swarm-pin-{}", runtime::random_id()?));
    let bytes = serde_json::to_vec(&record)?;
    let write = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        File::open(&dir)?.sync_all()
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    let lock = owner_file(&path, false)?;
    // SAFETY: flock borrows the live descriptor retained by ActivePin for this role's lifetime.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        let _ = fs::remove_file(&path);
        let _ = File::open(&dir).and_then(|d| d.sync_all());
        return Err(error);
    }
    let (held, disk) = (lock.metadata()?, fs::symlink_metadata(&path)?);
    if (held.dev(), held.ino()) != (disk.dev(), disk.ino()) {
        return Err(invalid("generation pin was replaced during publication"));
    }
    Ok(ActivePin { path, _lock: lock })
}

fn validate_record(record: &PinRecord) -> io::Result<()> {
    if record.schema != SCHEMA
        || record.pid <= 1
        || record.endpoint.is_empty()
        || !Path::new(&record.state_root).is_absolute()
        || !matches!(record.role.as_str(), "daemon" | "shim" | "board")
    {
        return Err(invalid("invalid generation pin record"));
    }
    let Some((_, sha)) = record.slot.rsplit_once('-') else {
        return Err(invalid("invalid generation pin slot"));
    };
    if !archive::hex(sha, 40) {
        return Err(invalid("invalid generation pin slot source"));
    }
    match record.role.as_str() {
        "daemon" => {
            if record.lock_identity.is_none() || record.socket_identity.is_none() {
                return Err(invalid("daemon pin is missing lock or socket identity"));
            }
        }
        "shim" => {
            let valid_session = record.session_id.as_deref().is_some_and(runtime::valid_id);
            let expected_inflight = format!("{}-{}", record.pid, record.birth);
            let valid_inflight = record.inflight.as_deref() == Some(expected_inflight.as_str());
            let valid_token = record
                .token_sha256
                .as_deref()
                .is_some_and(|hex| archive::hex(hex, 64));
            if !valid_session || !valid_inflight || record.owner_identity.is_none() || !valid_token
            {
                return Err(invalid("shim pin is missing verified custody fields"));
            }
        }
        "board" => {}
        _ => return Err(invalid("unknown generation pin role")),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: u32) -> io::Result<bool> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    Ok(stat
        .rsplit_once(") ")
        .and_then(|(_, fields)| fields.as_bytes().first().copied())
        .is_some_and(|state| matches!(state, b'Z' | b'X')))
}

#[cfg(target_os = "macos")]
fn is_zombie(pid: u32) -> io::Result<bool> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    // SAFETY: proc_pidinfo populates the provided proc_bsdinfo buffer for pid.
    let received = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size as i32,
        )
    };
    if received != size as i32 {
        return Err(io::Error::last_os_error());
    }
    let info = unsafe { info.assume_init() };
    // SZOMB == 5 in <sys/proc.h>.
    Ok(info.pbi_status == 5)
}

/// Checks whether `(pid, birth, boot_id)` is provably live, provably dead, or unproved.
/// Returns `Ok(true)` if live, `Ok(false)` if provably dead (including exited zombies),
/// and `Err` if unproved.
pub(crate) fn process_liveness(
    pid: u32,
    birth: u64,
    recorded_boot: Option<&str>,
) -> io::Result<bool> {
    if let (Some(recorded), Some(current)) = (
        recorded_boot,
        crate::supervisor::session::boot_id().as_deref(),
    ) && recorded != current
    {
        return Ok(false);
    }
    match runtime::birth(pid) {
        Ok(current) if current != birth => Ok(false),
        Ok(_) => match is_zombie(pid) {
            Ok(zombie) => Ok(!zombie),
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        },
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Inspects every pin in canonical filename order without ever taking an exclusive lock.
/// Provably dead pins are skipped without deletion; corrupt or unproved pins fail closed.
pub(crate) fn inspect_live(root: &Path) -> io::Result<Vec<VerifiedPin>> {
    let dir = root.join(DIR);
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid("pins directory is unsafe"));
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    let mut live = Vec::new();
    for name in names {
        if !name.ends_with(".json") || name.starts_with('.') {
            return Err(invalid("unexpected or corrupt generation pin entry"));
        }
        let path = dir.join(&name);
        let lock = owner_file(&path, false)?;
        // SAFETY: shared nonblocking lock verifies custody without excluding the live holder.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (held, disk) = (lock.metadata()?, fs::symlink_metadata(&path)?);
        if (held.dev(), held.ino()) != (disk.dev(), disk.ino()) {
            return Err(invalid("generation pin was replaced during inspection"));
        }
        let data = archive::read_bounded(lock.try_clone()?, PIN_LIMIT)?;
        let record: PinRecord = serde_json::from_slice(&data)?;
        validate_record(&record)?;
        if name != pin_filename(&record.role, record.pid, record.birth) {
            return Err(invalid(
                "generation pin filename does not match its identity",
            ));
        }
        if process_liveness(record.pid, record.birth, record.boot_id.as_deref())? {
            live.push(VerifiedPin {
                record,
                _lock: lock,
            });
        }
    }
    Ok(live)
}

/// Strictly read-only diagnostic summary of live generation pins (never exposes tokens).
pub(crate) fn summary_readonly(root: &Path) -> Value {
    match inspect_live(root) {
        Ok(pins) => json!(
            pins.into_iter()
                .map(|pin| {
                    let mut row = json!({
                        "role": pin.record.role,
                        "slot": pin.record.slot,
                        "pid": pin.record.pid,
                        "endpoint": pin.record.endpoint,
                    });
                    if let Some(session_id) = pin.record.session_id {
                        row["session_id"] = json!(session_id);
                    }
                    row
                })
                .collect::<Vec<_>>()
        ),
        Err(_) => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_publish_inspect_in_canonical_order_and_redact_tokens() {
        let root =
            crate::test_temp::root().join(format!("swarm-pins-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let slot = format!("1.0.20-{}", "a".repeat(40));
        let pid = std::process::id();
        let birth = runtime::birth(pid).unwrap();
        let token_hash = "b".repeat(64);
        let session_id = runtime::random_id().unwrap();
        let shim_pin = publish(
            &root,
            &slot,
            PinSpec::Shim {
                state_root: root.clone(),
                state_identity: [1, 2],
                endpoint: "ep-12345678".into(),
                session_id,
                inflight: format!("{pid}-{birth}"),
                owner_identity: [3, 4],
                token_sha256: token_hash.clone(),
            },
        )
        .unwrap();
        let board_pin = publish(
            &root,
            &slot,
            PinSpec::Board {
                state_root: root.clone(),
                state_identity: [1, 2],
                endpoint: "ep-12345678".into(),
            },
        )
        .unwrap();

        // Write a provably dead pin alongside the live ones; inspect_live must skip it
        // without deleting it.
        let dead_name = format!("daemon-{}-1.json", i32::MAX);
        let dead_path = root.join(DIR).join(&dead_name);
        let dead_record = PinRecord {
            schema: SCHEMA,
            role: "daemon".into(),
            slot: slot.clone(),
            state_root: root.to_str().unwrap().into(),
            state_identity: [1, 2],
            endpoint: "ep-12345678".into(),
            boot_id: crate::supervisor::session::boot_id(),
            pid: i32::MAX as u32,
            birth: 1,
            lock_identity: Some([5, 6]),
            socket_identity: Some([7, 8]),
            session_id: None,
            inflight: None,
            owner_identity: None,
            token_sha256: None,
        };
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dead_path)
            .unwrap();
        f.write_all(&serde_json::to_vec(&dead_record).unwrap())
            .unwrap();
        drop(f);

        let live = inspect_live(&root).unwrap();
        let roles: Vec<_> = live.iter().map(|p| p.record.role.as_str()).collect();
        assert_eq!(roles, ["board", "shim"]);
        assert!(dead_path.exists(), "inspect_live must never delete pins");

        let summary = summary_readonly(&root);
        let text = summary.to_string();
        assert!(
            !text.contains(&token_hash),
            "diagnostics must never expose tokens"
        );
        assert_eq!(summary.as_array().unwrap().len(), 2);

        drop(live);
        shim_pin.remove();
        board_pin.remove();
        assert!(inspect_live(&root).unwrap().is_empty());

        // Corrupt filename mismatch must fail closed.
        fs::write(root.join(DIR).join("bogus.json"), b"{}").unwrap();
        fs::set_permissions(
            root.join(DIR).join("bogus.json"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(inspect_live(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn process_liveness_treats_an_unreaped_zombie_child_as_exited() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let birth = runtime::birth(pid).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut exited = false;
        while std::time::Instant::now() < deadline {
            if !process_liveness(pid, birth, None).unwrap() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.wait();
        assert!(exited, "zombie child must not be reported live");
    }
}
