//! The call and media gate stays on the Gateway owner while native and speech I/O run separately.
use super::{
    call_floor::{FRAME_BYTES, Floor, Utterance, authorized_words},
    call_helper::Helper,
    call_media::{Event, Media},
    call_origin,
    call_room::{Admission, Change, Continuity, Room},
    call_speech,
    config::{Config, invalid, load_token},
    controls::callbacks::Callbacks,
    gateway,
};
use crate::{socket::DeadlineReader, supervisor::runtime};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};

mod authority;
mod command;
pub(super) use authority::{Link, listen};
use call_speech::quiescent;
use command::Phase;
pub(super) use command::{VoiceControl, VoiceStart};

const FRAME: Duration = Duration::from_millis(20);
const AUTH_TIMEOUT: Duration = Duration::from_millis(150);
pub(super) const WITHDRAWN: &str = "voice cutover lacked current room authority";
const CALL_SOCKET: &str = "call-auth.sock";
const WAITING: u8 = 1;
const ACTIVE: u8 = 2;
const SUSPENDED: u8 = 3;
const UNAVAILABLE: u8 = 4;

pub(super) enum Readout {
    Acknowledge(Value),
    Publication(String, Value, String),
}

const ACK_WINDOW: Duration = Duration::from_millis(1500);
const ACCEPTED: &str = "Request accepted.";

#[derive(Default)]
pub(super) struct Readouts(Mutex<Queue>);

#[derive(Default)]
struct Queue {
    active: Option<(String, u64)>,
    turns: BTreeMap<u64, Value>,
    pending: VecDeque<(Instant, Readout)>,
}

impl Queue {
    fn matches(&self, coordinate: &Value) -> bool {
        coordinate["voice"]["turn_id"]
            .as_u64()
            .and_then(|turn| self.turns.get(&turn))
            == Some(coordinate)
    }
}

impl Readouts {
    fn bind(&self, active: Option<(String, u64)>) {
        let mut queue = self.0.lock().unwrap();
        queue.pending.clear();
        queue.turns.clear();
        queue.active = active;
    }

    fn register(&self, origin: &Value) {
        let mut state = self.0.lock().unwrap();
        let voice = &origin["voice"];
        if let Some(turn) = voice["turn_id"]
            .as_u64()
            .filter(|turn| (1..=256).contains(turn))
            && state.active.as_ref().is_some_and(|(id, generation)| {
                voice["call_id"] == *id && voice["generation"] == *generation
            })
        {
            state
                .turns
                .entry(turn)
                .or_insert_with(|| live_coordinate(origin));
        }
    }

    fn matches(&self, coordinate: &Value) -> bool {
        self.0.lock().unwrap().matches(coordinate)
    }

    pub(super) fn superseded(&self, origin: &Value) -> bool {
        let Some(id) = origin["voice"]["call_id"]
            .as_str()
            .filter(|id| !id.is_empty())
        else {
            return false;
        };
        let Some(generation) = origin["voice"]["generation"].as_u64() else {
            return false;
        };
        self.0
            .lock()
            .unwrap()
            .active
            .as_ref()
            .is_none_or(|(current, epoch)| current != id || *epoch != generation)
    }

    pub(super) fn try_send(&self, readout: Readout) -> Result<(), ()> {
        let mut state = self.0.lock().unwrap();
        let origin = match &readout {
            Readout::Acknowledge(origin) | Readout::Publication(_, origin, _) => origin,
        };
        if !state.matches(origin) {
            return Err(());
        }
        let queue = &mut state.pending;
        match readout {
            Readout::Acknowledge(_) if !queue.is_empty() => return Err(()),
            // A result always outranks a queued acknowledgement.
            Readout::Publication(..) => {
                queue.retain(|(_, item)| matches!(item, Readout::Publication(..)))
            }
            _ => {}
        }
        if queue.len() >= 8 {
            return Err(());
        }
        queue.push_back((Instant::now(), readout));
        Ok(())
    }

    fn interrupt(&self, through: Instant) {
        self.0
            .lock()
            .unwrap()
            .pending
            .retain(|(at, _)| *at > through);
    }

    fn next(&self, renders: &'static AtomicU8) -> Option<(Permit, Instant, Readout)> {
        let mut state = self.0.lock().unwrap();
        let queue = &mut state.pending;
        queue.front()?;
        // A cancelled renderer can still own its permit until its socket closes.
        let permit = Permit::take(renders)?;
        let (issued, event) = queue.pop_front()?;
        Some((permit, issued, event))
    }
}

// One active and one retiring request per transport, including across Gateway replacement.
static TRANSCRIPTS: AtomicU8 = AtomicU8::new(0);
static RENDERS: AtomicU8 = AtomicU8::new(0);
static AUDIENCE_CHECKS: AtomicU8 = AtomicU8::new(0);

pub(super) struct Permit(&'static AtomicU8);

impl Permit {
    pub(super) fn take(count: &'static AtomicU8) -> Option<Self> {
        count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 2).then_some(n + 1)
            })
            .ok()
            .map(|_| Self(count))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

pub(super) enum Ingress {
    Discord(Value),
    Transcript(Value, String),
}

pub(super) struct Driver {
    pub(super) inbound: mpsc::Receiver<io::Result<Ingress>>,
    pub(super) sequence: Arc<AtomicU64>,
    pub(super) readout: Arc<Readouts>,
    stop: Arc<AtomicBool>,
    status: Arc<AtomicU8>,
    command: Option<VoiceControl>,
    adoption: Option<(Config, Arc<OnceLock<Value>>)>,
    pub(super) discussion_ready: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Copy)]
struct Backends {
    personal: fn(&Config) -> bool,
    audience: fn(&Config, &super::call_team::Scope, &[String]) -> bool,
    transcribe: fn(&call_speech::Transcriber, &str, &[u8]) -> io::Result<String>,
    live: bool,
    render: fn(&call_speech::RenderCancel, &str, &str) -> io::Result<Vec<u8>>,
}

impl Default for Backends {
    fn default() -> Self {
        Self {
            personal: command::permissions,
            audience: |cfg, scope, speakers| {
                super::rest::Discord::connect(cfg)
                    .and_then(|api| {
                        scope.verify_audience(speakers, |path| super::guild::lookup(&api, path))
                    })
                    .unwrap_or(false)
            },
            transcribe: call_speech::transcribe,
            live: !cfg!(test),
            render: call_speech::render,
        }
    }
}

impl Driver {
    pub(super) fn disconnected(&self) -> bool {
        self.join
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }
    pub(super) fn adopt_personal_scope(&self, scope: Value) -> io::Result<()> {
        let (cfg, pending) = self
            .adoption
            .as_ref()
            .ok_or_else(|| invalid("no automatic discussion awaiting adoption"))?;
        if scope["installation_id"] != cfg.text("installation_id")
            || scope["application_id"] != cfg.text("application_id")
            || scope["owner_id"] != cfg.text("owner_id")
            || scope["channel_id"] != cfg.text("dm_channel_id")
            || scope["supervisor_socket"] != cfg.text("daemon_socket")
            || !scope["guild_id"].is_null()
            || !scope["discussion_slot"].is_null()
            || scope["launch"]["manager"]["conversation_id"]
                != format!(
                    "discord-teammate-{}",
                    super::controls::slots::discussion(cfg)?
                )
        {
            return Err(invalid(
                "automatic discussion is outside the enrolled owner DM",
            ));
        }
        pending
            .set(scope)
            .map_err(|_| invalid("automatic discussion was already bound"))
    }

