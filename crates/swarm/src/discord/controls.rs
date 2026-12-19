//! Owner controls share the personal Gateway and never require a manager turn.
mod actions;
pub(in crate::discord) mod callbacks;
mod launch;
mod projection;
pub(in crate::discord) mod registration;
pub(crate) mod schema;
pub(in crate::discord) mod slots;
pub(crate) use launch::verify_control_intent;

use super::{
    call_room::Continuity,
    call_runtime::{VoiceControl, VoiceStart},
    config::{Config, Place, invalid},
    dispatcher::Dispatcher,
    receipt::{self, Inbox, Observation, PersonalTargets, queue::Tickets},
    rest::Discord,
};
use crate::ipc::field;
use callbacks::{Callbacks, Handler, Reservation};
use projection::{Cache, Target};
use registration::Registration;
use schema::{Command, Event};
use serde_json::{Value, json};
use std::{
    io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

struct State {
    place: Place,
    cfg: Config,
    api: Discord,
    registration: Registration,
    voice: VoiceControl,
    slots: OnceLock<Arc<slots::Workers>>,
    cache: Cache,
    epoch: AtomicU64,
    stopped: AtomicBool,
    authorized: AtomicBool,
    ready: AtomicBool,
    notices: mpsc::SyncSender<Notice>,
}

enum Notice {
    Saved(String),
    Message { key: u64, text: String },
}

impl State {
    fn current(&self, epoch: u64, generation: &str) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && epoch != 0
            && self.epoch.load(Ordering::Acquire) == epoch
            && self.registration.generation == generation
            && self.authorized.load(Ordering::Acquire)
    }
    fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
        if let Some(workers) = self.slots.get() {
            workers.set_ready(ready);
        }
    }
    fn vm(&self) -> bool {
        self.cfg.text("project_access") == "vm"
    }
    fn done(&self, event: &Event, text: String) {
        if !self.current(event.epoch, &event.generation) {
            return;
        }
        if text.encode_utf16().count() <= 350 {
            self.cache.result(text.clone());
        }
        let _ = self.notices.try_send(Notice::Message {
            key: event.id,
            text,
        });
    }
    fn check(&self, event: &Event) -> io::Result<()> {
        if !self.current(event.epoch, &event.generation)
            || event.received_at.elapsed() >= Duration::from_secs(10)
        {
            Err(invalid("Expired Discord interaction"))
        } else {
            Ok(())
        }
    }
    fn local_grant(&self) -> bool {
        self.api.verify_credential(&self.cfg).is_ok()
            && self.place.load().is_ok_and(|cfg| cfg.0 == self.cfg.0)
            && registration::current(&self.place, &self.cfg)
                .ok()
                .flatten()
                .as_ref()
                == Some(&self.registration)
    }
}

// Count the in-flight effect and tickets waiting for HTTP acknowledgement, not just queued work.
struct Permit(Arc<AtomicUsize>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}
struct Arm {
    control: VoiceControl,
    start: Option<VoiceStart>,
}
impl Drop for Arm {
    fn drop(&mut self) {
        if let Some(start) = self.start.take() {
            self.control.release(&start);
        }
    }
}
struct Job {
    _permit: Permit,
    event: Event,
    target: Option<Target>,
    arm: Option<Arm>,
}
struct Lane {
    active: Arc<AtomicUsize>,
    sender: mpsc::SyncSender<Job>,
    limit: usize,
}
impl Lane {
    fn new(limit: usize) -> (Self, mpsc::Receiver<Job>) {
        let (sender, receiver) = mpsc::sync_channel(limit);
        (
            Self {
                sender,
                limit,
                active: Default::default(),
            },
            receiver,
        )
    }
    fn reserve(
        &self,
        target: Option<Target>,
        arm: Option<Arm>,
    ) -> Result<Reservation, &'static str> {
        self.active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .map_err(|_| "Busy. Nothing started. Check /swarm status.")?;
        let permit = Permit(self.active.clone());
        let sender = self.sender.clone();
        Ok(Box::new(move |event| {
            let _ = sender.try_send(Job {
                _permit: permit,
                event,
                target,
                arm,
            });
        }))
    }
}

struct Endpoint {
    state: Arc<State>,
    launch: Lane,
    voice: Lane,
    primary: Lane,
    linked: Lane,
}

