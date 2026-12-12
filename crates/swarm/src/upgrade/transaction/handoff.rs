//! Forward-only owner exchange. The route, never the last journal write, chooses recovery.
pub(crate) mod startup;

use super::{
    Options, Route, Stage, archive, carry, exists, invalid, owner_file, pair, point, release_path,
    report, route, save, state_locks, value, version,
};
use crate::{
    bootstrap,
    ipc::{self, Client},
    supervisor::{adoption, endpoint, runtime},
    upgrade::{identify, pins},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const RECORD: &str = "handoff.json";
const JOURNAL_LIMIT: usize = 128 * 1024;
type Identity = [u64; 2];

pub(crate) fn pending(root: &Path) -> io::Result<bool> {
    exists(&root.join(RECORD))
}

fn deferred(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, reason)
}

fn identity(path: &Path) -> io::Result<Identity> {
    let meta = fs::symlink_metadata(path)?;
    if meta.uid() != runtime::uid() || meta.is_symlink() || meta.mode() & 0o077 != 0 {
        return Err(invalid("unsafe handoff object"));
    }
    Ok([meta.dev(), meta.ino()])
}

fn held(path: &Path) -> io::Result<Identity> {
    runtime::held_lock_identity(path)?.ok_or_else(|| invalid("missing upgrade custody"))
}

fn socket_identity() -> io::Result<Identity> {
    let socket = ipc::socket_path()?;
    if !fs::symlink_metadata(&socket)?.file_type().is_socket() {
        return Err(invalid("expected supervisor socket"));
    }
    identity(&socket)
}

