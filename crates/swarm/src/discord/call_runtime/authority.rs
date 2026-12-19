//! The stop socket belongs to the connector, even between Gateway sessions.
use super::{
    AUTH_TIMEOUT, CALL_SOCKET, Config, Continuity, DeadlineReader, VoiceControl, invalid, runtime,
};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

type Request = (Instant, UnixStream, Value);

struct Route {
    command: Option<VoiceControl>,
    turns: mpsc::SyncSender<Request>,
}

#[derive(Default)]
pub(in crate::discord) struct Link {
    socket: Mutex<Option<Pin>>,
    route: Mutex<Option<Route>>,
}

pub(in crate::discord) struct Authority {
    link: Arc<Link>,
    owner: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, PartialEq)]
pub(super) struct Pin {
    path: PathBuf,
    pub id: [u64; 2],
}

impl Pin {
    pub(super) fn read(path: &Path) -> io::Result<Self> {
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.file_type().is_socket()
            || meta.mode() & 0o777 != 0o600
            || meta.uid() != runtime::uid()
            || meta.nlink() != 1
        {
            return Err(invalid("unsafe call authority socket"));
        }
        Ok(Self {
            path: path.to_owned(),
            id: [meta.dev(), meta.ino()],
        })
    }

    pub(super) fn current(&self) -> bool {
        Self::read(&self.path).is_ok_and(|pin| pin == *self)
    }
}

pub(in crate::discord) fn listen(
    cfg: &Config,
    dir: &Path,
    continuity: &Continuity,
) -> io::Result<Option<Authority>> {
    if !cfg.0["calls"].is_object() {
        return Ok(None);
    }
    match Authority::open(cfg, dir, continuity) {
        Ok(owner) => Ok(Some(owner)),
        Err(error) => {
            eprintln!(
                "discord: call authority unavailable ({:?}), continuing in text",
                error.kind()
            );
            Ok(None)
        }
    }
}

impl Authority {
    fn open(cfg: &Config, dir: &Path, continuity: &Continuity) -> io::Result<Self> {
        let path = dir.join(CALL_SOCKET);
        runtime::reclaim_socket(&path)?;
        let listener = runtime::bind(&path)?;
        listener.set_nonblocking(true)?;
        let pin = Pin::read(&path)?;
        let link = continuity.authority.clone();
        *link.socket.lock().unwrap() = Some(pin);
        let mut owner = Self {
            link: link.clone(),
            owner: None,
        };
        let installation = cfg.text("installation_id").to_owned();
        let continuity = continuity.clone();
        owner.owner = Some(thread::Builder::new().spawn(move || {
            while link.socket.lock().unwrap().is_some() {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = link.request(stream, &installation, &continuity);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::park_timeout(Duration::from_millis(5));
                    }
                    Err(_) => {
                        continuity.suspend();
                        break;
                    }
                }
            }
        })?);
        Ok(owner)
    }
}

impl Drop for Authority {
    fn drop(&mut self) {
        let socket = self.link.socket.lock().unwrap().take();
        if let Some(owner) = self.owner.take() {
            owner.thread().unpark();
            let _ = owner.join();
        }
        if let Some(pin) = socket
            && pin.current()
        {
            let _ = std::fs::remove_file(pin.path);
        }
    }
}

impl Link {
    fn request(
        &self,
        mut stream: UnixStream,
        installation: &str,
        continuity: &Continuity,
    ) -> io::Result<()> {
        let now = Instant::now();
        stream.set_write_timeout(Some(Duration::from_millis(10)))?;
        let mut bytes = Vec::new();
        DeadlineReader(&stream, now + Duration::from_millis(10))
            .take(2049)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 2048 {
            return Ok(());
        }
        let value: Value = serde_json::from_slice(&bytes)?;
        if value.as_object().is_some_and(|fields| fields.len() == 1)
            && !installation.is_empty()
            && value["stop"] == installation
        {
            continuity.suspend();
            if let Some(command) = self
                .route
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|route| route.command.as_ref())
            {
                command.revoke();
            }
            return stream.write_all(b"y");
        }
        let approved = {
            let route = self.route.lock().unwrap();
            let Some(route) = route.as_ref() else {
                return Ok(());
            };
            if value.get("voice_launch").is_none() {
                // Only the media owner can authorize a turn after draining queued helper faults.
                let _ = route.turns.try_send((now, stream, value));
                return Ok(());
            }
            route
                .command
                .as_ref()
                .is_some_and(|owner| owner.authorize(&value))
        };
        if approved {
            stream.write_all(b"y")?;
        }
        Ok(())
    }
}

pub(super) struct Endpoint {
    pub pin: Pin,
    turns: mpsc::Receiver<Request>,
    link: Arc<Link>,
    _standalone: Option<Authority>,
}

impl Endpoint {
    pub(super) fn attach(
        cfg: &Config,
        dir: &Path,
        continuity: &Continuity,
        command: Option<VoiceControl>,
    ) -> io::Result<Self> {
        let link = continuity.authority.clone();
        let standalone = if link.socket.lock().unwrap().is_none() {
            Some(Authority::open(cfg, dir, continuity)?)
        } else {
            None
        };
        let pin = link
            .socket
            .lock()
            .unwrap()
            .clone()
            .filter(|pin| pin.path == dir.join(CALL_SOCKET) && pin.current())
            .ok_or_else(|| invalid("call authority changed"))?;
        let (tx, turns) = mpsc::sync_channel(8);
        {
            let mut route = link.route.lock().unwrap();
            if route.is_some() {
                return Err(invalid("voice reader is already active"));
            }
            *route = Some(Route { command, turns: tx });
        }
        Ok(Self {
            pin,
            turns,
            link,
            _standalone: standalone,
        })
    }

    pub(super) fn pending(&self) -> Option<(UnixStream, Value)> {
        let (received, stream, value) = self.turns.try_recv().ok()?;
        (received.elapsed() < AUTH_TIMEOUT).then_some((stream, value))
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.link.route.lock().unwrap().take();
    }
}
