//! Keep immutable generations alive independently of authority to write through the launcher.
use super::{WriterLease, archive, invalid, owner_file, transaction::first_install};
use crate::{
    ipc,
    supervisor::{self, runtime, session},
};
use rustix::fs::{
    FlockOperation::{NonBlockingLockExclusive as EX, NonBlockingLockShared as SH},
    flock,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

type Identity = [u64; 2];

fn identity(meta: fs::Metadata) -> Identity {
    [meta.dev(), meta.ino()]
}

pub(super) fn current(path: &Path, file: &File) -> io::Result<()> {
    if identity(file.metadata()?) != identity(fs::symlink_metadata(path)?) {
        return Err(invalid("managed installation lease was replaced"));
    }
    Ok(())
}

fn lock(path: &Path, create: bool, exclusive: bool) -> io::Result<File> {
    let file = owner_file(path, create)?;
    flock(&file, if exclusive { EX } else { SH })?;
    current(path, &file)?;
    Ok(file)
}

pub(super) fn shared(path: &Path, create: bool) -> io::Result<File> {
    lock(path, create, false)
}

pub(super) fn barrier(root: &Path) -> io::Result<File> {
    lock(&root.join("admission.lock"), true, true)
}

pub(super) fn services(root: &Path) -> io::Result<File> {
    lock(&root.join("service.lock"), true, true)
}

fn private(path: &Path) -> io::Result<Identity> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid("invalid pin directory"));
    }
    Ok(identity(meta))
}

fn pin(root: &Path, slot: &str, create: bool) -> io::Result<PathBuf> {
    if slot.is_empty() || matches!(slot, "." | "..") || slot.contains('/') {
        return Err(invalid("invalid pin slot"));
    }
    let pins = root.join("pins");
    if create {
        runtime::private_dir(&pins)?;
    }
    private(&pins)?;
    Ok(pins.join(slot))
}

pub(super) fn generation(root: &Path, slot: &str) -> io::Result<File> {
    shared(&pin(root, slot, true)?, true)
}

pub(super) fn exclusive(root: &Path, slot: &str) -> io::Result<File> {
    lock(&pin(root, slot, false)?, false, true)
}

// Read-only commands must protect the slot without creating lock files.
pub(crate) fn reader() -> io::Result<Option<File>> {
    let Some((_, exe)) = super::managed_candidate()? else {
        return Ok(None);
    };
    read_pin(exe.parent().expect("generation"))
}