impl Handler for Endpoint {
    fn current(&self, epoch: u64, generation: &str) -> bool {
        self.state.current(epoch, generation)
    }
    fn disconnected(&self, epoch: u64) {
        let s = &self.state;
        if s.epoch
            .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            s.set_ready(false);
            s.voice.disconnect(epoch);
        }
    }
    fn read(&self, event: &Event) -> String {
        let s = &self.state;
        let voice = if s.registration.command_voice {
            s.voice.status()
        } else if s.cfg.0["calls"].is_object() {
            "automatic"
        } else {
            "off"
        };
        s.cache.read(
            &event.command,
            voice,
            s.ready.load(Ordering::Acquire),
            s.vm(),
        )
    }
    fn reserve(&self, event: &Event) -> Result<Reservation, &'static str> {
        let s = &self.state;
        if !s.current(event.epoch, &event.generation) {
            return Err("This control is no longer active.");
        }
        match &event.command {
            Command::Spawn { .. } if s.vm() => self.launch.reserve(None, None),
            Command::Spawn { .. } => Err("Agent launch requires a locally authorized VM project."),
            Command::Voice { .. }
                if !s.vm() || !s.registration.command_voice || s.slots.get().is_none() =>
            {
                Err("Set up a private room and enable command voice locally. No agent started.")
            }
            _ if !s.ready.load(Ordering::Acquire) => {
                Err("Message history is still being checked. No action taken.")
            }
            Command::Voice { agent } => {
                let start=s.voice.reserve(event.epoch,event.id,event.sequence,agent)
                    .map_err(|_|match s.voice.status(){
                        "suspended"=>"Calls are suspended. Restart the connector locally to allow calls.",
                        "unavailable"=>"Check the configured room, permissions, media helper and speech key.",
                        _=>"A call is pending or active. Use /swarm hangup before starting another.",
                    })?;
                self.voice.reserve(
                    None,
                    Some(Arm {
                        control: s.voice.clone(),
                        start: Some(start),
                    }),
                )
            }
            Command::Watch { .. } | Command::Cancel { .. } | Command::Button { .. } => {
                let target = s
                    .cache
                    .resolve(&event.command)
                    .ok_or("This view is stale. Reopen /swarm queue or /swarm pending.")?;
                let lane = if target.slot == "primary" {
                    &self.primary
                } else {
                    &self.linked
                };
                lane.reserve(Some(target), None)
            }
            _ => Err("Unsupported control."),
        }
    }
    fn hangup(&self, event: &Event) -> bool {
        self.state
            .voice
            .hangup(event.epoch, event.id, event.sequence)
    }
}

pub(super) struct Personal {
    endpoint: Arc<Endpoint>,
    inbox_jobs: mpsc::Receiver<Job>,
    workers: Vec<thread::JoinHandle<()>>,
    tickets: Tickets,
    callbacks: Option<Arc<Callbacks>>,
    epoch: u64,
}

impl Personal {
    pub(super) fn start(
        place: &Place,
        cfg: &Config,
        api: &Discord,
        registration: Registration,
        continuity: &Continuity,
    ) -> io::Result<Self> {
        let (notices, mail) = mpsc::sync_channel(32);
        let (launch, launch_jobs) = Lane::new(1);
        let (voice, voice_jobs) = Lane::new(1);
        let (primary, inbox_jobs) = Lane::new(8);
        let (linked, other_jobs) = Lane::new(8);
        let state = Arc::new(State {
            place: place.bound(cfg)?,
            cfg: cfg.clone(),
            api: api.clone(),
            voice: VoiceControl::new(continuity),
            slots: OnceLock::new(),
            cache: Cache::new(cfg, registration.generation.clone()),
            epoch: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            authorized: AtomicBool::new(true),
            ready: AtomicBool::new(false),
            registration,
            notices,
        });
        let endpoint = Arc::new(Endpoint {
            state,
            launch,
            voice,
            primary,
            linked,
        });
        let mut this = Self {
            endpoint,
            inbox_jobs,
            workers: Vec::new(),
            tickets: Tickets::default(),
            callbacks: None,
            epoch: 0,
        };
        this.spawn("controls-grant", actions::authority)?;
        this.spawn("controls-roster", actions::roster)?;
        this.spawn("controls-sends", move |s| actions::notices(s, mail))?;
        this.spawn("controls-launch", move |s| {
            actions::launches(s, launch_jobs)
        })?;
        this.spawn("controls-voice", move |s| actions::voices(s, voice_jobs))?;
        this.spawn("controls-linked", move |s| actions::linked(s, other_jobs))?;
        Ok(this)
    }

