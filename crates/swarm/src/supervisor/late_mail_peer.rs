//! Kernel peer and process custody for a late mailbox.
use super::runtime;
use crate::ipc::{Client, field};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Instant;

pub(crate) const CAP: &str = "late-worker-mail-v1";
pub(crate) const ROUTE_ENV: &str = "SWARM_LATE_MAIL_ROUTE";
const OWNER: &str = ".rust-late-mail-owner-v1.json";
const LOCK: &str = ".rust-state-writer.lock";

fn refused() -> io::Error {
    io::Error::other("late mailbox process or supervisor custody is unproved")
}

pub(crate) fn socket_identity(socket: &Path) -> io::Result<[u64; 2]> {
    let meta = fs::symlink_metadata(socket)?;
    if !socket.is_absolute()
        || !meta.file_type().is_socket()
        || meta.uid() != runtime::uid()
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
        || socket.parent().is_none_or(|parent| {
            parent.canonicalize().as_deref().ok() != Some(parent)
                || !runtime::trusted_ancestors(socket).unwrap_or(false)
        })
    {
        return Err(refused());
    }
    Ok([meta.dev(), meta.ino()])
}

pub(crate) fn route(root: &Path, socket: &Path) -> io::Result<Value> {
    let meta = fs::symlink_metadata(root)?;
    let socket = socket
        .parent()
        .ok_or_else(refused)?
        .canonicalize()?
        .join(socket.file_name().ok_or_else(refused)?);
    if root.canonicalize()? != root
        || !meta.is_dir()
        || meta.uid() != runtime::uid()
        || meta.mode() & 0o077 != 0
        || !runtime::trusted_ancestors(root)?
    {
        return Err(refused());
    }
    socket_identity(&socket)?;
    Ok(json!({"root":root,"identity":[meta.dev(),meta.ino()],
        "endpoint":super::endpoint(root),"socket":socket}))
}

pub(super) fn register(root: &Path, socket: &Path) -> io::Result<Value> {
    let route = route(root, socket)?;
    let pid = std::process::id();
    let lock = runtime::held_lock_identity(&root.join(LOCK))?.ok_or_else(refused)?;
    let socket = Path::new(field(&route, "socket"));
    runtime::write_json(
        &root.join(OWNER),
        &json!({
            "route":route,"pid":pid,"birth":runtime::birth(pid)?,
            "socket":socket_identity(socket)?,"lock":lock
        }),
    )?;
    Ok(route)
}

pub(crate) fn connect(pin: &Value, deadline: Instant) -> io::Result<Client> {
    connect_with(pin, &[CAP], deadline)
}

pub(crate) fn connect_with(pin: &Value, caps: &[&str], deadline: Instant) -> io::Result<Client> {
    let root = Path::new(field(pin, "root"));
    let socket = Path::new(field(pin, "socket"));
    if route(root, socket)? != *pin {
        return Err(refused());
    }
    let client = Client::dial_before(socket, caps, deadline)?;
    verify_owner(&client, pin)?;
    Ok(client)
}

pub(crate) fn verify_owner(client: &Client, pin: &Value) -> io::Result<()> {
    let root = Path::new(field(pin, "root"));
    let socket = Path::new(field(pin, "socket"));
    let owner = runtime::read_json(&root.join(OWNER))?;
    let pid = peer(client.stream())?;
    if !client.supports(CAP)
        || client.endpoint() != field(pin, "endpoint")
        || client.late_route() != pin
        || owner["route"] != *pin
        || owner["pid"] != pid
        || owner["birth"] != runtime::birth(pid)?
        || owner["socket"] != json!(socket_identity(socket)?)
        || owner["lock"]
            != json!(runtime::held_lock_identity(&root.join(LOCK))?.ok_or_else(refused)?)
        || runtime::read_json(&root.join(OWNER))? != owner
        || route(root, socket)? != *pin
    {
        return Err(refused());
    }
    Ok(())
}

