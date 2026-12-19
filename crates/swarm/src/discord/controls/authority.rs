//! Local proof of a live Gateway. No inbox, network lookup or manager lock in the permit path.
use super::{State, stale};
use crate::{
    discord::connect_available,
    ipc::guarded::Guard,
    socket::{DeadlineReader, DeadlineWriter},
    supervisor::{late_mail_peer, runtime},
};
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;
use std::{
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

const SOCKET: &str = "control.sock";
const TIMEOUT: Duration = Duration::from_millis(250);

fn request(
    place: &Path,
    packet: &Value,
    expected: Option<(u32, u64)>,
    end: Instant,
) -> io::Result<()> {
    let path = place.canonicalize()?.join(SOCKET);
    let identity = late_mail_peer::socket_identity(&path)?;
    let socket = connect_available(&path)?;
    let pid = late_mail_peer::peer(&socket)?;
    let birth = runtime::birth(pid)?;
    if expected.is_some_and(|owner| owner != (pid, birth)) {
        return Err(stale());
    }
    if expected.is_none() && pid != std::process::id() {
        // Darwin enumerates every process for an external lease check. Do that before
        // opening the short-lived authorization exchange, then pin the verified peer.
        drop(socket);
        super::registration::service_lease(place, pid)?;
        return request(place, packet, Some((pid, birth)), Instant::now() + TIMEOUT);
    }
    let body = serde_json::to_vec(packet)?;
    if body.len() > 2048 {
        return Err(stale());
    }
    DeadlineWriter(&socket, end).write_all(&body)?;
    socket.shutdown(Shutdown::Write)?;
    let mut response = Vec::new();
    DeadlineReader(&socket, end)
        .take(2)
        .read_to_end(&mut response)?;
    if response != b"y"
        || Instant::now() >= end
        || runtime::birth(pid)? != birth
        || late_mail_peer::socket_identity(&path)? != identity
    {
        return Err(stale());
    }
    Ok(())
}

pub(crate) fn authorize_control_start(place: &Path, guard: &Guard, hash: &str) -> io::Result<()> {
    if guard.voice.is_some() {
        return Err(stale());
    }
    let end = Instant::now() + guard.deadline.remaining()?.min(TIMEOUT);
    request(
        place,
        &json!({"launch":guard,"hash":hash}),
        Some((guard.connector_pid, guard.connector_birth)),
        end,
    )
}

pub(super) fn live(place: &Path, generation: &str) -> io::Result<()> {
    request(
        place,
        &json!({"active":generation}),
        None,
        Instant::now() + TIMEOUT,
    )
}

pub(in crate::discord) fn verify_selected(scope: &Value, input: &Value) -> io::Result<()> {
    let slot = scope["discussion_slot"]
        .as_str()
        .filter(|slot| matches!(*slot, "claude" | "codex"))
        .ok_or_else(stale)?;
    let generation = scope["control_generation"].as_str().ok_or_else(stale)?;
    let dir = Path::new(scope["call_place"].as_str().ok_or_else(stale)?);
    let origin = &input["composer"]["origin"];
    let source = crate::ipc::field(input, "source_id");
    // A verified live transcript is independent of an outstanding edit to a text card.
    let speech = crate::discord::call_origin::key(source)
        && origin["request_id"] == source
        && origin["voice"]["target"]["slot"] == slot
        && origin["voice"]["target"]["registration"] == generation
        && origin["decision"].is_null()
        && input["worker_wake"].is_null();
    request(
        dir,
        &json!({"active":generation,"discussion":slot,"speech":speech}),
        None,
        Instant::now() + TIMEOUT,
    )
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "selected discussion awaiting verified history",
        )
    })
}

struct Intent {
    epoch: u64,
    guard: Guard,
    hash: String,
    supervisor: (u32, u64),
}

#[derive(Default)]
pub(super) struct Permit(Mutex<Option<Intent>>);