    fn spawn(
        &mut self,
        name: &str,
        run: impl FnOnce(Arc<State>) + Send + 'static,
    ) -> io::Result<()> {
        let state = self.endpoint.state.clone();
        self.workers.push(
            thread::Builder::new()
                .name(name.into())
                .spawn(move || run(state))?,
        );
        Ok(())
    }

    pub(super) fn open_slots(&self) -> io::Result<()> {
        let s = &self.endpoint.state;
        if !s.registration.command_voice || s.slots.get().is_some() {
            return Ok(());
        }
        let weak = Arc::downgrade(s);
        let slots = slots::Workers::start(
            &s.place.dir,
            &s.cfg,
            &s.api,
            s.voice.clone(),
            Arc::new(move |cfg, inbox, dispatcher, tickets| {
                if let Some(s) = weak.upgrade() {
                    s.cache.capture(
                        cfg,
                        inbox,
                        dispatcher,
                        tickets,
                        s.ready.load(Ordering::Acquire),
                        false,
                    );
                }
            }),
        )?;
        s.slots
            .set(Arc::new(slots))
            .map_err(|_| invalid("duplicate Discord slot owner"))
    }

    pub(super) fn connect(&mut self) -> io::Result<(VoiceControl, Arc<Callbacks>)> {
        self.disconnect();
        let s = &self.endpoint.state;
        self.epoch = self
            .epoch
            .checked_add(1)
            .ok_or_else(|| invalid("Discord epoch overflow"))?;
        s.voice.connect(self.epoch);
        s.epoch.store(self.epoch, Ordering::Release);
        let callbacks = Arc::new(Callbacks::start(
            &s.cfg,
            s.api.clone(),
            &s.registration.command_id,
            &s.registration.generation,
            self.epoch,
            self.endpoint.clone(),
        )?);
        self.callbacks = Some(callbacks.clone());
        Ok((s.voice.clone(), callbacks))
    }

    pub(super) fn connected(&self) -> bool {
        self.endpoint.state.epoch.load(Ordering::Acquire) == self.epoch
    }
    pub(super) fn revoke_voice(&self) {
        self.endpoint.state.voice.revoke();
    }
    pub(super) fn project_routes(&self, status: &mut Value) {
        self.endpoint.state.cache.project_routes(status);
    }
    pub(super) fn refresh(&mut self, inbox: &Inbox, dispatcher: Option<&Dispatcher>, held: bool) {
        let s = &self.endpoint.state;
        s.cache.capture(
            &s.cfg,
            inbox,
            dispatcher,
            &mut self.tickets,
            s.ready.load(Ordering::Acquire),
            held,
        );
    }
    pub(super) fn disconnect(&mut self) {
        self.tickets = Tickets::default();
        if let Some(c) = self.callbacks.take() {
            c.cancel();
        }
    }

    pub(super) fn ready(&self) {
        let s = &self.endpoint.state;
        if s.current(self.epoch, &s.registration.generation) {
            s.set_ready(true);
        }
    }

    pub(super) fn status(&self) -> Value {
        let s = &self.endpoint.state;
        json!({"supported":true,"generation":s.registration.generation,
            "active":s.authorized.load(Ordering::Acquire),
            "ready":s.ready.load(Ordering::Acquire),
            "quiescent":s.voice.quiescent(),
            "missed":self.callbacks.as_ref().map_or(0,|c|c.missed())})
    }

    pub(super) fn tick(
        &mut self,
        inbox: &mut Inbox,
        dispatcher: Option<&Dispatcher>,
        held: bool,
    ) -> io::Result<()> {
        let s = &self.endpoint.state;
        if !s.authorized.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Ok(job) = self.inbox_jobs.try_recv() {
            let result = actions::apply(s, &job, &s.cfg, inbox, &s.api, &mut self.tickets);
            s.done(
                &job.event,
                result.unwrap_or_else(|_| {
                    "Could not confirm this action. Check its current state.".into()
                }),
            );
            inbox.ensure_healthy()?;
        }
        if let Some(id) = inbox.take_reply_guidance()?
            && let Ok(key) = id.parse()
        {
            let _ = s.notices.try_send(Notice::Message {
                key,
                text: "I couldn’t verify the original message. Send a new DM with your request."
                    .into(),
            });
        }
        s.cache.capture(
            &s.cfg,
            inbox,
            dispatcher,
            &mut self.tickets,
            s.ready.load(Ordering::Acquire),
            held,
        );
        Ok(())
    }