pub(crate) fn peer(stream: &UnixStream) -> io::Result<u32> {
    let pid = runtime::peer_pid(stream)?;
    if runtime::peer_uid(stream)? != runtime::uid() || pid <= 1 || pid > i32::MAX as u32 {
        return Err(refused());
    }
    Ok(pid)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Process {
    pid: u32,
    birth: u64,
    parent: u32,
    session: u32,
    tty: u32,
}

pub(crate) fn snapshot(pid: u32) -> io::Result<Process> {
    if !(2..=i32::MAX as u32).contains(&pid) {
        return Err(refused());
    }
    snapshot_live(pid)
}

#[cfg(target_os = "macos")]
fn snapshot_live(pid: u32) -> io::Result<Process> {
    let session = unsafe { libc::getsid(pid as i32) };
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let count = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if count != size {
        return Err(refused());
    }
    let info = unsafe { info.assume_init() };
    if session <= 0
        || unsafe { libc::getsid(pid as i32) } != session
        || info.pbi_pid != pid
        || info.pbi_status == libc::SZOMB
        || [info.pbi_uid, info.pbi_ruid, info.pbi_svuid] != [runtime::uid(); 3]
    {
        return Err(refused());
    }
    Ok(Process {
        pid,
        birth: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        parent: info.pbi_ppid,
        session: session as u32,
        tty: info.e_tdev,
    })
}

#[cfg(target_os = "linux")]
fn snapshot_live(pid: u32) -> io::Result<Process> {
    let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
    let read = || {
        let stat = fs::read_to_string(proc.join("stat"))?;
        let (_, stat) = stat.rsplit_once(") ").ok_or_else(refused)?;
        let fields: Vec<_> = stat.split_whitespace().collect();
        if !fields
            .first()
            .is_some_and(|state| !matches!(*state, "Z" | "X" | "x"))
        {
            return Err(refused());
        }
        let number = |index: usize| {
            fields
                .get(index)
                .and_then(|v| v.parse::<i64>().ok())
                .ok_or_else(refused)
        };
        Ok(Process {
            pid,
            birth: number(19)? as u64,
            parent: number(1)? as u32,
            session: number(3)? as u32,
            tty: number(4)? as u32,
        })
    };
    let first = read()?;
    let status = fs::read_to_string(proc.join("status"))?;
    let uids: Vec<_> = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .ok_or_else(refused)?
        .split_whitespace()
        .collect();
    if uids.len() != 4
        || !uids
            .iter()
            .all(|uid| uid.parse::<u32>().ok() == Some(runtime::uid()))
        || first != read()?
    {
        return Err(refused());
    }
    Ok(first)
}

pub(crate) fn verify(worker: &Value, caller: Option<u32>) -> io::Result<()> {
    let checkout = Path::new(field(worker, "checkout"));
    let physical = checkout.metadata()?;
    if checkout.canonicalize()? != checkout
        || !physical.is_dir()
        || worker["checkout_identity"] != json!([physical.dev(), physical.ino()])
    {
        return Err(refused());
    }
    let shim: [u64; 2] = serde_json::from_value(worker["shim"].clone())?;
    let direct: Process = serde_json::from_value(worker["process"].clone())?;
    let shim_pid = u32::try_from(shim[0]).map_err(|_| refused())?;
    if direct.parent != shim_pid
        || direct.session != direct.pid
        || matches!(direct.tty, 0 | u32::MAX)
        || snapshot(direct.pid)? != direct
        || snapshot(shim_pid)?.birth != shim[1]
    {
        return Err(refused());
    }
    if let Some(mut pid) = caller {
        let mut walk = Vec::new();
        while pid != direct.pid {
            if walk.len() >= 32 {
                return Err(refused());
            }
            let process = snapshot(pid)?;
            if process.session != direct.session || process.tty != direct.tty || process.parent <= 1
            {
                return Err(refused());
            }
            pid = process.parent;
            walk.push(process);
        }
        for process in walk.iter().rev() {
            if snapshot(process.pid)? != *process {
                return Err(refused());
            }
        }
        if snapshot(direct.pid)? != direct || snapshot(shim_pid)?.birth != shim[1] {
            return Err(refused());
        }
    }
    Ok(())
}
