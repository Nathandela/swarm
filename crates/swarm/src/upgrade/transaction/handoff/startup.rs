//! The exclusive switch controller grants admission to exactly its own daemon child.
use super::super::{release_path, route};
use crate::{
    bootstrap, environment, ipc,
    socket::{DeadlineReader, DeadlineWriter},
    supervisor::{endpoint, runtime},
};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read},
    os::fd::{AsFd, OwnedFd},
    os::unix::{fs::FileTypeExt, net::UnixStream},
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

static EXPECTED: OnceLock<Value> = OnceLock::new();

pub(crate) fn expected_adoption() -> Option<&'static Value> {
    EXPECTED.get()
}

fn receive(pipe: &UnixStream, parent: u32) -> io::Result<Value> {
    if parent == 0
        || runtime::peer_pid(pipe)? != parent
        || runtime::peer_uid(pipe)? != runtime::uid()
    {
        return Err(io::Error::other("unverified daemon adoption controller"));
    }
    let mut reader = DeadlineReader(pipe, Instant::now() + Duration::from_secs(5));
    let grant = runtime::read_control(&mut reader)?;
    if grant["child"] != std::process::id()
        || !runtime::valid_id(ipc::field(&grant, "transaction"))
        || !grant["expected"].is_array()
        || reader.read(&mut [0])? != 0
    {
        return Err(io::Error::other("invalid daemon adoption grant"));
    }
    Ok(grant)
}

pub(crate) fn admit(root: &Path) -> io::Result<bool> {
    if !super::pending(root)? {
        return Ok(false);
    }
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    if !input.metadata()?.file_type().is_socket() {
        return Err(io::Error::from(io::ErrorKind::WouldBlock));
    }
    let pipe = UnixStream::from(OwnedFd::from(input));
    // SAFETY: getppid has no arguments and reads the process's current parent.
    let parent = unsafe { libc::getppid() } as u32;
    let mut grant = receive(&pipe, parent)?;
    if !bootstrap::prepared_environment(&ipc::state_path()?.canonicalize()?)? {
        return Err(io::Error::other("daemon adoption environment changed"));
    }
    super::validate_start(
        root,
        ipc::field(&grant, "transaction"),
        parent,
        &grant["expected"],
    )?;
    EXPECTED
        .set(grant["expected"].take())
        .map_err(|_| io::Error::other("daemon adoption already consumed"))?;
    Ok(true)
}

fn prepare(root: &Path) -> io::Result<Command> {
    let state = ipc::state_path()?.canonicalize()?;
    let saved = environment::restore(&state)?;
    let slot = release_path(root, &route(root)?.active)?;
    bootstrap::command(
        &slot.join("swarm"),
        &ipc::socket_path()?,
        &state,
        Some(saved),
        None,
    )
}

pub(super) fn preflight(root: &Path) -> io::Result<()> {
    prepare(root).map(drop)
}

pub(super) fn start(root: &Path, txid: &str, expected: &Value) -> io::Result<()> {
    let socket = ipc::socket_path()?;
    let owner = endpoint(&ipc::state_path()?.canonicalize()?);
    let active = route(root)?.active;
    let (version, _) = active.rsplit_once('-').expect("validated release slot");
    let (controller, daemon) = UnixStream::pair()?;
    let mut child = prepare(root)?
        .stdin(Stdio::from(OwnedFd::from(daemon)))
        .spawn()?;
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(12);
    let result = (|| {
        runtime::write_control(
            &mut DeadlineWriter(&controller, deadline),
            &json!({"child":pid, "transaction":txid, "expected":expected}),
        )?;
        controller.shutdown(std::net::Shutdown::Write)?;
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(io::Error::other(format!("adopting daemon exited {status}")));
            }
            if let Ok(client) = ipc::Client::dial_before(&socket, &[], deadline) {
                if client.endpoint() != owner
                    || client.build_version() != version
                    || runtime::peer_pid(client.stream())? != pid
                {
                    return Err(io::Error::other("unexpected owner during daemon adoption"));
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "daemon adoption not confirmed",
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    })();
    // A timeout does not authorize killing a daemon that may already hold the state.
    thread::spawn(move || {
        let _ = child.wait();
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adoption_is_bound_to_peer_and_child_and_consumed_once() {
        let pid = std::process::id();
        let grant = json!({"child":pid,"transaction":"a".repeat(24),"expected":[]});
        let send = |message: &Value, copies: usize| {
            let (mut controller, daemon) = UnixStream::pair().unwrap();
            for _ in 0..copies {
                runtime::write_control(&mut controller, message).unwrap();
            }
            controller.shutdown(std::net::Shutdown::Write).unwrap();
            (controller, daemon)
        };
        let (_peer, pipe) = send(&grant, 1);
        assert!(receive(&pipe, pid + 1).is_err());
        assert_eq!(receive(&pipe, pid).unwrap(), grant);
        assert!(receive(&pipe, pid).is_err());

        let (_peer, pipe) = send(&grant, 2);
        assert!(receive(&pipe, pid).is_err());
        let mut other = grant;
        other["child"] = json!(pid + 1);
        let (_peer, pipe) = send(&other, 1);
        assert!(receive(&pipe, pid).is_err());
    }
}