    pub(super) fn saved(&self, id: &str) {
        let _ = self
            .endpoint
            .state
            .notices
            .try_send(Notice::Saved(id.to_owned()));
    }

    pub(super) fn command_voice(&self) -> bool {
        self.endpoint.state.registration.command_voice
    }
    pub(super) fn transcript(&self, origin: Value, text: String) -> io::Result<()> {
        let s = &self.endpoint.state;
        let scope = s.voice.scope().ok_or_else(stale)?;
        let slot = field(&scope["launch"], "agent");
        s.slots
            .get()
            .ok_or_else(stale)?
            .writer(slot)?
            .transcript(origin, text)
    }
}

impl Drop for Personal {
    fn drop(&mut self) {
        self.endpoint.state.stopped.store(true, Ordering::Release);
        self.disconnect();
        for worker in self.workers.drain(..) {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn stale() -> io::Error {
    invalid("Personal discussion no longer available")
}

impl PersonalTargets for Option<Personal> {
    fn pending(&self) -> io::Result<Vec<String>> {
        let Some(slots) = self.as_ref().and_then(|p| p.endpoint.state.slots.get()) else {
            return Ok(vec![]);
        };
        let mut ids = Vec::new();
        for slot in ["codex", "claude"] {
            if let Some(writer) = slots.retained(slot)? {
                let rows = writer.apply(|_, inbox, _, _| {
                    Ok(json!(
                        inbox
                            .pending_ids()
                            .into_iter()
                            .map(|id| id.to_string())
                            .collect::<Vec<_>>()
                    ))
                })?;
                ids.extend(serde_json::from_value::<Vec<String>>(rows)?);
            }
        }
        Ok(ids)
    }

    fn locate(&self, id: &str) -> io::Result<Option<(String, Value)>> {
        let Some(slots) = self.as_ref().and_then(|p| p.endpoint.state.slots.get()) else {
            return Ok(None);
        };
        let mut found = None;
        for slot in ["codex", "claude"] {
            if let Some(writer) = slots.retained(slot)? {
                let id = id.to_owned();
                let original = writer.apply(move |_, inbox, _, _| {
                    Ok(receipt::reply_original(inbox.late_data(), &id)?.unwrap_or_default())
                })?;
                if !original.is_null() && found.replace((slot.into(), original)).is_some() {
                    return Err(stale());
                }
            }
        }
        Ok(found)
    }

    fn admit(&self, slot: &str, source: &Value, target: &Value) -> io::Result<Option<Value>> {
        let writer = self
            .as_ref()
            .and_then(|p| p.endpoint.state.slots.get())
            .ok_or_else(stale)?
            .retained(slot)?
            .ok_or_else(stale)?;
        let (source, target) = (source.clone(), target.clone());
        let row = writer.apply(move |cfg, inbox, api, _| {
            Ok(inbox
                .admit_routed(&source, &target, |id| api.owner_message(cfg, id))?
                .unwrap_or_default())
        })?;
        Ok((!row.is_null()).then_some(row))
    }

    fn withdraw(&self, slot: &str, id: &str) -> io::Result<()> {
        let writer = self
            .as_ref()
            .and_then(|p| p.endpoint.state.slots.get())
            .ok_or_else(stale)?
            .retained(slot)?
            .ok_or_else(stale)?;
        let id = id.to_owned();
        writer.apply(move |_, inbox, _, _| {
            inbox.withdraw(&id)?;
            Ok(Value::Null)
        })?;
        Ok(())
    }

    fn observe(&self, message: &Value, via: Observation) -> io::Result<()> {
        let Some(slots) = self.as_ref().and_then(|p| p.endpoint.state.slots.get()) else {
            return Ok(());
        };
        for slot in ["codex", "claude"] {
            if let Some(writer) = slots.retained(slot)? {
                let message = message.clone();
                writer.apply(move |_, inbox, _, _| {
                    inbox.observe(&message, via)?;
                    Ok(Value::Null)
                })?;
            }
        }
        Ok(())
    }
}
