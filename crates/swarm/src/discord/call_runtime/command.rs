//! Volatile authority shared by the interaction reader, launch listener and selected dispatcher.
use super::{Config, Continuity, Helper, Readouts, Room, invalid, load_token, quiescent, runtime};
use crate::discord::{guild, rest::Discord};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

type TranscriptHandler = dyn Fn(&str, Value, String) -> io::Result<()> + Send + Sync;

const START: Duration = Duration::from_secs(10);
const READY: Duration = Duration::from_secs(60);
const ARM: Duration = Duration::from_secs(30);
const BINDING: Duration = Duration::from_secs(5);
const PERMISSIONS: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(in crate::discord) struct VoiceControl {
    state: Arc<Mutex<State>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::discord) struct VoiceStart {
    epoch: u64,
    interaction: u64,
    sequence: u64,
    agent: String,
}

pub(super) struct Setup {
    pub cfg: Config,
    pub pin: super::authority::Pin,
    pub helper: Arc<Helper>,
    pub key_file: PathBuf,
    pub key: String,
    pub permissions: fn(&Config) -> bool,
}

pub(super) fn permissions(cfg: &Config) -> bool {
    let Ok(api) = Discord::connect(cfg) else {
        return false;
    };
    verify_room(cfg, |path| guild::lookup(&api, path)).unwrap_or(false)
}