    pub(super) fn start(
        socket: gateway::Connection,
        cursor: gateway::Cursor,
        cfg: &Config,
        dir: &Path,
        scope: Option<Value>,
        continuity: &Continuity,
    ) -> Self {
        Self::start_with(
            socket,
            cursor,
            cfg,
            dir,
            scope,
            Backends::default(),
            continuity,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn start_with_controls(
        socket: gateway::Connection,
        cursor: gateway::Cursor,
        cfg: &Config,
        dir: &Path,
        scope: Option<Value>,
        continuity: &Continuity,
        voice: VoiceControl,
        callbacks: Option<Arc<Callbacks>>,
    ) -> Self {
        Self::run(
            socket,
            cursor,
            cfg,
            dir,
            scope,
            Backends::default(),
            continuity,
            Some(voice),
            callbacks,
        )
    }

    fn start_with(
        socket: gateway::Connection,
        cursor: gateway::Cursor,
        cfg: &Config,
        dir: &Path,
        scope: Option<Value>,
        backends: Backends,
        continuity: &Continuity,
    ) -> Self {
        Self::run(
            socket, cursor, cfg, dir, scope, backends, continuity, None, None,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn run(
        socket: gateway::Connection,
        cursor: gateway::Cursor,
        cfg: &Config,
        dir: &Path,
        scope: Option<Value>,
        backends: Backends,
        continuity: &Continuity,
        voice: Option<VoiceControl>,
        callbacks: Option<Arc<Callbacks>>,
    ) -> Self {
        let admission = continuity.connect();
        let (events, inbound) = mpsc::sync_channel(128);
        let epoch = voice.as_ref().map_or(0, VoiceControl::epoch);
        let command = voice
            .clone()
            .filter(|_| cfg.0["calls"]["mode"] == "personal-command");
        let adoption = (voice.is_some() && scope.is_none() && cfg.0["calls"]["mode"] == "personal")
            .then(|| Arc::new(OnceLock::<Value>::new()));
        let readout = voice
            .as_ref()
            .map(VoiceControl::readout)
            .unwrap_or_default();
        let publications = readout.clone();
        let sequence = Arc::new(AtomicU64::new(cursor.sequence()));
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(AtomicU8::new(UNAVAILABLE));
        let discussion_ready = Arc::new(AtomicBool::new(false));
        let runtime = cfg.0["calls"]
            .is_object()
            .then(|| {
                if cfg.0["calls"]["mode"] == "team" && !cursor.team_membership_events {
                    return Err(invalid("Discord denied team membership events"));
                }
                let scope = if command.is_some() || adoption.is_some() {
                    Value::Null
                } else {
                    scope.ok_or_else(|| invalid("calls require the qualified native discussion"))?
                };
                Calls::open(
                    cfg,
                    dir,
                    scope,
                    status.clone(),
                    backends,
                    admission,
                    voice.clone(),
                )
            })
            .and_then(|result| match result {
                Ok(calls) => Some(calls),
                Err(err) => {
                    eprintln!("discord: calls unavailable ({err}); continuing in text");
                    None
                }
            });
        if continuity.suspended() {
            status.store(SUSPENDED, Ordering::Release);
        }
        let guild_mode = cfg.text("mode") != "personal";
        let join = {
            let stop = stop.clone();
            let sequence = sequence.clone();
            let discussion_ready = discussion_ready.clone();
            let adoption = adoption.clone();
            Some(thread::spawn(move || {
                let mut socket = socket;
                let mut cursor = cursor;
                let mut calls = runtime;
                let result = (|| {
                    while !stop.load(Ordering::Acquire) {
                        if let Some(event) = cursor.event(&mut socket)? {
                            sequence.store(cursor.sequence(), Ordering::Release);
                            let handled = if event["t"] == "INTERACTION_CREATE" {
                                if let Some(callbacks) = &callbacks {
                                    callbacks.dispatch(&event);
                                }
                                true
                            } else if let Some(calls) = &mut calls {
                                calls.event(&event, &mut socket)?
                            } else {
                                false
                            };
                            if !handled
                                && (matches!(
                                    event["t"].as_str(),
                                    Some(
                                        "MESSAGE_CREATE"
                                            | "MESSAGE_UPDATE"
                                            | "MESSAGE_DELETE"
                                            | "MESSAGE_DELETE_BULK"
                                    )
                                ) || guild_mode
                                    && matches!(
                                        event["t"].as_str(),
                                        Some(
                                            "CHANNEL_UPDATE"
                                                | "CHANNEL_DELETE"
                                                | "THREAD_CREATE"
                                                | "THREAD_UPDATE"
                                                | "THREAD_DELETE"
                                                | "THREAD_MEMBERS_UPDATE"
                                                | "THREAD_MEMBER_UPDATE"
                                                | "GUILD_UPDATE"
                                                | "GUILD_DELETE"
                                                | "GUILD_MEMBER_UPDATE"
                                                | "GUILD_MEMBER_REMOVE"
                                                | "GUILD_ROLE_UPDATE"
                                                | "GUILD_ROLE_DELETE"
                                        )
                                    ))
                            {
                                send_ingress(&events, Ingress::Discord(event))?;
                            }
                        }
                        if let Some(calls) = &mut calls {
                            if calls.scope.is_null()
                                && let Some(scope) = adoption.as_deref().and_then(OnceLock::get)
                            {
                                calls.scope = scope.clone();
                            }
                            calls.tick(&mut socket, &events, &publications, &discussion_ready)?;
                        }
                    }
                    Ok(())
                })();
                if let Some(voice) = voice {
                    voice.disconnect(epoch);
                }
                if let Some(callbacks) = callbacks {
                    callbacks.cancel();
                }
                if let Some(calls) = &mut calls {
                    let _ = calls.end(&mut socket);
                }
                drop(calls);
                let _ = socket.close(None);
                if let Err(err) = result {
                    let _ = events.try_send(Err(err));
                }
            }))
        };
        Self {
            inbound,
            sequence,
            readout,
            stop,
            status,
            command,
            adoption: adoption.map(|pending| (cfg.clone(), pending)),
            discussion_ready,
            join,
        }
    }

    pub(super) fn status(&self) -> &'static str {
        if let Some(command) = &self.command {
            return command.status();
        }
        match self.status.load(Ordering::Acquire) {
            WAITING => "waiting",
            ACTIVE => "active",
            SUSPENDED => "suspended",
            _ => "unavailable",
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn send_ingress(events: &mpsc::SyncSender<io::Result<Ingress>>, event: Ingress) -> io::Result<()> {
    events
        .try_send(Ok(event))
        .map_err(|_| invalid("Gateway receipt backlog requires history repair"))
}

struct Call {
    id: String,
    generation: u64,
    media: Media,
    floor: Floor,
    opened: Instant,
    ready: bool,
    next_turn: u64,
    speakers: Vec<String>,
    seen: BTreeSet<String>,
    publications: Arc<Readouts>,
    output: Output,
    input: Input,
    transcriber: call_speech::Transcriber,
    live: Option<super::call_live::Live>,
}

#[derive(Default)]
struct Input {
    sequence: u64,
    active: Option<u64>,
    waiting: Option<Utterance>,
}

impl Input {
    fn enqueue(&mut self, turn: Utterance, now: Instant) -> io::Result<Option<(u64, Utterance)>> {
        if now.saturating_duration_since(turn.last_voice) > Duration::from_secs(2)
            || self.waiting.is_some()
        {
            return Err(invalid("call transcription backlog expired or full"));
        }
        if self.active.is_some() {
            self.waiting = Some(turn);
            return Ok(None);
        }
        self.sequence += 1;
        self.active = Some(self.sequence);
        Ok(Some((self.sequence, turn)))
    }

    fn finish(&mut self, sequence: u64) -> bool {
        if self.active != Some(sequence) {
            return false;
        }
        self.active = None;
        true
    }
}

#[derive(Default)]
struct Output {
    epoch: u64,
    origin: Option<Value>,
    started: Option<Instant>,
    ack_until: Option<Instant>,
    play: Option<(Vec<u8>, usize, Instant)>,
    cancel: Option<Arc<call_speech::RenderCancel>>,
}

impl Output {
    fn cancel_through(&mut self, through: Instant) -> bool {
        if self.started.is_some_and(|start| start > through) {
            return false;
        }
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        self.epoch += 1;
        self.origin = None;
        self.play = None;
        self.started = None;
        self.ack_until = None;
        true
    }

    fn finish(&mut self, epoch: u64, audio: io::Result<Vec<u8>>, now: Instant) {
        if self.epoch != epoch || self.cancel.take().is_none() {
            return;
        }
        self.play = audio.ok().map(|pcm| (pcm, 0, now));
    }
}

impl Call {
    fn render(
        &mut self,
        (permit, issued, event): (Permit, Instant, Readout),
        now: Instant,
        key: &str,
        tx: &mpsc::Sender<Speech>,
        backends: Backends,
    ) {
        let (origin, text, deadline) = match event {
            Readout::Acknowledge(origin)
                if now < issued + ACK_WINDOW
                    && self.publications.matches(&origin)
                    && origin["voice"]["turn_id"] == self.next_turn =>
            {
                (origin, ACCEPTED.to_owned(), Some(issued + ACK_WINDOW))
            }
            Readout::Publication(nonce, origin, text)
                if self.publications.matches(&origin)
                    && self.seen.len() < 256
                    && self.seen.insert(nonce.clone()) =>
            {
                (origin, text, None)
            }
            _ => return,
        };
        if let Some(live) = &self.live
            && let Some(turn) = origin["voice"]["turn_id"].as_u64()
        {
            live.commentary(turn, &text);
        }
        let cancel = self.transcriber.renderer();
        self.output.origin = Some(origin);
        self.output.epoch += 1;
        self.output.started = Some(now);
        self.output.ack_until = deadline;
        self.output.cancel = Some(cancel.clone());
        let (generation, epoch) = (self.generation, self.output.epoch);
        let (key, tx) = (key.to_owned(), tx.clone());
        if cancel
            .clone()
            .spawn(permit, now + call_speech::RENDER_TIMEOUT, move || {
                let audio = if cancel.canceled() {
                    Err(invalid("call readout was withdrawn"))
                } else {
                    (backends.render)(&cancel, &key, &text)
                };
                Some((tx, Speech::Render(generation, epoch, audio)))
            })
            .is_err()
        {
            self.output.cancel_through(now);
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.transcriber.revoke();
        self.publications.bind(None);
        if let Some(live) = &self.live {
            live.cancel();
        }
        self.transcriber.shutdown();
        if let Some(cancel) = &self.output.cancel {
            cancel.cancel();
        }
    }
}

struct Calls {
    room: Room,
    guild: String,
    channel: String,
    bot: String,
    team_config: Option<Config>,
    audience: mpsc::Receiver<(u64, Instant, bool)>,
    audience_tx: mpsc::Sender<(u64, Instant, bool)>,
    checking: bool,
    last_check: Option<(u64, Instant)>,
    approved: Option<(u64, Instant)>,
    helper: Arc<Helper>,
    key: String,
    key_file: PathBuf,
    next_key_check: Instant,
    key_valid: bool,
    scope: Value,
    current: Option<Call>,
    auth: authority::Endpoint,
    command: Option<VoiceControl>,
    automatic: Option<(VoiceControl, u64)>,
    target: Option<VoiceStart>,
    tx: mpsc::Sender<Speech>,
    rx: mpsc::Receiver<Speech>,
    status: Arc<AtomicU8>,
    backends: Backends,
}

pub(super) enum Speech {
    Text(u64, u64, Utterance, io::Result<String>),
    Render(u64, u64, io::Result<Vec<u8>>),
}

impl Calls {
    fn open(
        cfg: &Config,
        dir: &Path,
        scope: Value,
        status: Arc<AtomicU8>,
        backends: Backends,
        admission: Admission,
        voice: Option<VoiceControl>,
    ) -> io::Result<Self> {
        let cfg_call = &cfg.0["calls"];
        let command = voice
            .clone()
            .filter(|_| cfg_call["mode"] == "personal-command");
        let team = super::call_team::Scope::from_config(cfg)?;
        if let Some(team) = &team {
            if scope["channel_id"] != team.thread || scope["guild_id"] != team.guild {
                return Err(invalid(
                    "team call scope differs from the enrolled discussion",
                ));
            }
        } else if cfg_call["mode"]
            != if command.is_some() {
                "personal-command"
            } else {
                "personal"
            }
            || command.is_some() && cfg.text("project_access") != "vm"
            || cfg_call["discussion_id"] != cfg.text("dm_channel_id")
            || !cfg_call["user_ids"].is_null()
            || cfg.text("mode") != "personal"
        {
            return Err(invalid(
                "call mode and linked discussion must match the installation",
            ));
        }
        let get = |k| cfg_call[k].as_str().unwrap_or_default();
        let guild = get("guild_id");
        let channel = get("room_id");
        let bot = cfg.text("application_id");
        let mut room = Room::new(guild, channel, cfg.text("owner_id"), bot, admission)?;
        if let Some(team) = team {
            room = room.team(team);
        } else if command.is_some() {
            room.command();
        }
        let team_config = room.is_team().then(|| cfg.clone());
        let helper = if get("helper_path").is_empty() {
            Helper::bundled()?
        } else {
            Helper::open(Path::new(get("helper_path")))?
        };
        let keys = Path::new(get("speech_state_dir"));
        if !keys.is_absolute() {
            return Err(invalid("configure an absolute speech credential directory"));
        }
        let key_file = keys.join("openai.key");
        let key = load_token(&key_file).map_err(|_| invalid("speech credential unavailable"))?;
        if !(1..=4096).contains(&key.len()) || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(invalid("speech credential is invalid"));
        }
        let helper = Arc::new(helper);
        let auth = authority::Endpoint::attach(cfg, dir, room.continuity(), voice.clone())?;
        let automatic = voice
            .filter(|_| cfg_call["mode"] == "personal")
            .map(|control| {
                let epoch = control.automatic_driver(status.clone());
                (control, epoch)
            });
        if let Some(command) = &command {
            command.setup(command::Setup {
                cfg: cfg.clone(),
                pin: auth.pin.clone(),
                helper: helper.clone(),
                key_file: key_file.clone(),
                key: key.clone(),
                permissions: backends.personal,
            });
        }
        let (tx, rx) = mpsc::channel();
        let (audience_tx, audience) = mpsc::channel();
        status.store(WAITING, Ordering::Release);
        Ok(Self {
            room,
            guild: guild.into(),
            channel: channel.into(),
            bot: bot.into(),
            team_config,
            audience,
            audience_tx,
            checking: false,
            last_check: None,
            approved: None,
            helper,
            key,
            key_file,
            next_key_check: Instant::now(),
            key_valid: true,
            scope,
            current: None,
            auth,
            command,
            automatic,
            target: None,
            tx,
            rx,
            status,
            backends,
        })
    }

    fn end(&mut self, socket: &mut gateway::Connection) -> io::Result<()> {
        self.room.cancel_retry();
        if let Some((control, epoch)) = &self.automatic {
            control.end_automatic(*epoch);
        }
        if let (Some(command), Some(start)) = (&self.command, self.target.take()) {
            command.release(&start);
            self.scope = Value::Null;
        }
        self.close_media(socket)
    }

    fn close_media(&mut self, socket: &mut gateway::Connection) -> io::Result<()> {
        self.room.continuity().revoke();
        self.current.take();
        if self.status.load(Ordering::Acquire) != SUSPENDED {
            self.status.store(
                if self.key_valid { WAITING } else { UNAVAILABLE },
                Ordering::Release,
            );
        }
        if let Some(leave) = self.room.leave() {
            gateway::send(socket, leave)?;
        }
        Ok(())
    }

    fn event(&mut self, event: &Value, socket: &mut gateway::Connection) -> io::Result<bool> {
        self.sync_target(socket)?;
        let retry = self.room.retrying();
        let (handled, change) = self.room.team_control(event, crate::ipc::spawn::now_ms());
        let change = if handled {
            change
        } else {
            self.room.event(event)
        };
        if retry && !self.room.retrying() {
            self.end(socket)?;
        }
        match change {
            Change::Ignore => {}
            Change::End => self.end(socket)?,
            Change::Voice(event) => {
                if event["t"] == "VOICE_STATE_UPDATE"
                    && let (Some(command), Some(start)) = (&self.command, &self.target)
                {
                    command.phase(start, Phase::Present);
                }
                if self
                    .current
                    .as_mut()
                    .is_none_or(|call| call.media.gateway(&event).is_err())
                {
                    // Never log the Gateway payload, which can contain the voice token.
                    eprintln!("discord: voice media rejected a Gateway update");
                    self.end(socket)?;
                }
            }
        }
        self.sync_target(socket)?;
        Ok(handled)
    }

    fn sync_target(&mut self, socket: &mut gateway::Connection) -> io::Result<()> {
        if let Some((control, epoch)) = &self.automatic
            && !control.automatic_current(*epoch, &self.room)
            && (self.current.is_some() || self.room.retrying())
        {
            return self.end(socket);
        }
        let Some(command) = &self.command else {
            return Ok(());
        };
        command.observe(&self.room, self.key_valid);
        if let Some(start) = &self.target {
            if !command.current(start) {
                return self.end(socket);
            }
        } else if let Some((start, scope)) = command.target(&mut self.room) {
            self.target = Some(start);
            self.scope = scope;
        }
        Ok(())
    }

    fn discussion_ready(&self, ready: &AtomicBool) -> bool {
        if let Some(command) = &self.command {
            self.target
                .as_ref()
                .is_some_and(|start| command.current(start))
        } else {
            !self.scope.is_null() && ready.load(Ordering::Acquire)
        }
    }

    fn permitted(&self, now: Instant, ready: &AtomicBool) -> bool {
        self.discussion_ready(ready)
            && !self.room.continuity().suspended()
            && self.command.as_ref().is_none_or(|command| {
                self.target
                    .as_ref()
                    .is_some_and(|start| command.permitted(start))
            })
            && self.key_valid
            && !self
                .current
                .as_ref()
                .is_some_and(|call| call.transcriber.revoked())
            && (!self.room.is_team() || self.approved.is_some_and(|(_, until)| now < until))
    }

    fn tick(
        &mut self,
        socket: &mut gateway::Connection,
        ingress: &mpsc::SyncSender<io::Result<Ingress>>,
        publications: &Arc<Readouts>,
        ready: &AtomicBool,
    ) -> io::Result<()> {
        let speech_ready = call_speech::healthy();
        let pending = self.auth.pending();
        if self.room.continuity().suspended() {
            self.room.suspend();
            self.status.store(SUSPENDED, Ordering::Release);
            return self.end(socket);
        }
        let now = Instant::now();
        if now >= self.next_key_check {
            self.key_valid = self.auth.pin.current()
                && load_token(&self.key_file).is_ok_and(|key| key == self.key);
            self.next_key_check = now + Duration::from_secs(1);
            if !self.key_valid && self.current.is_some() {
                self.end(socket)?;
            }
        }
        self.command_audience(now);
        self.sync_target(socket)?;
        let discussion_ready = speech_ready && self.discussion_ready(ready);
        if self.room.expire(now)
            || self.current.as_ref().is_some_and(|call| {
                !discussion_ready
                    || !call.ready && now.duration_since(call.opened) >= Duration::from_secs(10)
                    || call.input.waiting.as_ref().is_some_and(|turn| {
                        now.saturating_duration_since(turn.last_voice) > Duration::from_secs(2)
                    })
                    || call
                        .live
                        .as_ref()
                        .is_some_and(super::call_live::Live::failed)
            })
        {
            self.end(socket)?;
        }
        let wall = crate::ipc::spawn::now_ms();
        if !discussion_ready {
            self.room.hold_for_repair();
        }
        if self.room.is_team() {
            self.team_audience(socket, now, wall, discussion_ready)?;
        }
        let now = Instant::now();
        if speech_ready
            && self.permitted(now, ready)
            && let Some((generation, speakers)) = self.room.begin_verified(
                now,
                crate::ipc::spawn::now_ms(),
                self.approved.map(|(version, _)| version),
            )
        {
            if let Some((control, epoch)) = &self.automatic
                && !control.open_automatic(*epoch, self.room.owner_entry)
            {
                return self.end(socket);
            }
            if let (Some(command), Some(start)) = (&self.command, &self.target)
                && !command.phase(start, Phase::Joining)
            {
                return self.end(socket);
            }
            let mut id = [0_u8; 16];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut id)?;
            match Media::start(
                &self.helper,
                &self.guild,
                &self.channel,
                &self.bot,
                speakers.clone(),
                self.command.is_some(),
            ) {
                Ok(media) => {
                    let transcriber = call_speech::transcription_session();
                    if !self.room.continuity().grant(&transcriber)
                        || !self.permitted(Instant::now(), ready)
                    {
                        return self.end(socket);
                    }
                    self.current = Some(Call {
                        id: id.iter().map(|byte| format!("{byte:02x}")).collect(),
                        generation,
                        media,
                        floor: Floor::new(self.room.is_team()),
                        speakers,
                        opened: now,
                        ready: false,
                        next_turn: 0,
                        seen: BTreeSet::new(),
                        publications: publications.clone(),
                        input: Input::default(),
                        output: Output::default(),
                        transcriber,
                        live: None,
                    })
                }
                Err(error) => {
                    eprintln!(
                        "discord: call helper unavailable ({:?}); continuing in text",
                        error.kind()
                    );
                    self.end(socket)?;
                }
            }
        }
        // Drain up to two 20 ms frames per participant at the 16-speaker limit.
        for _ in 0..32 {
            let now = Instant::now();
            if self.current.is_some() && !self.permitted(now, ready) {
                return self.end(socket);
            }
            let Some(call) = &mut self.current else {
                break;
            };
            match call.media.poll() {
                Ok(None) => {
                    // Stop is immediate. A turn grant must wait for queued helper faults.
                    if let Some((mut stream, value)) = pending
                        && self.authorized(&value, ready)
                    {
                        let _ = stream.write_all(b"y");
                    }
                    break;
                }
                Ok(Some(Event::Join)) => {
                    if self.command.as_ref().is_none_or(|command| {
                        self.target
                            .as_ref()
                            .is_some_and(|start| command.phase(start, Phase::Requested))
                    }) && let Some(join) = self.room.join(call.generation, now)
                    {
                        gateway::send(socket, join)?;
                        eprintln!("discord: voice join requested");
                    } else {
                        self.end(socket)?;
                        break;
                    }
                }
                Ok(Some(Event::Ready)) => {
                    call.ready = self.room.ready(call.generation, now)
                        && self.command.as_ref().is_none_or(|command| {
                            self.target
                                .as_ref()
                                .is_some_and(|start| command.phase(start, Phase::Ready))
                        });
                    self.status
                        .store(if call.ready { ACTIVE } else { WAITING }, Ordering::Release);
                    if !call.ready {
                        self.end(socket)?;
                        break;
                    }
                    publications.bind(Some((call.id.clone(), call.generation)));
                    eprintln!("discord: encrypted voice media ready");
                    // Give startup packets one freshness window to signal a gap before the cue.
                    let cue_at = if self.command.is_some() {
                        now + super::call_floor::MAX_FRAME_AGE
                    } else {
                        now
                    };
                    call.output.play = Some((cue(), 0, cue_at));
                    call.output.started = Some(now);
                    if self.backends.live && self.command.is_none() {
                        call.live = Some(super::call_live::Live::start(
                            self.key.clone(),
                            call.transcriber.renderer(),
                        ));
                    }
                }
                Ok(Some(Event::InputGap)) => {
                    if self.command.is_none() {
                        return self.end(socket);
                    }
                    call.floor.discard(now);
                }
                Ok(Some(Event::Audio { speaker, pcm })) => {
                    let mut bytes = [0; FRAME_BYTES];
                    if STANDARD.decode_slice(pcm, &mut bytes).ok() != Some(FRAME_BYTES) {
                        self.end(socket)?;
                        break;
                    }
                    let progress = call.floor.push(&speaker, &bytes, now);
                    if !self
                        .room
                        .forward(call.generation, &speaker, progress.voiced, now)
                    {
                        self.end(socket)?;
                        break;
                    }
                    if progress.interrupt {
                        publications.interrupt(now);
                        call.output.cancel_through(now);
                    }
                    if (progress.interrupt || self.room.is_team() && progress.started)
                        && call.media.silence().is_err()
                    {
                        self.end(socket)?;
                        break;
                    }
                    if let Some(turn) = progress.complete {
                        self.transcribe(turn, socket)?;
                    }
                }
                Err(err) => {
                    eprintln!("discord: voice media stopped ({err}, ready={})", call.ready);
                    if err.kind() == io::ErrorKind::ConnectionAborted && self.room.rekey(now) {
                        self.approved = None;
                        self.last_check = None;
                        if let (Some(command), Some(start)) = (&self.command, &self.target) {
                            command.phase(start, Phase::Rekey);
                        }
                        self.close_media(socket)?;
                        if self.command.is_some() {
                            self.scope["voice_arm"]["id"] = json!(runtime::random_id()?);
                        }
                    } else {
                        self.end(socket)?;
                    }
                    break;
                }
            }
        }
        let now = Instant::now();
        if self.current.is_some() && (!self.permitted(now, ready) || self.room.expire(now)) {
            return self.end(socket);
        }
        if self
            .current
            .as_ref()
            .is_some_and(|call| call.ready && !call.media.can_authorize())
        {
            return Ok(());
        }
        if let Some(turn) = self
            .current
            .as_mut()
            .and_then(|call| call.floor.settle(now))
        {
            self.transcribe(turn, socket)?;
        }
        while let Ok(result) = self.rx.try_recv() {
            match result {
                Speech::Text(generation, sequence, turn, text) => {
                    let Some(call) = self
                        .current
                        .as_mut()
                        .filter(|call| call.generation == generation)
                    else {
                        continue;
                    };
                    if !call.input.finish(sequence) {
                        continue;
                    }
                    let Ok(text) = text else {
                        self.end(socket)?;
                        continue;
                    };
                    let Some(text) = authorized_words(&text, self.room.is_team()) else {
                        continue;
                    };
                    let Utterance {
                        speaker,
                        last_voice,
                        pcm,
                        ..
                    } = turn;
                    if self.room.is_team() {
                        publications.interrupt(last_voice);
                        if call.output.cancel_through(last_voice) && call.media.silence().is_err() {
                            self.end(socket)?;
                            continue;
                        }
                    }
                    call.next_turn += 1;
                    if call.next_turn > 256 {
                        self.end(socket)?;
                        continue;
                    }
                    if call
                        .live
                        .as_ref()
                        .is_some_and(|live| !live.turn(call.next_turn, pcm))
                    {
                        self.end(socket)?;
                        continue;
                    }
                    let origin = call_origin::speaker_origin(
                        &self.scope,
                        &call.id,
                        generation,
                        call.next_turn,
                        &speaker,
                        self.room
                            .session(&speaker)
                            .ok_or_else(|| invalid("voice speaker left"))?,
                        text,
                    )?;
                    publications.register(&origin);
                    if let Some(command) = &self.command {
                        if !self.target.as_ref().is_some_and(|start| {
                            command.transcript(start, origin, text.to_owned()).is_ok()
                        }) {
                            eprintln!("discord: voice transcript handoff unavailable, ending call");
                            return self.end(socket);
                        }
                    } else {
                        send_ingress(ingress, Ingress::Transcript(origin, text.into()))?;
                    }
                }
                Speech::Render(generation, epoch, audio) => {
                    if let Some(call) = self
                        .current
                        .as_mut()
                        .filter(|call| call.generation == generation)
                    {
                        call.output.finish(epoch, audio, now);
                    }
                }
            }
        }
        if let Some(turn) = self
            .current
            .as_mut()
            .filter(|call| call.input.active.is_none())
            .and_then(|call| call.input.waiting.take())
        {
            self.transcribe(turn, socket)?;
        }
        let now = Instant::now();
        if self.current.is_some() && (!self.permitted(now, ready) || self.room.expire(now)) {
            return self.end(socket);
        }
        if let Some(call) = self.current.as_mut().filter(|call| call.ready) {
            if call.output.ack_until.is_some_and(|deadline| {
                now >= deadline
                    || !call.floor.quiet(now)
                    || matches!(
                        publications.0.lock().unwrap().pending.front(),
                        Some((_, Readout::Publication(..)))
                    )
            }) {
                let playing = call.output.play.is_some();
                call.output.cancel_through(now);
                if playing && call.media.silence().is_err() {
                    return self.end(socket);
                }
            }
            if call.output.play.is_none()
                && call.output.cancel.is_none()
                && call.floor.quiet(now)
                && let Some(readout) = publications.next(&RENDERS)
            {
                call.render(readout, now, &self.key, &self.tx, self.backends);
            }
        }
        let now = Instant::now();
        let permitted = self.permitted(now, ready);
        if let Some(call) = self.current.as_mut()
            && let Some((pcm, offset, next)) = &mut call.output.play
            && now >= *next
            && call.floor.quiet(now)
        {
            let speaker = call
                .output
                .origin
                .as_ref()
                .and_then(|origin| origin["voice"]["speaker_id"].as_str())
                .unwrap_or(&call.speakers[0]);
            if !permitted
                || call
                    .output
                    .origin
                    .as_ref()
                    .is_some_and(|origin| !publications.matches(origin))
                || !self.room.forward(call.generation, speaker, false, now)
            {
                return self.end(socket);
            }
            let mut frame = [0; FRAME_BYTES];
            let count = (pcm.len() - *offset).min(FRAME_BYTES);
            frame[..count].copy_from_slice(&pcm[*offset..*offset + count]);
            if call.media.play(&STANDARD.encode(frame)).is_err() {
                return self.end(socket);
            }
            if *offset == 0 {
                call.output.started = Some(now);
            }
            *offset += count;
            *next = now + FRAME;
            if *offset == pcm.len() {
                call.output.play = None;
                call.output.ack_until = None;
            }
        }
        Ok(())
    }

    fn command_audience(&mut self, now: Instant) {
        let Some(command) = &self.command else { return };
        while let Ok((sequence, checked, allowed)) = self.audience.try_recv() {
            self.checking = false;
            command.refreshed(sequence, checked, allowed);
        }
        if self.checking || self.room.retrying() && (!self.room.departed() || !quiescent()) {
            return;
        }
        if let Some((sequence, setup)) = command.refresh_due(now) {
            let Some(permit) = Permit::take(&AUDIENCE_CHECKS) else {
                return;
            };
            let tx = self.audience_tx.clone();
            self.checking = thread::Builder::new()
                .spawn(move || {
                    let allowed = (setup.permissions)(&setup.cfg);
                    drop(permit);
                    let _ = tx.send((sequence, now, allowed));
                })
                .is_ok();
            if !self.checking {
                command.revoke();
            }
        }
    }

    fn team_audience(
        &mut self,
        socket: &mut gateway::Connection,
        now: Instant,
        wall: u64,
        ready: bool,
    ) -> io::Result<()> {
        let candidate = self.room.team_candidate(wall);
        while let Ok((version, checked, permitted)) = self.audience.try_recv() {
            self.checking = false;
            if candidate
                .as_ref()
                .is_some_and(|(current, _, _)| *current == version)
                && permitted
            {
                self.approved = Some((version, checked + Duration::from_secs(15)));
            } else {
                self.approved = None;
            }
        }
        if self.approved.is_some_and(|(version, until)| {
            now >= until
                || candidate
                    .as_ref()
                    .is_none_or(|(current, _, _)| *current != version)
        }) {
            self.approved = None;
        }
        if self.current.is_some() && self.approved.is_none() {
            self.end(socket)?;
            return Ok(());
        }
        if ready
            && !self.checking
            && let Some((version, speakers, _)) = candidate
            && self.last_check.is_none_or(|(previous, at)| {
                previous != version || now.saturating_duration_since(at) >= Duration::from_secs(10)
            })
            && let Some(scope) = self.room.team_scope().cloned()
            && let Some(cfg) = self.team_config.clone()
        {
            let Some(permit) = Permit::take(&AUDIENCE_CHECKS) else {
                return self.end(socket);
            };
            self.last_check = Some((version, now));
            self.checking = true;
            let tx = self.audience_tx.clone();
            let verify = self.backends.audience;
            if thread::Builder::new()
                .spawn(move || {
                    let allowed = verify(&cfg, &scope, &speakers);
                    drop(permit);
                    let _ = tx.send((version, now, allowed));
                })
                .is_err()
            {
                self.checking = false;
                self.approved = None;
                return self.end(socket);
            }
        }
        Ok(())
    }

    fn transcribe(&mut self, turn: Utterance, socket: &mut gateway::Connection) -> io::Result<()> {
        let Some(call) = &mut self.current else {
            return Ok(());
        };
        if !self.key_valid
            || !call.ready
            || !self
                .room
                .forward(call.generation, &turn.speaker, false, Instant::now())
        {
            return self.end(socket);
        }
        let (sequence, turn) = match call.input.enqueue(turn, Instant::now()) {
            Ok(Some(next)) => next,
            Ok(None) => return Ok(()),
            Err(_) => return self.end(socket),
        };
        let Some(permit) = Permit::take(&TRANSCRIPTS) else {
            return self.end(socket);
        };
        let generation = call.generation;
        let (key, tx) = (self.key.clone(), self.tx.clone());
        let transcriber = call.transcriber.clone();
        let transcribe = self.backends.transcribe;
        if call
            .transcriber
            .spawn(permit, move || {
                let text = if transcriber.check().is_err()
                    || turn.last_voice.elapsed() > Duration::from_secs(2)
                {
                    Err(invalid("call transcription expired before dispatch"))
                } else {
                    transcribe(&transcriber, &key, &turn.pcm)
                };
                Some((tx, Speech::Text(generation, sequence, turn, text)))
            })
            .is_err()
        {
            return self.end(socket);
        }
        Ok(())
    }

    fn authorized(&mut self, value: &Value, ready: &AtomicBool) -> bool {
        let now = Instant::now();
        let Some(call) = &self.current else {
            return false;
        };
        let Some(speaker) = value["voice"]["speaker_id"].as_str() else {
            return false;
        };
        self.permitted(now, ready)
            && call.publications.matches(value)
            && call.media.can_authorize()
            && self.room.forward(call.generation, speaker, false, now)
    }
}

impl Drop for Calls {
    fn drop(&mut self) {
        self.room.continuity().revoke();
        self.current.take();
        call_speech::quiescent();
        if self.status.load(Ordering::Acquire) != SUSPENDED {
            self.status.store(UNAVAILABLE, Ordering::Release);
        }
    }
}

fn cue() -> Vec<u8> {
    const SAMPLES: usize = 2400;
    (0..SAMPLES)
        .flat_map(|sample| {
            let phase = sample as f64;
            let envelope = (std::f64::consts::PI * phase / SAMPLES as f64).sin();
            let signal =
                2700.0 * envelope * (std::f64::consts::TAU * 660.0 * phase / 24_000.0).sin();
            (signal.round() as i16).to_le_bytes()
        })
        .collect::<Vec<_>>()
}

pub(super) fn live_coordinate(origin: &Value) -> Value {
    // The canonical voice origin contains the body digest, never transcript text or audio.
    origin.clone()
}

pub(super) fn verify_live(dir: &Path, origin: &Value) -> io::Result<()> {
    auth_request(dir, &live_coordinate(origin))
}

pub(super) fn stop(dir: &Path, installation: &str) -> io::Result<()> {
    auth_request(dir, &json!({"stop":installation}))
}

pub(super) fn stop_if_running(dir: &Path, installation: &str) -> io::Result<()> {
    // No independent call listener is expected for a disabled or older connector.
    match std::fs::symlink_metadata(dir.join(CALL_SOCKET)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    stop(dir, installation)
}

fn auth_request(dir: &Path, input: &Value) -> io::Result<()> {
    let path = dir.join(CALL_SOCKET);
    let pin = authority::Pin::read(&path).map_err(|_| invalid("call authority is unavailable"))?;
    let mut stream =
        UnixStream::connect(path).map_err(|_| invalid("call authority is unavailable"))?;
    if !pin.current() {
        return Err(invalid("call authority changed"));
    }
    stream.set_write_timeout(Some(AUTH_TIMEOUT))?;
    stream.set_read_timeout(Some(AUTH_TIMEOUT))?;
    stream.write_all(&serde_json::to_vec(input)?)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = [0; 1];
    if stream.read_exact(&mut response).is_err() || &response != b"y" {
        return Err(invalid("call authority expired or was withdrawn"));
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::unix::fs::PermissionsExt;
    use tungstenite::{Message, WebSocket, accept, client, stream::MaybeTlsStream};

    #[test]
    #[ignore = "live owner-only Discord room, billed speech and bundled media required"]
    fn personal_live_media_marker() -> io::Result<()> {
        use crate::discord::{
            config::{Place, snowflake},
            guild,
            rest::Discord,
        };
        let setting = |key| std::env::var(key).map_err(|_| invalid("missing live voice setting"));
        let guild = setting("SWARM_LIVE_GUILD_ID")?;
        let room = setting("SWARM_LIVE_ROOM_ID")?;
        let mut cfg = Place::resolve(None)?.load()?;
        if cfg.text("mode") != "personal"
            || !cfg.0["calls"].is_null()
            || !snowflake(&guild)
            || !snowflake(&room)
        {
            return Err(invalid(
                "expected a text-only personal connector and explicit room",
            ));
        }
        let api = Discord::connect(&cfg)?;
        let owner = cfg.text("owner_id");
        let bot = cfg.text("application_id");
        let server = api.request(&format!("/guilds/{guild}"), None)?;
        if api.verify_app(&cfg)? != setting("SWARM_LIVE_BOT_NAME")?
            || server["id"] != guild
            || server["name"] != setting("SWARM_LIVE_GUILD_NAME")?
            || server["owner_id"] != owner
        {
            return Err(invalid(
                "expected the enrolled owner's guild and application",
            ));
        }
        let channel = api.request(&format!("/channels/{room}"), None)?;
        let voice = (1 << 10) | (1 << 20) | (1 << 21);
        if channel["id"] != room || channel["guild_id"] != guild || channel["type"] != 2 {
            return Err(invalid("expected the selected ordinary voice room"));
        }
        for actor in [owner, bot] {
            let rights = guild::member_permissions(|path| guild::lookup(&api, path), &room, actor)?;
            if rights & 8 == 0 && rights & voice != voice {
                return Err(invalid("missing voice permissions"));
            }
        }
        // Only the marker sink consumes transcripts. Never open a dispatcher or touch its bridge.
        let scope = json!({"installation_id":cfg.text("installation_id"),"owner_id":owner,
            "application_id":bot,"channel_id":cfg.text("dm_channel_id"),
            "supervisor_socket":cfg.text("daemon_socket"),
            "launch":{"manager":{"conversation_id":"discord-teammate-personal-smoke"}}});
        cfg.0["calls"] = json!({"mode":"personal","guild_id":guild,"room_id":room,
            "discussion_id":cfg.text("dm_channel_id"),"speech_state_dir":setting("SWARM_LIVE_SPEECH_DIR")?});
        let dir = crate::test_temp::root().join(format!("voice-{}", runtime::random_id()?));
        runtime::private_dir(&dir)?;
        let result = (|| {
            let continuity = Continuity::default();
            // Require a fresh unmuted entry even if the owner was present at startup.
            let _previous = continuity.connect();
            let (socket, cursor) = gateway::open(&cfg)?;
            let driver = Driver::start_with(
                socket,
                cursor,
                &cfg,
                &dir,
                Some(scope),
                Backends {
                    live: true,
                    ..Backends::default()
                },
                &continuity,
            );
            if driver.status() != "waiting" {
                return Err(invalid("live media initialization failed"));
            }
            driver.discussion_ready.store(true, Ordering::Release);
            eprintln!("Listening for a fresh owner entry. After the cue say: Purple umbrella.");
            let deadline = Instant::now() + Duration::from_secs(300);
            let mut joined = false;
            while Instant::now() < deadline {
                if driver.status() == "active" {
                    if !joined {
                        eprintln!("Media ready.");
                    }
                    joined = true;
                } else if joined {
                    return Err(invalid("call ended before the marker"));
                }
                match driver.inbound.recv_timeout(Duration::from_millis(100)) {
                    Ok(Ok(Ingress::Discord(_))) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Ok(Ok(Ingress::Transcript(origin, text))) => {
                        if !text
                            .trim()
                            .trim_end_matches(['.', '!', '?'])
                            .eq_ignore_ascii_case("purple umbrella")
                        {
                            eprintln!("Marker not recognized.");
                            continue;
                        }
                        verify_live(&dir, &origin)?;
                        driver
                            .readout
                            .try_send(Readout::Publication(
                                "marker".into(),
                                origin,
                                "Purple umbrella verified.".into(),
                            ))
                            .map_err(|_| invalid("marker revoked"))?;
                        eprintln!("Marker verified. Synthetic readout queued.");
                        thread::sleep(Duration::from_secs(10));
                        stop(&dir, cfg.text("installation_id"))?;
                        return Ok(());
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => return Err(invalid("live Gateway stopped")),
                }
            }
            Err(invalid("timed out waiting for owner marker"))
        })();
        fs::remove_dir(&dir)?;
        result
    }

    #[test]
    fn pending_transcript_is_queued_once_and_expires_before_upload() {
        let start = Instant::now();
        let capture = |speaker: &str| {
            let mut floor = Floor::new(true);
            for n in 0..5 {
                floor.push(speaker, &[100; FRAME_BYTES], start + FRAME * n);
            }
            floor.settle(start + Duration::from_secs(1)).unwrap()
        };
        let mut input = Input::default();
        let now = start + Duration::from_secs(1);
        let (first, _) = input.enqueue(capture("8"), now).unwrap().unwrap();
        assert!(input.enqueue(capture("9"), now).unwrap().is_none());
        assert!(input.enqueue(capture("8"), now).is_err());
        assert!(!input.finish(first + 1));
        assert!(input.finish(first));
        let waiting = input.waiting.take().unwrap();
        let (second, turn) = input.enqueue(waiting, now).unwrap().unwrap();
        assert_eq!(turn.speaker, "9");
        assert!(!input.finish(first));
        assert!(input.finish(second));
        assert!(
            input
                .enqueue(capture("8"), start + Duration::from_secs(3))
                .is_err()
        );
    }

    #[test]
    fn delayed_address_and_cancelled_render_cannot_displace_new_audio() {
        let now = Instant::now();
        let worker = Arc::new(call_speech::RenderCancel::default());
        let mut output = Output {
            started: Some(now),
            cancel: Some(worker.clone()),
            ..Output::default()
        };
        assert!(output.cancel_through(now));
        assert!(worker.canceled());
        let successor = Arc::new(call_speech::RenderCancel::default());
        output.cancel = Some(successor.clone());
        output.started = Some(now + FRAME);
        let epoch = output.epoch;
        assert!(!output.cancel_through(now));
        assert!(!successor.canceled());
        output.finish(epoch - 1, Ok(vec![2]), now);
        output.finish(epoch - 1, Err(invalid("late")), now);
        assert!(output.play.is_none());
        output.finish(epoch, Ok(vec![3]), now + FRAME);
        assert_eq!(output.play.as_ref().unwrap().0, [3]);
        assert!(output.cancel_through(now + FRAME));
        assert!(output.play.is_none());
    }

    fn origin(generation: u64) -> Value {
        json!({"voice":{"call_id":"current", "generation":generation,"turn_id":1}})
    }

    #[test]
    fn old_result_cannot_displace_a_new_call_acknowledgement() {
        let queue = Readouts::default();
        queue.bind(Some(("current".to_owned(), 1)));
        queue.register(&origin(1));
        queue.try_send(Readout::Acknowledge(origin(1))).unwrap();
        queue.bind(None);
        assert!(queue.try_send(Readout::Acknowledge(origin(1))).is_err());
        queue.bind(Some(("current".to_owned(), 2)));
        queue.register(&origin(2));
        queue.try_send(Readout::Acknowledge(origin(2))).unwrap();
        assert!(
            queue
                .try_send(Readout::Publication(
                    "stale".into(),
                    origin(1),
                    "No.".into()
                ))
                .is_err()
        );
        let state = queue.0.lock().unwrap();
        assert_eq!(state.pending.len(), 1);
        assert!(matches!(
            state.pending.front(),
            Some((_, Readout::Acknowledge(_)))
        ));
    }

    #[test]
    fn publication_displaces_ack_and_interruption_only_discards_older_events() {
        let queue = Readouts::default();
        queue.bind(Some(("current".to_owned(), 1)));
        queue.register(&origin(1));
        queue.try_send(Readout::Acknowledge(origin(1))).unwrap();
        for n in 0..8 {
            queue
                .try_send(Readout::Publication(
                    n.to_string(),
                    origin(1),
                    "Done.".into(),
                ))
                .unwrap();
        }
        assert!(queue.try_send(Readout::Acknowledge(origin(1))).is_err());
        assert!(
            queue
                .try_send(Readout::Publication("9".into(), origin(1), "No.".into()))
                .is_err()
        );
        let now = Instant::now();
        queue.0.lock().unwrap().pending.back_mut().unwrap().0 = now + FRAME;
        queue.interrupt(now);
        let remaining = &mut queue.0.lock().unwrap().pending;
        assert_eq!(remaining.len(), 1);
        assert!(
            matches!(remaining.pop_front(), Some((_, Readout::Publication(nonce, _, _))) if nonce == "7")
        );
    }

    #[test]
    fn abandoned_requests_count_until_their_worker_exits() {
        static REQUESTS: AtomicU8 = AtomicU8::new(0);
        let queue = Readouts::default();
        queue.bind(Some(("current".to_owned(), 1)));
        queue.register(&origin(1));
        queue
            .try_send(Readout::Publication("1".into(), origin(1), "Done.".into()))
            .unwrap();
        let retired = Permit::take(&REQUESTS).unwrap();
        let active = Permit::take(&REQUESTS).unwrap();
        assert!(queue.next(&REQUESTS).is_none());
        drop(retired);
        assert!(
            matches!(queue.next(&REQUESTS), Some((_, _, Readout::Publication(nonce, _, _))) if nonce == "1")
        );
        drop(active);
        assert_eq!(REQUESTS.load(Ordering::Acquire), 0);
    }

    pub(super) fn voice(sequence: u64, user: &str, channel: Value) -> Value {
        json!({"op":0,"t":"VOICE_STATE_UPDATE","s":sequence,"d":{
            "guild_id":"1","channel_id":channel,"user_id":user,"session_id":"fixture-session",
            "member":{"user":{"id":user,"bot":user=="3"}},"mute":false,
            "deaf":false,"self_mute":false,"self_deaf":false,"suppress":false
        }})
    }

    pub(super) fn recv<T: Read + Write>(socket: &mut WebSocket<T>) -> Value {
        let message = socket.read().unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    pub(super) fn send<T: Read + Write>(socket: &mut WebSocket<T>, value: Value) {
        socket
            .send(Message::Text(value.to_string().into()))
            .unwrap();
    }

    pub(in crate::discord) fn fixture_gateway(
        address: SocketAddr,
        cfg: &Config,
    ) -> (gateway::Connection, gateway::Cursor) {
        let tcp = TcpStream::connect(address).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let (mut socket, _) =
            client(format!("ws://{address}"), MaybeTlsStream::Plain(tcp)).unwrap();
        let cursor = gateway::ready(&mut socket, cfg, "fixture-token").unwrap();
        let MaybeTlsStream::Plain(tcp) = socket.get_mut() else {
            unreachable!("fixture uses a plain loopback socket");
        };
        tcp.set_read_timeout(Some(FRAME)).unwrap();
        (socket, cursor)
    }

    #[test]
    fn queued_helper_fault_precedes_live_turn_authorization() -> io::Result<()> {
        let dir = crate::test_temp::root().join(format!("auth-{}", runtime::random_id()?));
        runtime::private_dir(&dir)?;
        let key = dir.join("openai.key");
        fs::write(&key, "fixture-key")?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
        let helper = dir.join("helper");
        fs::write(
            &helper,
            r#"read -r start
read -r begin
printf '%s\n' '{"type":"gateway","data":{"op":4,"d":{"guild_id":"1","channel_id":"2","self_deaf":false,"self_mute":false}}}'
read -r first
read -r second
printf '%s\n' '{"type":"ready"}'
read -r cue
read -r start_fault
printf '%s' '{"type":"fault"'
: > "$0.partial"
read -r clear
printf '}\n'
: > "$0.complete"
read -r stop
"#,
        )?;
        let cfg = Config(
            json!({"mode":"personal","application_id":"3","owner_id":"4","dm_channel_id":"6",
            "calls":{"mode":"personal","guild_id":"1","room_id":"2","discussion_id":"6",
            "helper_path":helper,"speech_state_dir":dir}}),
        );
        let mut calls = Calls::open(
            &cfg,
            &dir,
            json!({"installation_id":"test"}),
            Arc::default(),
            Backends::default(),
            Continuity::default().connect(),
            None,
        )?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let server = thread::spawn(move || accept(listener.accept().unwrap().0).unwrap());
        let (mut socket, _) = client(
            format!("ws://{address}"),
            MaybeTlsStream::Plain(TcpStream::connect(address)?),
        )
        .unwrap();
        let _peer = server.join().unwrap();
        let (tx, _rx) = mpsc::sync_channel(1);
        let publications = Arc::default();
        let ready = AtomicBool::new(true);
        calls.room.event(
            &json!({"t":"GUILD_CREATE","s":1,"d":{"id":"1","channels":[{"id":"2","type":2}],
            "voice_states":[voice(1,"4",json!("2"))["d"]]}}),
        );
        calls.tick(&mut socket, &tx, &publications, &ready)?;
        let call = calls.current.as_mut().unwrap();
        call.media.silence()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !matches!(call.media.poll()?, Some(Event::Join)) {
            assert!(Instant::now() < deadline);
            thread::sleep(FRAME);
        }
        calls.room.join(call.generation, Instant::now()).unwrap();
        let value = json!({"voice":{"call_id":call.id,"generation":call.generation,"turn_id":1,"speaker_id":"4","body_hash":"digest"}});
        calls.event(&voice(2, "3", json!("2")), &mut socket)?;
        calls.event(&json!({"t":"VOICE_SERVER_UPDATE","s":3,"d":{"guild_id":"1","endpoint":"voice.invalid","token":"fixture"}}), &mut socket)?;
        while !calls.current.as_ref().unwrap().ready {
            assert!(Instant::now() < deadline);
            calls.tick(&mut socket, &tx, &publications, &ready)?;
            thread::sleep(FRAME);
        }
        calls.current.as_mut().unwrap().output.play = None;
        publications.register(&value);
        assert!(calls.authorized(&value, &ready));
        for stage in ["partial", "complete"] {
            calls.current.as_mut().unwrap().media.silence()?;
            while !helper.with_extension(stage).exists() {
                assert!(Instant::now() < deadline);
                thread::sleep(FRAME);
            }
            let mut caller = UnixStream::connect(dir.join(CALL_SOCKET))?;
            caller.set_read_timeout(Some(AUTH_TIMEOUT))?;
            caller.write_all(&serde_json::to_vec(&value)?)?;
            caller.shutdown(std::net::Shutdown::Write)?;
            caller.set_nonblocking(true)?;
            loop {
                calls.tick(&mut socket, &tx, &publications, &ready)?;
                match caller.read(&mut [0]) {
                    Err(err)
                        if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(1))
                    }
                    result => {
                        assert_eq!(result?, 0, "authorized on {stage} fault");
                        break;
                    }
                }
            }
        }
        assert!(calls.current.is_none());
        drop(calls);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn two_team_participants_use_one_media_child_and_one_linked_discussion() {
        let dir = crate::test_temp::root().join(format!("team-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let helper = dir.join("helper");
        let key = dir.join("openai.key");
        fs::write(&key, "fixture-no-provider-credential").unwrap();
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
        let frame = |user: &str, n: i16| {
            json!({"type":"audio","userId":user,
            "pcm":STANDARD.encode(n.to_le_bytes().repeat(FRAME_BYTES/2))})
        };
        let script = format!(
            r#"#!/bin/sh
read -r start
case "$start" in *'"speakers":["8","9"]'*) ;; *) exit 1;; esac
printf '%s\n' '{{"type":"gateway","data":{{"op":4,"d":{{"guild_id":"1","channel_id":"2","self_deaf":false,"self_mute":false}}}}}}'
read -r first
read -r second
printf '%s\n' '{{"type":"ready"}}'
for row in '{}' '{}' '{}'; do
    for n in 1 2 3 4 5; do printf '%s\n' "$row"; done
    /bin/sleep 0.7
done
while read -r line; do :; done
"#,
            frame("8", 1200),
            frame("8", 1500),
            frame("9", 1800)
        );
        fs::write(&helper, script).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (owner_ready, wait_ready) = mpsc::sync_channel::<()>(0);
        let (leave, paused) = mpsc::sync_channel::<()>(0);
        let fixture = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // A valid Gateway handshake can outlast one media frame.
            thread::sleep(FRAME * 2);
            let mut socket = accept(tcp).unwrap();
            send(
                &mut socket,
                json!({"op":10,"d":{"heartbeat_interval":60000}}),
            );
            assert_eq!(recv(&mut socket)["d"]["intents"], 37507);
            send(
                &mut socket,
                json!({"op":0,"t":"READY","s":1,"d":{"application":{"id":"3"},"user":{"id":"3","bot":true}}}),
            );
            send(
                &mut socket,
                json!({"op":0,"t":"GUILD_CREATE","s":2,"d":{"id":"1","channels":[{"id":"2","type":2}],
                "voice_states":[voice(2,"8",json!("2"))["d"],voice(2,"9",json!("2"))["d"]]}}),
            );
            if wait_ready.recv().is_err() {
                return;
            }
            send(&mut socket, json!({"op":1}));
            assert_eq!(recv(&mut socket), json!({"op":1,"d":2}));
            // Consent must be issued in a later millisecond than the applied roster.
            thread::sleep(Duration::from_millis(2));
            let id =
                |at: u64, sequence: u64| (((at - 1_420_070_400_000) << 22) | sequence).to_string();
            let at = crate::ipc::spawn::now_ms();
            let stamp = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at) * 1_000_000)
                .unwrap()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
            let message = |seq, user, action| {
                json!({"op":0,"t":"MESSAGE_CREATE","s":seq,"d":{"guild_id":"1","channel_id":"6",
                "author":{"id":user},"mentions":[{"id":"3"}],"type":0,"id":id(at,seq),"timestamp":stamp,
                "content":format!("<@3> voice {action}")}})
            };
            send(&mut socket, message(3, "8", "consent"));
            send(&mut socket, message(4, "9", "consent"));
            send(&mut socket, message(5, "8", "join"));
            assert_eq!(recv(&mut socket)["d"]["channel_id"], "2");
            send(&mut socket, voice(6, "3", json!("2")));
            send(
                &mut socket,
                json!({"op":0,"t":"VOICE_SERVER_UPDATE","s":7,"d":{
                        "guild_id":"1","endpoint":"voice.invalid","token":"synthetic"}}),
            );
            if paused.recv().is_err() {
                return;
            }
            send(
                &mut socket,
                json!({"op":0,"t":"MESSAGE_DELETE","s":8,"d":{"guild_id":"1","channel_id":"6","id":id(at,4)}}),
            );
            assert!(recv(&mut socket)["d"]["channel_id"].is_null());
        });
        let cfg = Config(
            json!({"mode":"teammate","application_id":"3","owner_id":"4","installation_id":"fixture",
            "daemon_socket":"/tmp/native-fixture.sock","guild_ids":["1"],"team_discussion":{"guild_id":"1","thread_id":"6"},
            "calls":{"mode":"team","guild_id":"1","room_id":"2","discussion_id":"6","user_ids":["8","9"],
            "helper_path":helper,"speech_state_dir":dir}}),
        );
        let scope = json!({"installation_id":"fixture","application_id":"3","owner_id":"4","guild_id":"1","channel_id":"6",
            "supervisor_socket":"/tmp/native-fixture.sock","launch":{"manager":{"conversation_id":"discord-teammate-team"}}});
        let (socket, cursor) = fixture_gateway(address, &cfg);
        let backends = Backends {
            personal: |_| false,
            live: false,
            audience: |_, scope, speakers| scope.thread == "6" && speakers == ["8", "9"],
            transcribe: |_, _, pcm| {
                Ok(match i16::from_le_bytes([pcm[0], pcm[1]]) {
                    1200 => "conversations are fun",
                    1500 => "Dispatcher, first marker",
                    1800 => "Hey dispatcher, second marker",
                    _ => panic!("unexpected frame"),
                }
                .to_owned())
            },
            render: |_, _, _| panic!("fixture never uses a remote renderer"),
        };
        let driver = Driver::start_with(
            socket,
            cursor,
            &cfg,
            &dir,
            Some(scope.clone()),
            backends,
            &Continuity::default(),
        );
        driver.discussion_ready.store(true, Ordering::Release);
        let mut inbox = super::super::receipt::Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("").unwrap();
        owner_ready.send(()).unwrap();
        for (speaker, words) in [("8", "first marker"), ("9", "second marker")] {
            let Ingress::Transcript(origin, text) = driver
                .inbound
                .recv_timeout(Duration::from_secs(4))
                .unwrap()
                .unwrap()
            else {
                panic!("team controls were replayed as ordinary text")
            };
            assert_eq!(text, words);
            assert_eq!(origin["actor_id"], speaker);
            assert_eq!(origin["voice"]["speaker_id"], speaker);
            assert_eq!(origin["channel_id"], "6");
            verify_live(&dir, &origin).unwrap();
            let mut wrong = origin.clone();
            wrong["voice"]["speaker_id"] = json!(if speaker == "8" { "9" } else { "8" });
            assert!(verify_live(&dir, &wrong).is_err());
            let mut old = live_coordinate(&origin);
            old["voice"].as_object_mut().unwrap().remove("speaker_id");
            assert!(auth_request(&dir, &old).is_err());
            inbox.admit_voice(&scope, origin, &text).unwrap();
        }
        leave.send(()).unwrap();
        fixture.join().unwrap();
        drop(driver);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn process_and_gateway_revoke_during_stalled_native_consumer() {
        stalled_consumer(false);
    }

    #[test]
    fn normal_disconnect_revokes_before_unblocking_text_shutdown() {
        stalled_consumer(true);
    }

    fn stalled_consumer(disconnect: bool) {
        let mut random = [0_u8; 8];
        fs::File::open("/dev/urandom")
            .unwrap()
            .read_exact(&mut random)
            .unwrap();
        let dir =
            std::env::temp_dir().join(format!("swarm-call-{:016x}", u64::from_ne_bytes(random)));
        runtime::private_dir(&dir).unwrap();
        let text_shutdown = disconnect.then(|| {
            let lease = runtime::lock(&dir.join("bridge.lock")).unwrap();
            let listener = runtime::bind(&dir.join("bridge.sock")).unwrap();
            let (release, wait) = mpsc::sync_channel::<()>(0);
            let thread = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                // The normal text bridge cannot answer until the native operation returns.
                wait.recv_timeout(Duration::from_secs(4)).unwrap();
                let identity = Sha256::digest(b"test");
                let request = format!(
                    "POST /installation-v1/{identity:x}/shutdown HTTP/1.0\r\nHost: local\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
                );
                let mut bytes = vec![0; request.len()];
                stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
                stream.read_exact(&mut bytes).unwrap();
                assert_eq!(bytes, request.as_bytes());
                stream
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 16\r\n\r\n{\"stopped\":true}")
                    .unwrap();
                drop(lease);
            });
            (release, thread)
        });
        let helper = dir.join("helper");
        let key_file = dir.join("openai.key");
        fs::write(&key_file, "unused-fixture-key").unwrap();
        fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&helper,r#"#!/bin/sh
[ -z "$HOME" ] || exit 2
read -r start
printf '%s\n' '{"type":"gateway","data":{"op":4,"d":{"guild_id":"1","channel_id":"2","self_deaf":false,"self_mute":false}}}'
read -r first
read -r second
case "$first" in *voice_server*) ;; *) exit 3;; esac
case "$second" in *voice_state*) ;; *) exit 4;; esac
printf '%s\n' '{"type":"ready"}'
while read -r command; do :; done
"#).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let (owner_ready, wait_ready) = mpsc::sync_channel::<()>(1);
        let address = server.local_addr().unwrap();
        let fixture = thread::spawn(move || {
            let (tcp, _) = server.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut server = accept(tcp).unwrap();
            send(
                &mut server,
                json!({"op":10,"d":{"heartbeat_interval":60000}}),
            );
            assert_eq!(recv(&mut server)["d"]["intents"], 4225);
            send(
                &mut server,
                json!({"op":0,"t":"READY","s":1,"d":{
                    "application":{"id":"3"},"user":{"id":"3","bot":true}
                }}),
            );
            send(
                &mut server,
                json!({"op":0,"t":"GUILD_CREATE","s":2,"d":{
                    "id":"1","channels":[{"id":"2","type":2}],
                    "voice_states":[voice(2,"4",json!("2"))["d"]]
                }}),
            );
            let join = recv(&mut server);
            assert_eq!(join["op"], 4);
            assert_eq!(join["d"]["channel_id"], "2");
            send(
                &mut server,
                json!({"op":0,"t":"VOICE_SERVER_UPDATE","s":3,"d":{
                    "guild_id":"1","endpoint":"voice.invalid","token":"transient-fixture-token"
                }}),
            );
            send(&mut server, voice(4, "3", json!("2")));
            wait_ready.recv_timeout(Duration::from_secs(2)).unwrap();
            send(
                &mut server,
                json!({"op":0,"t":"MESSAGE_CREATE","s":5,"d":{"id":"10"}}),
            );
            if !disconnect {
                send(&mut server, voice(6, "5", json!("2")));
            }
            let leave = recv(&mut server);
            assert_eq!(leave["op"], 4);
            assert!(leave["d"]["channel_id"].is_null());
            send(
                &mut server,
                voice(if disconnect { 6 } else { 7 }, "3", Value::Null),
            );
        });
        let cfg = Config(
            json!({"version":1,"enabled":true,"name":"fixture","mode":"personal","manager_cli":"codex",
            "installation_id":"test","application_id":"3","owner_id":"4","dm_channel_id":"6",
            "token_file":dir.join("synthetic-token"),"daemon_socket":dir.join("daemon.sock"),"work_dir":dir,
            "calls":{"mode":"personal","guild_id":"1","room_id":"2","discussion_id":"6",
            "helper_path":helper,"speech_state_dir":dir}}),
        );
        if disconnect {
            runtime::write_json(&dir.join("config.json"), &cfg.0).unwrap();
            runtime::write_json(&dir.join(".rust-offline-owner.json"), &json!("test")).unwrap();
        }
        let (socket, cursor) = fixture_gateway(address, &cfg);
        let driver = Driver::start(
            socket,
            cursor,
            &cfg,
            &dir,
            Some(json!({"installation_id":"test"})),
            &Continuity::default(),
        );
        driver.discussion_ready.store(true, Ordering::Release);
        let until = Instant::now() + Duration::from_secs(2);
        while driver.status() != "active" {
            assert!(Instant::now() < until, "fixture helper never became ready");
            thread::sleep(Duration::from_millis(5));
        }
        owner_ready.send(()).unwrap();
        let shutdown = disconnect.then(|| {
            let place = super::super::config::Place::fixture(dir.clone());
            thread::spawn(move || place.disconnect())
        });
        fixture.join().unwrap();
        assert_ne!(driver.status(), "active");
        if let Some((release, text)) = text_shutdown {
            let shutdown = shutdown.unwrap();
            if shutdown.is_finished() {
                panic!(
                    "text shutdown completed before release: {:?}",
                    shutdown.join().unwrap()
                );
            }
            release.send(()).unwrap();
            text.join().unwrap();
            shutdown.join().unwrap().unwrap();
            assert_eq!(
                runtime::read_json(&dir.join("config.json")).unwrap()["enabled"],
                false
            );
        }
        // Native consumer remained blocked through the leave. Only the text event was queued.
        assert!(
            matches!(driver.inbound.try_recv(),Ok(Ok(Ingress::Discord(event))) if event["d"]["id"] == "10")
        );
        assert!(!matches!(driver.inbound.try_recv(), Ok(Ok(_))));
        drop(driver);
        assert!(!dir.join(CALL_SOCKET).exists());
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
#[test]
fn a_negative_voice_receipt_only_retires_an_old_call() {
    let readouts = Readouts::default();
    let origin = json!({"voice":{"call_id":"owned","generation":2}});
    assert!(!readouts.superseded(&Value::Null));
    readouts.bind(Some(("owned".into(), 2)));
    assert!(!readouts.superseded(&origin));
    readouts.bind(Some(("owned".into(), 3)));
    assert!(readouts.superseded(&origin));
    readouts.bind(None);
    assert!(readouts.superseded(&origin));
}