pub(crate) fn read_pin(slot: &Path) -> io::Result<Option<File>> {
    if slot
        .parent()
        .and_then(Path::file_name)
        .is_none_or(|p| p != "releases")
    {
        return Ok(None);
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(slot)?;
    flock(&dir, SH)?;
    current(slot, &dir)?;
    Ok(Some(dir))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Holder {
    slot: String,
    role: String,
    pid: u32,
    birth: u64,
    boot: Option<String>,
    endpoint: String,
    state: Identity,
    runtime: Identity,
    pin: Identity,
    writer: Identity,
    admission: Identity,
    inflight: Option<Identity>,
    worker: Option<Worker>,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Worker {
    id: String,
    pid: u32,
    birth: u64,
    token_sha256: String,
    owner_sha256: String,
}

impl Holder {
    fn key(&self) -> String {
        format!("{}-{}", self.pid, self.birth)
    }

    fn worker(&self, prefix: &Path, state: &Path, id: &str) -> io::Result<Worker> {
        if !runtime::valid_id(id) {
            return Err(invalid("invalid pinned session"));
        }
        let dir = state.join(id);
        private(&dir)?;
        let owner = runtime::read_json(&dir.join("owner.json"))?;
        let config = runtime::read_json(&dir.join("session.json"))?;
        let token = ipc::field(&owner, "token");
        let inflight = owner_file(&prefix.join("inflight").join(self.key()), false)?;
        if owner["pid"] != self.pid
            || owner["birth"] != self.birth
            || owner["boot_id"] != json!(self.boot)
            || self.inflight != Some(identity(inflight.metadata()?))
            || config["id"] != id
            || !runtime::valid_id(token)
            || config["token"] != token
            || archive::read_bounded(inflight, 256)? != self.slot.as_bytes()
        {
            return Err(invalid("unconfirmed live session pin"));
        }
        Ok(Worker {
            id: id.into(),
            pid: self.pid,
            birth: self.birth,
            token_sha256: archive::sha(token.as_bytes()),
            owner_sha256: archive::sha(&serde_json::to_vec(&owner)?),
        })
    }
}

pub(super) struct Registration {
    path: PathBuf,
    file: File,
}

impl Drop for Registration {
    fn drop(&mut self) {
        if current(&self.path, &self.file).is_ok() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl WriterLease {
    pub(crate) fn register(
        &mut self,
        role: &str,
        state: &Path,
        endpoint: &str,
        session: Option<&str>,
    ) -> bool {
        // On ordinary startup an unprovable role keeps admission shared for its lifetime.
        if let Ok(registration) = self.publish(role, state, endpoint, session) {
            self.registration = Some(registration);
            self.admission = None;
            return true;
        }
        false
    }

    fn publish(
        &self,
        role: &str,
        runtime_dir: &Path,
        endpoint: &str,
        id: Option<&str>,
    ) -> io::Result<Registration> {
        let runtime_dir = runtime_dir.canonicalize()?;
        let state = runtime_dir
            .parent()
            .ok_or_else(|| invalid("missing state root"))?;
        if runtime_dir.file_name().is_none_or(|s| s != "rust-v1")
            || supervisor::endpoint(state) != endpoint
            || !matches!((role, id), ("board" | "daemon", None) | ("shim", Some(_)))
        {
            return Err(invalid("invalid mixed writer scope"));
        }
        let pid = std::process::id();
        let mut record = Holder {
            role: role.into(),
            slot: self.slot.clone(),
            pid,
            birth: runtime::birth(pid)?,
            boot: session::boot_id(),
            endpoint: endpoint.into(),
            state: private(state)?,
            runtime: private(&runtime_dir)?,
            pin: identity(self._generation.metadata()?),
            writer: identity(self._lock.metadata()?),
            inflight: self
                .unfinished
                .as_ref()
                .map(|(_, file)| file.metadata().map(identity))
                .transpose()?,
            admission: match &self.admission {
                Some(file) => identity(file.metadata()?),
                None => identity(owner_file(&self.root.join("admission.lock"), false)?.metadata()?),
            },
            worker: None,
        };
        if let Some(id) = id {
            record.worker = Some(record.worker(&self.root, &runtime_dir, id)?);
        }
        let holders = self.root.join("holders");
        runtime::private_dir(&holders)?;
        let parent = File::open(&holders)?;
        let temp = format!(".pin-{}", runtime::random_id()?);
        let path = holders.join(&temp);
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let mut registration = Registration {
            path,
            file: file.try_clone()?,
        };
        flock(&file, EX)?;
        file.write_all(&serde_json::to_vec(&record)?)?;
        file.sync_all()?;
        let key = record.key();
        first_install::publish(&parent, &CString::new(temp)?, &CString::new(key.as_str())?)?;
        registration.path = holders.join(key);
        parent.sync_all()?;
        current(&registration.path, &file)?;
        Ok(registration)
    }
}

fn held(path: &Path) -> io::Result<Identity> {
    runtime::held_lock_identity(path)?.ok_or_else(|| invalid("missing live admission evidence"))
}

fn inspect(root: &Path, from: &str, state: &Path, expect_daemon: bool) -> io::Result<Value> {
    let endpoint = supervisor::endpoint(state);
    let runtime_dir = state.join("rust-v1");
    let state_id = private(state)?;
    let runtime_id = private(&runtime_dir)?;
    let admission = held(&root.join("admission.lock"))?;
    let writer = held(&root.join("writers.lock"))?;
    let boot = session::boot_id();
    let holders = root.join("holders");
    private(&holders)?;
    let mut daemon = None;
    let mut workers = BTreeMap::new();
    let mut markers = BTreeSet::new();
    for entry in fs::read_dir(holders)? {
        let entry = entry?;
        let path = entry.path();
        let file = owner_file(&path, false)?;
        // A crash before the no-replace rename can leave a partial, unpublished record.
        if entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(".pin-"))
            .is_some_and(runtime::valid_id)
        {
            flock(&file, EX)?;
            current(&path, &file)?;
            fs::remove_file(path)?;
            continue;
        }
        let holder: Holder = serde_json::from_slice(&archive::read_bounded(&file, 4096)?)?;
        if entry.file_name().to_str() != Some(holder.key().as_str()) || holder.pid == 0 {
            return Err(invalid("invalid live pin identity"));
        }
        match flock(&file, EX) {
            Ok(()) => {
                let gone = match runtime::birth(holder.pid) {
                    Ok(birth) => birth != holder.birth,
                    Err(e)
                        if e.kind() == io::ErrorKind::NotFound
                            || e.raw_os_error() == Some(libc::ESRCH) =>
                    {
                        true
                    }
                    Err(e) => return Err(e),
                };
                if !gone {
                    return Err(invalid("live writer lost its registration"));
                }
                current(&path, &file)?;
                fs::remove_file(path)?;
                continue;
            }
            Err(rustix::io::Errno::WOULDBLOCK) => {}
            Err(err) => return Err(err.into()),
        }
        current(&path, &file)?;
        if holder.endpoint != endpoint
            || holder.boot != boot
            || holder.state != state_id
            || holder.runtime != runtime_id
            || holder.writer != writer
            || holder.admission != admission
            || holder.role != "daemon" && holder.slot != from
            || held(&pin(root, &holder.slot, false)?)? != holder.pin
            || runtime::birth(holder.pid)? != holder.birth
        {
            return Err(invalid("live writer pin changed"));
        }
        match (holder.role.as_str(), &holder.worker) {
            ("daemon", None) if expect_daemon && daemon.is_none() => {
                daemon = Some(
                    json!({"pid": holder.pid, "birth": holder.birth, "endpoint": endpoint, "slot":holder.slot}),
                );
            }
            ("board", None) => {}
            ("shim", Some(worker)) => {
                if &holder.worker(root, &runtime_dir, &worker.id)? != worker
                    || workers.insert(worker.id.clone(), json!(worker)).is_some()
                {
                    return Err(invalid("shim pin differs from its owner"));
                }
                markers.insert(holder.key());
            }
            _ => return Err(invalid("unsupported pinned writer")),
        }
    }
    private(&root.join("inflight"))?;
    for marker in fs::read_dir(root.join("inflight"))? {
        let marker = marker?;
        if !marker
            .file_name()
            .to_str()
            .is_some_and(|name| markers.remove(name))
        {
            return Err(invalid("unaccounted inflight writer"));
        }
    }
    if !markers.is_empty() {
        return Err(invalid("missing shim marker"));
    }
    let workers = Value::Array(workers.into_values().collect());
    if !expect_daemon {
        return Ok(workers);
    }
    let mut owner = daemon.ok_or_else(|| invalid("missing pinned supervisor"))?;
    owner["workers"] = workers;
    Ok(owner)
}

pub(super) fn census(root: &Path, from: &str) -> io::Result<Value> {
    inspect(root, from, &ipc::state_path()?.canonicalize()?, true)
}

pub(super) fn shim_census(root: &Path, from: &str) -> io::Result<Value> {
    inspect(root, from, &ipc::state_path()?.canonicalize()?, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> io::Result<(PathBuf, WriterLease)> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        runtime::private_dir(&root)?;
        runtime::private_dir(&root.join("state/rust-v1"))?;
        runtime::private_dir(&root.join("inflight"))?;
        let lease = WriterLease {
            registration: None,
            admission: Some(shared(&root.join("admission.lock"), true)?),
            _lock: shared(&root.join("writers.lock"), true)?,
            _service: None,
            _generation: generation(&root, "source")?,
            root: root.clone(),
            slot: "source".into(),
            unfinished: None,
        };
        Ok((root, lease))
    }

    #[test]
    fn unproven_registration_keeps_legacy_and_live_barriers() -> io::Result<()> {
        let (root, mut lease) = fixture()?;
        let state = root.join("state");
        let dir = state.join("rust-v1");
        let endpoint = supervisor::endpoint(&state);
        assert!(!lease.register("daemon", &dir, "foreign", None));
        assert!(barrier(&root).is_err());
        assert!(exclusive(&root, "source").is_err());
        assert!(lease.register("daemon", &dir, &endpoint, None));
        let gate = barrier(&root)?;
        let snapshot = inspect(&root, "source", &state, true)?;
        assert_eq!(snapshot["pid"], std::process::id());
        assert_eq!(snapshot["slot"], "source");
        assert_eq!(snapshot["workers"], json!([]));
        let scratch = root
            .join("holders")
            .join(format!(".pin-{}", runtime::random_id()?));
        let held = lock(&scratch, true, true)?;
        assert!(inspect(&root, "source", &state, true).is_err());
        assert!(scratch.try_exists()?);
        drop(held);
        assert_eq!(inspect(&root, "source", &state, true)?, snapshot);
        assert!(!scratch.try_exists()?);
        assert!(lock(&root.join("writers.lock"), false, true).is_err());
        assert!(exclusive(&root, "source").is_err());
        assert!(inspect(&root, "source", &state, false).is_err());
        drop(lease);
        drop(gate);
        exclusive(&root, "source")?;
        assert!(exclusive(&root, "old-untracked").is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn matching_hold_requires_owner_token_and_exact_inflight_set() -> io::Result<()> {
        let (root, mut lease) = fixture()?;
        let state = root.join("state");
        let dir = state.join("rust-v1");
        let id = runtime::random_id()?;
        let slot = dir.join(&id);
        runtime::private_dir(&slot)?;
        let pid = std::process::id();
        let birth = runtime::birth(pid)?;
        let token = runtime::random_id()?;
        let owner = json!({"pid":pid, "birth":birth, "boot_id":session::boot_id(),"token":token});
        runtime::write_json(&slot.join("owner.json"), &owner)?;
        let session = slot.join("session.json");
        runtime::write_json(&session, &json!({"id":id,"token":token}))?;
        let inflight = root.join("inflight").join(format!("{pid}-{birth}"));
        let mut file = owner_file(&inflight, true)?;
        file.write_all(b"source")?;
        lease.unfinished = Some((inflight.clone(), file));
        assert!(lease.register("shim", &dir, &supervisor::endpoint(&state), Some(&id)));
        let _gate = barrier(&root)?;
        let snapshot = inspect(&root, "source", &state, false)?;
        assert_eq!(snapshot[0]["token_sha256"], archive::sha(token.as_bytes()));
        assert!(!snapshot.to_string().contains(&token));
        assert!(inspect(&root, "different", &state, false).is_err());
        let extra = root.join("inflight/unknown");
        owner_file(&extra, true)?;
        assert!(inspect(&root, "source", &state, false).is_err());
        fs::remove_file(extra)?;
        let mut swapped = owner.clone();
        swapped["worker_pid"] = json!(pid);
        runtime::write_json(&slot.join("owner.json"), &swapped)?;
        assert!(inspect(&root, "source", &state, false).is_err());
        runtime::write_json(&slot.join("owner.json"), &owner)?;
        runtime::write_json(&session, &json!({"id":id,"token":runtime::random_id()?}))?;
        assert!(inspect(&root, "source", &state, false).is_err());
        runtime::write_json(&session, &json!({"id":id,"token":token}))?;
        fs::remove_file(&inflight)?;
        owner_file(&inflight, true)?.write_all(b"source")?;
        assert!(inspect(&root, "source", &state, false).is_err());
        drop(lease);
        assert!(inflight.try_exists()?);
        fs::remove_dir_all(root)
    }

    #[test]
    fn directory_reader_excludes_retirement_without_writes() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let slot = root.join("releases/slot");
        runtime::private_dir(&slot)?;
        let reader = read_pin(&slot)?.unwrap();
        let retire = File::open(&slot)?;
        assert!(flock(&retire, EX).is_err());
        assert!(fs::read_dir(&slot)?.next().is_none());
        drop(reader);
        flock(&retire, EX)?;
        assert!(read_pin(&slot).is_err());
        fs::remove_dir_all(root)
    }
}