fn socket_scope(path: &Path) -> io::Result<(Identity, String)> {
    let missing = || invalid("missing absolute daemon socket name");
    if !path.is_absolute() {
        return Err(missing());
    }
    let parent = path.parent().ok_or_else(missing)?.canonicalize()?;
    let name = parent.join(path.file_name().ok_or_else(missing)?);
    Ok((
        identity(&parent)?,
        archive::sha(name.as_os_str().as_encoded_bytes()),
    ))
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct Scope {
    installation: Identity,
    state: Identity,
    endpoint: String,
    socket: (Identity, String),
    daemon_lock: Identity,
    state_lock: Identity,
    carry: Identity,
    admin: Identity,
    admission: Identity,
    writers: Identity,
}

impl Scope {
    fn current(root: &Path) -> io::Result<Self> {
        let state = ipc::state_path()?.canonicalize()?;
        let lock = ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or_else(|| state.join("daemon.lock"));
        Ok(Self {
            installation: identity(root)?,
            state: identity(&state)?,
            endpoint: endpoint(&state),
            socket: socket_scope(&ipc::socket_path()?)?,
            daemon_lock: identity(&lock)?,
            state_lock: identity(&state.join(".rust-state-writer.lock"))?,
            carry: held(&root.join("carry.lock"))?,
            admin: held(&root.join("admin.lock"))?,
            admission: held(&root.join("admission.lock"))?,
            writers: held(&root.join("writers.lock"))?,
        })
    }
}

#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
struct Process {
    pid: u32,
    birth: u64,
}

impl Process {
    fn current() -> io::Result<Self> {
        let pid = std::process::id();
        Ok(Self {
            pid,
            birth: runtime::birth(pid)?,
        })
    }

    fn alive(&self) -> io::Result<bool> {
        match runtime::birth(self.pid) {
            Ok(birth) => Ok(self.birth == birth),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Quiesced,
    Adopting,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Journal {
    transaction: String,
    from: String,
    to: String,
    original: PathBuf,
    held: Option<String>,
    phase: Phase,
    controller: Process,
    owner: Process,
    socket: Identity,
    scope: Scope,
    workers: Value,
}

fn read_journal(root: &Path) -> io::Result<Journal> {
    let file = owner_file(&root.join(RECORD), false)?;
    let record: Journal = serde_json::from_slice(&archive::read_bounded(file, JOURNAL_LIMIT)?)?;
    if !runtime::valid_id(&record.transaction)
        || !record.workers.is_array()
        || ![&record.owner, &record.controller]
            .iter()
            .all(|p| p.pid > 1 && p.birth > 0)
    {
        return Err(invalid("handoff custody changed"));
    }
    Ok(record)
}

fn load(root: &Path) -> io::Result<Journal> {
    let record = read_journal(root)?;
    if record.scope != Scope::current(root)? {
        return Err(invalid("handoff locks or state replaced"));
    }
    Ok(record)
}

fn clear(root: &Path, expected: &Journal) -> io::Result<()> {
    if load(root)? != *expected {
        return Err(invalid("handoff journal replaced before completion"));
    }
    fs::remove_file(root.join(RECORD))?;
    File::open(root)?.sync_all()
}

impl Journal {
    fn abandoned_prepare(&self, switched: bool, owner: &Process, socket: Identity) -> bool {
        !switched && self.phase == Phase::Prepared && self.owner == *owner && self.socket == socket
    }

    fn committed(&self, current: &Route, path: &Path) -> io::Result<bool> {
        if current.held != self.held {
            return Err(invalid("held release changed during handoff"));
        }
        if current.active == self.from && self.original == path {
            return Ok(false);
        }
        if current.active == self.to
            && current.previous.as_ref() == Some(&self.from)
            && self.original != path
        {
            return Ok(true);
        }
        Err(invalid("active route conflicts with pending handoff"))
    }

    fn selected(&self, root: &Path) -> io::Result<bool> {
        self.committed(&route(root)?, &fs::read_link(root.join("current"))?)
    }

    fn prepare_request(&self) -> io::Result<Value> {
        Ok(
            json!({"op":"prepare_adoption", "transaction":self.transaction,
            "from":self.from,"to":self.to,"state_dir":ipc::state_path()?.canonicalize()?,
            "lock_identity":self.scope.daemon_lock}),
        )
    }

    fn validate_controller(&self, peer_pid: u32) -> io::Result<()> {
        if peer_pid != self.controller.pid || !self.controller.alive()? {
            return Err(invalid("handoff controller changed"));
        }
        Ok(())
    }

    fn write(&self, root: &Path) -> io::Result<()> {
        if self.scope != Scope::current(root)? || serde_json::to_vec(self)?.len() > JOURNAL_LIMIT {
            return Err(invalid("handoff scope or membership invalid"));
        }
        save(&root.join(RECORD), self)
    }

    fn validate_source(&self, root: &Path) -> io::Result<()> {
        self.validate_stage(root)?;
        if self.selected(root)? || self.socket != socket_identity()? || !self.owner.alive()? {
            return Err(invalid("handoff source changed"));
        }
        let census = pins::census(root, &self.from)?;
        check_owner(&census, &self.scope.endpoint, &self.from, &self.owner)?;
        if census["workers"] != self.workers {
            return Err(deferred("live workers changed before handoff"));
        }
        Ok(())
    }

    fn validate_stage(&self, root: &Path) -> io::Result<()> {
        let stage: Stage = serde_json::from_value(value(&root.join("staged.json"))?)?;
        if stage.route.as_ref() != Some(&self.original)
            || stage.from != self.from
            || stage.to != self.to
            || stage.downgrade
        {
            return Err(invalid("staged destination changed during handoff"));
        }
        Ok(())
    }

    fn ready(&self, root: &Path, client: &mut Client) -> io::Result<()> {
        let active = if self.selected(root)? {
            &self.to
        } else {
            &self.from
        };
        let before = socket_identity()?;
        let owner = peer(client, &self.scope.endpoint)?;
        let status = client.request("adoption_status", None, "adoption_status")?;
        let census = pins::census(root, &self.from)?;
        check_owner(&census, &self.scope.endpoint, active, &owner)?;
        if before != socket_identity()?
            || status["source"] != *active
            || status["census"] != census["workers"]
            || !owner.alive()?
        {
            return Err(invalid("replacement supervisor does not match handoff"));
        }
        adoption::validate_workers(&self.workers, &status["census"])
    }
}

pub(crate) fn validate_prepare(request: &Value, peer_pid: u32, committed: bool) -> io::Result<()> {
    let (root, _) = identify()?.ok_or_else(|| invalid("unmanaged supervisor"))?;
    let journal = load(&root)?;
    journal.validate_controller(peer_pid)?;
    let expected = if committed {
        Phase::Quiesced
    } else {
        Phase::Prepared
    };
    if journal.phase != expected
        || Process::current()? != journal.owner
        || journal
            .prepare_request()?
            .as_object()
            .unwrap()
            .iter()
            .any(|(name, v)| request[name] != *v)
    {
        return Err(invalid("stale supervisor handoff request"));
    }
    journal.validate_source(&root)
}

pub(crate) fn validate_start(
    root: &Path,
    txid: &str,
    peer_pid: u32,
    expected: &Value,
) -> io::Result<()> {
    let record = load(root)?;
    record.validate_controller(peer_pid)?;
    if record.phase != Phase::Adopting
        || txid != record.transaction
        || *expected != record.workers
        || record.owner.alive()?
    {
        return Err(invalid("stale adoption startup grant"));
    }
    record.selected(root)?;
    adoption::validate_workers(expected, &pins::shim_census(root, &record.from)?)
}

fn peer(client: &Client, endpoint: &str) -> io::Result<Process> {
    if !client.supports(adoption::CAP)
        || client.endpoint() != endpoint
        || runtime::peer_uid(client.stream())? != runtime::uid()
    {
        return Err(deferred("owner does not support verified handoff"));
    }
    let pid = runtime::peer_pid(client.stream())?;
    Ok(Process {
        pid,
        birth: runtime::birth(pid)?,
    })
}

fn check_owner(census: &Value, endpoint: &str, slot: &str, owner: &Process) -> io::Result<()> {
    if census["slot"] != slot
        || census["pid"] != owner.pid
        || census["birth"] != owner.birth
        || census["endpoint"] != endpoint
        || !census["workers"].is_array()
    {
        return Err(invalid("supervisor pin mismatch"));
    }
    Ok(())
}

fn approved(root: &Path, from: &str, to: &str) -> io::Result<()> {
    release_path(root, from)?;
    release_path(root, to)?;
    let source = from.rsplit_once('-').unwrap().0;
    let target = to.rsplit_once('-').unwrap().0;
    if version(source)? >= version(target)? || !pair::verify(root, from, to)? {
        return Err(deferred("release pair has no forward adoption proof"));
    }
    Ok(())
}

fn dial() -> io::Result<Client> {
    Client::dial(&ipc::socket_path()?, &[adoption::CAP])
}

fn adopt(root: &Path, record: &mut Journal) -> io::Result<()> {
    record.controller = Process::current()?;
    record.phase = Phase::Adopting;
    record.write(root)?;
    let mut client = startup::start(root, &record.transaction, &record.workers)?;
    record.ready(root, &mut client)
}

// A failed journal sync may follow a successful route rename. Never infer the route from phase.
fn recover(root: &Path, record: &mut Journal, verified: bool) -> io::Result<bool> {
    let switched = record.selected(root)?;
    match dial() {
        Ok(mut client) => {
            // A prepare cannot commit before the quiesced checkpoint. Existing damage
            // that caused admission to fail must not prevent the original owner serving.
            let owner = peer(&client, &record.scope.endpoint)?;
            if !record.abandoned_prepare(switched, &owner, socket_identity()?) {
                record.ready(root, &mut client)?;
            }
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            if record.owner.alive()? {
                return Err(deferred("old supervisor has not retired"));
            }
            if !verified {
                // Recovery on the original route must not depend on an unused destination.
                pair::verify_installation(root, &record.from)?;
            }
            let locks = state_locks()?;
            adoption::validate_workers(&record.workers, &pins::shim_census(root, &record.from)?)?;
            drop(locks);
            adopt(root, record)?;
        }
        Err(err) => return Err(err),
    }
    clear(root, record)?;
    Ok(switched)
}

fn transfer(root: &Path, record: &mut Journal, mut client: Client) -> io::Result<()> {
    if let Err(err) = record.write(root) {
        if pending(root)? {
            clear(root, record)?;
        }
        return Err(err);
    }
    let challenge = (|| {
        let reply = client.request_body(record.prepare_request()?, "prepared")?;
        if reply["result"] != "ready" {
            return Err(deferred("supervisor cannot quiesce live work"));
        }
        let nonce = ipc::field(&reply, "challenge");
        if reply["census"] != record.workers || !runtime::valid_id(nonce) {
            return Err(invalid("supervisor handoff challenge or census changed"));
        }
        record.validate_source(root)?;
        record.phase = Phase::Quiesced;
        record.write(root)?;
        Ok(nonce.to_owned())
    })();
    let challenge = match challenge {
        Ok(c) => c,
        Err(e) => {
            drop(client);
            // A failed sync may have left the prepare or the quiesced checkpoint.
            record.phase = load(root)?.phase;
            clear(root, record)?;
            return Err(e);
        }
    };

    if let Err(failure) = commit(root, record, client, &challenge) {
        if !pending(root)? {
            return Err(failure);
        }
        // Do not leave a retired source owner down merely because point() failed.
        if load(root)? == *record && !record.selected(root)? && recover(root, record, true).is_ok()
        {
            return Err(failure);
        }
        return Err(invalid(
            "incomplete live activation; retry swarm upgrade --activate",
        ));
    }
    Ok(())
}

fn commit(
    root: &Path,
    record: &mut Journal,
    mut client: Client,
    challenge: &str,
) -> io::Result<()> {
    client.request_body(
        json!({"op":"commit_adoption","transaction":record.transaction,"challenge":challenge}),
        "stopping",
    )?;
    bootstrap::wait_for_exit(&mut client)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while record.owner.alive()? {
        if Instant::now() >= deadline {
            return Err(deferred("waiting for retiring supervisor"));
        }
        thread::sleep(Duration::from_millis(25));
    }
    let custody = state_locks()?;
    record.validate_stage(root)?;
    if record.scope != Scope::current(root)? || record.selected(root)? {
        return Err(invalid("handoff authority changed before commit"));
    }
    adoption::validate_workers(&record.workers, &pins::shim_census(root, &record.from)?)?;
    owner_file(&root.join("effects").join(&record.to), true)?.sync_all()?;
    File::open(root.join("effects"))?.sync_all()?;
    point(
        root,
        Route {
            active: record.to.clone(),
            previous: Some(record.from.clone()),
            held: record.held.clone(),
        },
    )?;
    drop(custody);
    adopt(root, record)?;
    clear(root, record)
}

pub(super) fn activate(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<u8> {
    let current = route(root)?;
    if opts.step != "activate"
        || opts.carry
        || release_path(root, &current.active)?.join("swarm") != exe
        || carry::pending(&root.join(carry::MANIFEST))?
        || super::go_cutover::Binding::open(root)?.is_some()
    {
        return Err(invalid("ineligible live handoff request"));
    }
    let path = fs::read_link(root.join("current"))?;
    let retained = pending(root)?;
    let (from, to, switched) = if retained {
        let journal = read_journal(root)?;
        let switched = journal.committed(&current, &path)?;
        release_path(root, &journal.from)?;
        release_path(root, &journal.to)?;
        (journal.from, journal.to, switched)
    } else {
        let stage: Stage = serde_json::from_value(value(&root.join("staged.json"))?)?;
        if !super::matches_route(&stage, &current, &path) {
            return Err(invalid("no stage for the active release"));
        }
        if stage.downgrade
            || current.held.as_deref() == Some(stage.to.rsplit_once('-').map_or("", |v| v.0))
        {
            return Err(deferred(
                "live switch cannot activate a downgrade or held release",
            ));
        }
        (stage.from, stage.to, false)
    };
    if !retained {
        approved(root, &from, &to)?;
        startup::preflight(root)?;
    } else if switched && !pair::verify_committed(root, &from, &to)? {
        return Err(invalid("committed handoff release proof changed"));
    }
    let _gate = pins::barrier(root)?;
    // Preserve the legacy fence even if the last worker exits with the old supervisor.
    let _writers = pins::shared(&root.join("writers.lock"), false)?;
    let record = if retained {
        let mut record = load(root)?;
        if record.from != from || record.to != to || record.selected(root)? != switched {
            return Err(invalid("handoff transaction changed"));
        }
        if !recover(root, &mut record, switched)? {
            return Err(deferred("source recovered; retry activation"));
        }
        record
    } else {
        let scope = Scope::current(root)?;
        let client = dial()?;
        let owner = peer(&client, &scope.endpoint)?;
        let workers = pins::census(root, &from)?;
        check_owner(&workers, &scope.endpoint, &from, &owner)?;
        let mut record = Journal {
            transaction: runtime::random_id()?,
            from,
            to,
            original: path,
            held: current.held,
            phase: Phase::Prepared,
            controller: Process::current()?,
            owner,
            socket: socket_identity()?,
            scope,
            workers: workers["workers"].clone(),
        };
        record.validate_source(root)?;
        transfer(root, &mut record, client)?;
        record
    };
    report(
        root,
        opts,
        record.from.rsplit_once('-').unwrap().0,
        "activated",
        &record.to,
        record.to.rsplit_once('-').unwrap().0,
    )
}

#[cfg(test)]
mod tests;