impl Permit {
    pub(super) fn issue(
        &self,
        epoch: u64,
        guard: &Guard,
        hash: &str,
        peer: &UnixStream,
    ) -> io::Result<()> {
        let pid = late_mail_peer::peer(peer)?;
        let mut ticket = self.0.lock().map_err(|_| stale())?;
        if ticket.is_some() {
            return Err(stale());
        }
        *ticket = Some(Intent {
            epoch,
            guard: guard.clone(),
            hash: hash.to_owned(),
            supervisor: (pid, runtime::birth(pid)?),
        });
        Ok(())
    }

    pub(super) fn clear(&self) {
        if let Ok(mut pending) = self.0.lock() {
            pending.take();
        }
    }

    fn consume(&self, state: &State, packet: &Value, supervisor: (u32, u64)) -> bool {
        let Ok(mut pending) = self.0.lock() else {
            return false;
        };
        let Some(ticket) = pending.as_ref() else {
            return false;
        };
        if ticket.supervisor != supervisor
            || ticket.guard.deadline.remaining().is_err()
            || *packet != json!({"launch":ticket.guard,"hash":ticket.hash})
            || !state.current(ticket.epoch, &ticket.guard.generation)
        {
            return false;
        }
        pending.take();
        true
    }
}

pub(super) struct Listener {
    socket: UnixListener,
    path: PathBuf,
    identity: [u64; 2],
    lease: fs::File,
}

impl Listener {
    pub(super) fn open(dir: &Path, lease: &fs::File) -> io::Result<Self> {
        let path = dir.canonicalize()?.join(SOCKET);
        runtime::reclaim_socket(&path)?;
        let socket = runtime::bind(&path)?;
        socket.set_nonblocking(true)?;
        let identity = late_mail_peer::socket_identity(&path)?;
        Ok(Self {
            socket,
            path,
            identity,
            lease: lease.try_clone()?,
        })
    }
    pub(super) fn serve(self, state: Arc<State>) {
        while !state.stopped.load(Ordering::Acquire) {
            match self.socket.accept() {
                Ok((stream, _)) => {
                    let _ = self.answer(&state, stream);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::park_timeout(Duration::from_millis(8))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                _ => break,
            }
        }
    }
    fn answer(&self, state: &State, stream: UnixStream) -> io::Result<()> {
        let end = Instant::now() + Duration::from_millis(60);
        let pid = late_mail_peer::peer(&stream)?;
        let mut body = Vec::new();
        DeadlineReader(&stream, end)
            .take(2049)
            .read_to_end(&mut body)?;
        let held = self.lease.metadata()?;
        let current = super::super::config::open_owner_file(&state.place.dir.join("bridge.lock"))?
            .metadata()?;
        if body.len() > 2048
            || late_mail_peer::socket_identity(&self.path)? != self.identity
            || (held.dev(), held.ino()) != (current.dev(), current.ino())
        {
            return Err(stale());
        }
        let packet: Value = serde_json::from_slice(&body)?;
        let allow = if packet == json!({"active":state.registration.generation}) {
            let epoch = state.gateway.epoch.load(Ordering::Acquire);
            state.current(epoch, &state.registration.generation)
        } else if let Some(slot) = packet["discussion"].as_str() {
            let epoch = state.gateway.epoch.load(Ordering::Acquire);
            let speech = packet["speech"] == true;
            packet
                == json!({"active":state.registration.generation,"discussion":slot,"speech":speech})
                && state.current(epoch, &state.registration.generation)
                && state.gateway.ready()
                && state.slots.get().is_some_and(|slots| {
                    slots
                        .writer(slot)
                        .is_ok_and(|writer| writer.history_ready(speech))
                })
        } else {
            state
                .permit
                .consume(state, &packet, (pid, runtime::birth(pid)?))
        };
        if allow {
            DeadlineWriter(&stream, end).write_all(b"y")?;
        }
        Ok(())
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if late_mail_peer::socket_identity(&self.path).ok() == Some(self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