fn verify_room(
    cfg: &Config,
    mut get: impl FnMut(&str) -> io::Result<Option<Value>>,
) -> io::Result<bool> {
    let calls = &cfg.0["calls"];
    let room = calls["room_id"].as_str().unwrap_or_default();
    let Some(channel) = get(&format!("/channels/{room}"))? else {
        return Ok(false);
    };
    if channel["id"] != room || channel["guild_id"] != calls["guild_id"] || channel["type"] != 2 {
        return Ok(false);
    }
    const VOICE: u64 = (1 << 10) | (1 << 20) | (1 << 21);
    for actor in [cfg.text("application_id"), cfg.text("owner_id")] {
        let rights = guild::member_permissions(&mut get, room, actor)?;
        if rights & 8 == 0 && rights & VOICE != VOICE {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Default)]
struct State {
    continuity: Continuity,
    readout: Arc<Readouts>,
    transcript: Option<Arc<TranscriptHandler>>,
    automatic_status: Option<Arc<AtomicU8>>,
    automatic: Option<(u64, u64)>,
    checking: bool,
    epoch: u64,
    setup: Option<Arc<Setup>>,
    room_ok: bool,
    present: bool,
    draining: bool,
    fence: (u64, u64),
    previous: (u64, u64),
    session: Option<Session>,
}

struct Session {
    start: VoiceStart,
    phase: Phase,
    deadline: Option<Instant>,
    challenge: Value,
    permissions: Option<Instant>,
    fresh: Option<Instant>,
    scope: Option<Arc<Value>>,
    arm: String,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Phase {
    Reserved,
    Confirmed,
    Launching,
    Armed,
    Waiting,
    Joining,
    Requested,
    Present,
    Ready,
    Rekey,
}

impl State {
    fn end(&mut self) {
        let commanded = self.session.take().is_some();
        if self.automatic.take().is_some() || commanded {
            self.continuity.revoke();
            self.readout.bind(None);
        }
    }

    fn expire(&mut self, now: Instant) {
        if self.continuity.suspended()
            || self.session.as_ref().is_some_and(|session| {
                [session.deadline, session.permissions, session.fresh]
                    .into_iter()
                    .flatten()
                    .any(|until| now >= until)
            })
        {
            self.end();
        }
    }

    fn selected(&mut self, start: &VoiceStart) -> Option<&mut Session> {
        self.session.as_mut().filter(|s| s.start == *start)
    }
}

impl VoiceControl {
    pub(in crate::discord) fn new(continuity: &Continuity) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                continuity: continuity.clone(),
                ..State::default()
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        let mut state = self.state.lock().unwrap();
        state.expire(Instant::now());
        state
    }

    pub(in crate::discord) fn readout(&self) -> Arc<Readouts> {
        self.lock().readout.clone()
    }

    pub(in crate::discord) fn set_transcript_handler(&self, handler: Arc<TranscriptHandler>) {
        self.lock().transcript = Some(handler);
    }

    pub(super) fn transcript(
        &self,
        start: &VoiceStart,
        origin: Value,
        text: String,
    ) -> io::Result<()> {
        let handler = {
            let mut state = self.lock();
            if !state
                .selected(start)
                .is_some_and(|s| s.phase == Phase::Ready)
                || origin["voice"]["target"]["slot"] != start.agent
                || !state.readout.matches(&origin)
            {
                return Err(invalid("voice authority has expired"));
            }
            state
                .transcript
                .clone()
                .ok_or_else(|| invalid("voice discussion is unavailable"))?
        };
        // Registration supplies the slot writer's bounded try_send. Never wait for the primary.
        handler(&start.agent, origin, text)
    }

    pub(in crate::discord) fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    pub(in crate::discord) fn connect(&self, epoch: u64) {
        let mut state = self.lock();
        if epoch == state.epoch {
            return;
        }
        state.end();
        state.setup = None;
        state.automatic_status = None;
        state.room_ok = false;
        state.epoch = epoch;
        state.fence = (0, 0);
        state.previous = (0, 0);
    }

    pub(in crate::discord) fn disconnect(&self, epoch: u64) {
        let mut state = self.lock();
        if state.epoch == epoch {
            state.end();
            state.setup = None;
            state.automatic_status = None;
            state.room_ok = false;
            state.epoch = 0;
        }
    }

    pub(super) fn automatic_driver(&self, status: Arc<AtomicU8>) -> u64 {
        let mut state = self.lock();
        state.automatic_status = Some(status);
        state.epoch
    }

    pub(super) fn open_automatic(&self, epoch: u64, entry: u64) -> bool {
        let mut state = self.lock();
        if epoch == 0
            || state.epoch != epoch
            || state.continuity.suspended()
            || entry <= state.fence.1
            || state.automatic_status.is_none()
        {
            return false;
        }
        // An automatic start has no interaction ID. Keep its creation millisecond
        // and entry sequence through a rekey so a delayed stop cannot target re-entry.
        const DISCORD_EPOCH: u64 = 1_420_070_400_000;
        state.automatic.get_or_insert_with(|| {
            (
                crate::ipc::spawn::now_ms().saturating_sub(DISCORD_EPOCH),
                entry,
            )
        });
        state.draining = true;
        true
    }

    pub(super) fn automatic_current(&self, epoch: u64, room: &Room) -> bool {
        let mut state = self.lock();
        if epoch != state.epoch {
            return false;
        }
        if state.draining && room.quiescent() && quiescent() {
            state.draining = false;
        }
        state.automatic.is_some()
    }

    pub(super) fn end_automatic(&self, epoch: u64) {
        let mut state = self.lock();
        if state.epoch == epoch && state.automatic.is_some() {
            state.end();
        }
    }

    pub(super) fn setup(&self, setup: Setup) {
        self.lock().setup = Some(Arc::new(setup));
    }

    pub(super) fn observe(&self, room: &Room, key_valid: bool) {
        let mut state = self.lock();
        let valid = room.command_room() && key_valid;
        if !valid {
            state.end();
        }
        if state.draining && room.command_room() && room.quiescent() && quiescent() {
            state.draining = false;
        }
        state.room_ok = valid && room.quiescent() && !state.draining;
        state.present = room.owner_present();
        if let Some(session) = &mut state.session
            && matches!(session.phase, Phase::Waiting | Phase::Armed)
        {
            session.phase = if room.owner_present() {
                Phase::Waiting
            } else {
                Phase::Armed
            };
        }
    }

    pub(in crate::discord) fn reserve(
        &self,
        epoch: u64,
        interaction: u64,
        sequence: u64,
        provider: &str,
    ) -> io::Result<VoiceStart> {
        let mut state = self.lock();
        if epoch == 0
            || epoch != state.epoch
            || !matches!(provider, "codex" | "claude")
            || interaction <= state.fence.0.max(state.previous.0)
            || sequence <= state.fence.1.max(state.previous.1)
            || state.session.is_some()
            || state.checking
            || state.draining
            || !state.room_ok
            || state.setup.is_none()
            || state.continuity.suspended()
        {
            return Err(invalid("voice unavailable, busy or stale"));
        }
        let start = VoiceStart {
            epoch,
            interaction,
            sequence,
            agent: provider.to_owned(),
        };
        state.previous = (interaction, sequence);
        state.session = Some(Session {
            start: start.clone(),
            phase: Phase::Reserved,
            deadline: Some(Instant::now() + START),
            challenge: Value::Null,
            permissions: None,
            fresh: None,
            scope: None,
            arm: String::new(),
        });
        Ok(start)
    }

    // Run only on the post-callback action worker. Never hold the fence during a probe.
    pub(in crate::discord) fn confirmed(
        &self,
        start: &VoiceStart,
        guard: Value,
        remaining: Duration,
    ) -> io::Result<()> {
        let now = Instant::now();
        let setup = {
            let mut state = self.lock();
            if state.checking {
                return Err(invalid("voice checks are already in progress"));
            }
            let Some(session) = state.selected(start).filter(|s| s.phase == Phase::Reserved) else {
                return Err(invalid("voice start is no longer pending"));
            };
            session.deadline = session.deadline.map(|d| d.min(now + remaining.min(START)));
            let setup = state
                .setup
                .clone()
                .ok_or_else(|| invalid("voice is not configured"))?;
            state.checking = true;
            setup
        };
        let failed = remaining.is_zero()
            || remaining > START
            || guard["installation_id"] != setup.cfg.text("installation_id")
            || guard["interaction"] != start.interaction
            || guard["agent"] != start.agent
            || guard["voice"]["slot"] != start.agent
            || guard["voice"]["epoch"] != start.epoch
            || guard["voice"]["sequence"] != start.sequence
            || guard["connector_pid"] != std::process::id()
            || !runtime::birth(std::process::id())
                .is_ok_and(|birth| guard["connector_birth"] == birth)
            || guard["listener"] != json!(setup.pin.id)
            || !setup.pin.current()
            || ["generation", "operation", "endpoint"]
                .iter()
                .any(|field| guard[*field].as_str().is_none_or(str::is_empty))
            || !guard["deadline"].is_object()
            || !load_token(&setup.key_file).is_ok_and(|key| key == setup.key)
            || !super::call_speech::healthy()
            || !(setup.permissions)(&setup.cfg)
            || !self.current(start)
            || setup.helper.check().is_err();
        let mut state = self.lock();
        state.checking = false;
        if failed {
            if state.selected(start).is_some() {
                state.end();
            }
            return Err(invalid(
                "verify the voice room, permissions, speech key and media helper",
            ));
        }
        let Some(session) = state.selected(start).filter(|s| s.phase == Phase::Reserved) else {
            return Err(invalid("voice start expired during checks"));
        };
        session.permissions = Some(now + PERMISSIONS);
        session.challenge = json!({"voice_launch":guard});
        session.phase = Phase::Confirmed;
        Ok(())
    }

    pub(super) fn authorize(&self, packet: &Value) -> bool {
        let mut state = self.lock();
        let Some(session) = state.session.as_mut() else {
            return false;
        };
        if session.phase != Phase::Confirmed
            || session.scope.is_some()
            || session.challenge != *packet
        {
            return false;
        }
        session.phase = Phase::Launching;
        session.deadline = Some(Instant::now() + READY);
        true
    }

    pub(in crate::discord) fn arm(&self, start: &VoiceStart, scope: Value) -> io::Result<()> {
        let arm = runtime::random_id()?;
        let mut state = self.lock();
        let setup = state
            .setup
            .as_ref()
            .ok_or_else(|| invalid("voice unavailable"))?;
        let cfg = &setup.cfg;
        let present = state.present;
        let binding = &scope["binding"];
        let verified = scope["installation_id"] == cfg.text("installation_id")
            && scope["application_id"] == cfg.text("application_id")
            && scope["owner_id"] == cfg.text("owner_id")
            && scope["channel_id"] == cfg.text("dm_channel_id")
            && scope["supervisor_socket"] == cfg.text("daemon_socket")
            && scope["guild_id"].is_null()
            && scope["discussion_slot"] == start.agent
            && scope["launch"]["agent"] == start.agent
            && scope["launch"]["manager"]["native_cli"] == true
            && binding["provider"] == start.agent
            && binding["session"] == scope["session"]
            && binding["session_instance"] == scope["instance"]
            && binding["conversation_id"] == scope["launch"]["manager"]["conversation_id"]
            && [
                "session",
                "session_instance",
                "conversation_id",
                "native_session_id",
                "native_generation",
                "observation_generation",
                "login_epoch",
            ]
            .iter()
            .all(|field| binding[*field].as_str().is_some_and(|v| !v.is_empty()));
        let Some(session) = state
            .selected(start)
            .filter(|s| matches!(s.phase, Phase::Confirmed | Phase::Launching))
        else {
            return Err(invalid("voice start is no longer current"));
        };
        if !verified
            || session.scope.as_deref() != Some(&scope)
            || scope["control_generation"] != session.challenge["voice_launch"]["generation"]
            || scope["endpoint_id"] != session.challenge["voice_launch"]["endpoint"]
            || !scope["session"]
                .as_str()
                .and_then(|id| id.split_once('/'))
                .is_some_and(|(endpoint, local)| {
                    !local.is_empty() && session.challenge["voice_launch"]["endpoint"] == endpoint
                })
        {
            state.end();
            return Err(invalid("voice manager binding changed"));
        }
        let now = Instant::now();
        session.arm = arm;
        session.phase = if present {
            Phase::Waiting
        } else {
            Phase::Armed
        };
        session.deadline = Some(now + ARM);
        Ok(())
    }

    pub(in crate::discord) fn refresh(&self, start: &VoiceStart, scope: &Value) -> bool {
        let mut state = self.lock();
        let Some(session) = state.selected(start) else {
            return false;
        };
        if let Some(bound) = &session.scope {
            if bound.as_ref() != scope {
                state.end();
                return false;
            }
        } else if matches!(session.phase, Phase::Confirmed | Phase::Launching) {
            session.scope = Some(Arc::new(scope.clone()));
        } else {
            return false;
        }
        session.fresh = Some(Instant::now() + BINDING);
        true
    }

    pub(in crate::discord) fn current(&self, start: &VoiceStart) -> bool {
        self.lock().selected(start).is_some()
    }

    pub(in crate::discord) fn superseded(&self, start: &VoiceStart) -> bool {
        let state = self.lock();
        state.continuity.suspended()
            || state.epoch != start.epoch
            || state.previous != (start.interaction, start.sequence)
            || state.fence.0 >= start.interaction
            || state.fence.1 >= start.sequence
    }

    #[cfg(test)]
    pub(in crate::discord) fn scope(&self) -> Option<Value> {
        let state = self.lock();
        let session = state.session.as_ref()?;
        if session.arm.is_empty() {
            return None;
        }
        session.scope.as_deref().cloned()
    }

    pub(in crate::discord) fn release(&self, start: &VoiceStart) {
        let mut state = self.lock();
        if state.selected(start).is_some() {
            state.end();
        }
    }

    pub(in crate::discord) fn revoke(&self) {
        self.lock().end();
    }

    pub(in crate::discord) fn hangup(&self, epoch: u64, interaction: u64, sequence: u64) -> bool {
        let mut state = self.lock();
        if epoch == 0
            || epoch != state.epoch
            || interaction == 0
            || sequence == 0
            || interaction == state.fence.0
            || sequence == state.fence.1
            || state.automatic.is_some_and(|(since, entry)| {
                (interaction >> 22) < since
                    || sequence <= entry
                    || interaction <= state.fence.0
                    || sequence <= state.fence.1
            })
            || state
                .session
                .as_ref()
                .is_some_and(|s| interaction <= s.start.interaction || sequence <= s.start.sequence)
        {
            return false;
        }
        state.fence.0 = state.fence.0.max(interaction);
        state.fence.1 = state.fence.1.max(sequence);
        let stopped = state.session.is_some() || state.automatic.is_some();
        state.end();
        stopped
    }

    pub(in crate::discord) fn quiescent(&self) -> bool {
        let state = self.lock();
        state.session.is_none() && !state.checking && !state.draining
    }

    pub(in crate::discord) fn status(&self) -> &'static str {
        let state = self.lock();
        if state.continuity.suspended() {
            return "suspended";
        }
        if let Some(status) = &state.automatic_status {
            return match status.load(Ordering::Acquire) {
                _ if state.automatic.is_none() && state.draining => "ending",
                super::ACTIVE if state.automatic.is_some() => "active",
                super::WAITING if state.automatic.is_some() => "joining",
                super::WAITING => "waiting",
                _ => "unavailable",
            };
        }
        match state.session.as_ref().map(|s| s.phase) {
            Some(Phase::Reserved) => "pending",
            Some(Phase::Confirmed | Phase::Launching) => "agent starting",
            Some(Phase::Armed) => "armed",
            Some(Phase::Waiting) => "leave and re-enter",
            Some(Phase::Joining) => "joining",
            Some(Phase::Requested) => "join requested",
            Some(Phase::Present) => "bot present",
            Some(Phase::Ready) => "encrypted ready",
            Some(Phase::Rekey) => "rekeying",
            None if state.draining || state.checking => "ending",
            None if state.setup.is_none() || !state.room_ok => "unavailable",
            None => "waiting",
        }
    }

    pub(super) fn target(&self, room: &mut Room) -> Option<(VoiceStart, Value)> {
        let state = self.lock();
        let session = state.session.as_ref()?;
        let setup = state.setup.as_ref()?;
        if !matches!(session.phase, Phase::Armed | Phase::Waiting) {
            return None;
        }
        let mut scope = session.scope.as_deref()?.clone();
        room.arm();
        scope["voice_arm"] = json!({
            "id":session.arm,
            "guild_id":setup.cfg.0["calls"]["guild_id"],
            "room_id":setup.cfg.0["calls"]["room_id"],
            "registration":session.challenge["voice_launch"]["generation"],
            "endpoint":session.challenge["voice_launch"]["endpoint"],
        });
        Some((session.start.clone(), scope))
    }

    pub(super) fn permitted(&self, start: &VoiceStart) -> bool {
        self.lock()
            .selected(start)
            .is_some_and(|s| !s.arm.is_empty() && s.phase != Phase::Rekey)
    }

    pub(super) fn phase(&self, start: &VoiceStart, phase: Phase) -> bool {
        let mut state = self.lock();
        let Some(session) = state.selected(start) else {
            return false;
        };
        match (session.phase, phase) {
            (Phase::Armed | Phase::Waiting, Phase::Joining) => session.deadline = None,
            (Phase::Joining, Phase::Requested)
            | (Phase::Requested, Phase::Present)
            | (Phase::Present, Phase::Ready) => {}
            (Phase::Present | Phase::Ready, Phase::Present) => return true,
            (Phase::Ready, Phase::Rekey) => {
                session.permissions = None;
                session.deadline = Some(Instant::now() + START);
            }
            _ => return false,
        }
        session.phase = phase;
        if phase == Phase::Joining {
            state.draining = true;
            state.room_ok = false;
        }
        true
    }

    pub(super) fn refresh_due(&self, now: Instant) -> Option<(u64, Arc<Setup>)> {
        let state = self.lock();
        let session = state.session.as_ref()?;
        if session.phase != Phase::Rekey && now + Duration::from_secs(5) < session.permissions? {
            return None;
        }
        Some((session.start.sequence, state.setup.clone()?))
    }

    pub(super) fn refreshed(&self, sequence: u64, checked: Instant, allowed: bool) {
        let mut state = self.lock();
        if let Some(session) = state
            .session
            .as_mut()
            .filter(|s| s.start.sequence == sequence)
        {
            if session.phase == Phase::Rekey {
                if session.deadline.is_none_or(|d| checked + START < d) {
                    return;
                }
                session.phase = Phase::Armed;
            }
            if allowed {
                session.permissions = Some(checked + PERMISSIONS);
            } else {
                state.end();
            }
        }
    }
}

#[cfg(test)]
mod tests;
