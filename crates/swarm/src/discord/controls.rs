//! Owner controls share the personal Gateway and never require a manager turn.
mod actions;
mod authority;
pub(crate) use authority::authorize_control_start;
pub(in crate::discord) use authority::verify_selected;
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

// All writers observe the same three stamps. A late callback cannot mark another
// Gateway ready. The reader only clears its own epoch and never waits for a probe.
#[derive(Default)]
pub(in crate::discord) struct Gateway {
    epoch: AtomicU64,
    verified: AtomicU64,
    repaired: AtomicU64,
}

impl Gateway {
    fn ready(&self) -> bool {
        let epoch = self.epoch.load(Ordering::Acquire);
        epoch != 0
            && self.verified.load(Ordering::Acquire) == epoch
            && self.repaired.load(Ordering::Acquire) == epoch
            && self.epoch.load(Ordering::Acquire) == epoch
    }
}

struct State {
    place: Place,
    cfg: Config,
    api: Discord,
    registration: Registration,
    voice: VoiceControl,
    slots: OnceLock<Arc<slots::Workers>>,
    cache: Cache,
    gateway: Arc<Gateway>,
    transition: std::sync::Mutex<()>,
    permit: authority::Permit,
    stopped: AtomicBool,
    authorized: AtomicBool,
    notices: mpsc::SyncSender<Notice>,
}

pub(super) const ANSWER_RECEIPT: &str = "Answer saved. Check /swarm pending for delivery.";
pub(super) const REPLY_GUIDANCE: &str =
    "I couldn’t verify the original message. Send a new DM with your request.";

enum Notice {
    Saved(String),
    Message {
        key: u64,
        text: String,
    },
    Arm {
        key: u64,
        start: VoiceStart,
        text: String,
    },
}

impl State {
    fn current(&self, epoch: u64, generation: &str) -> bool {
        self.local_epoch(epoch, generation)
            && self.gateway.verified.load(Ordering::Acquire) == epoch
    }
    fn local_epoch(&self, epoch: u64, generation: &str) -> bool {
        !self.stopped.load(Ordering::Acquire)
            && epoch != 0
            && self.gateway.epoch.load(Ordering::Acquire) == epoch
            && self.registration.generation == generation
            && self.authorized.load(Ordering::Acquire)
    }
    fn activate(&self, epoch: u64, verified: bool) {
        let _transition = self.transition.lock().unwrap();
        if let Some(workers) = self.slots.get() {
            workers.invalidate();
        }
        self.voice.connect(epoch);
        self.gateway.verified.store(
            if verified && self.authorized.load(Ordering::Acquire) {
                epoch
            } else {
                0
            },
            Ordering::Release,
        );
        self.gateway.epoch.store(epoch, Ordering::Release);
    }

    fn restore(&self, epoch: u64) {
        let _transition = self.transition.lock().unwrap();
        if self.local_epoch(epoch, &self.registration.generation) {
            self.gateway.verified.store(epoch, Ordering::Release);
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
    fn check_command(&self, event: &Event) -> io::Result<()> {
        self.check(event)?;
        self.verify_generation(event.epoch, &event.generation)?;
        self.check(event)
    }
    fn verify_generation(&self, epoch: u64, generation: &str) -> io::Result<()> {
        if !self.current(epoch, generation) {
            return Err(stale());
        }
        if let Err(error) =
            registration::verify_command(&self.place, &self.cfg, &self.api, &self.registration)
        {
            self.unverified(epoch);
            return Err(error);
        }
        self.current(epoch, generation)
            .then_some(())
            .ok_or_else(stale)
    }
    fn unverified(&self, epoch: u64) {
        let _transition = self.transition.lock().unwrap();
        if epoch != 0
            && self.gateway.epoch.load(Ordering::Acquire) == epoch
            && self
                .gateway
                .verified
                .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            if let Some(workers) = self.slots.get() {
                workers.invalidate();
            }
            self.voice.revoke();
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
        // A held remote check still permits a safe status reply and immediate hangup.
        self.state.local_epoch(epoch, generation)
    }
    fn disconnected(&self, epoch: u64) {
        let s = &self.state;
        if s.gateway
            .epoch
            .compare_exchange(epoch, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            s.voice.disconnect(epoch);
        }
    }
    fn read(&self, event: &Event) -> String {
        let s = &self.state;
        if !s.current(event.epoch, &event.generation) {
            return "Controls paused while Discord registration is checked. Text messages still work. Check swarm discord controls show locally.".into();
        }
        let voice = if s.cfg.0["calls"].is_object() {
            s.voice.status()
        } else {
            "off"
        };
        s.cache
            .read(&event.command, voice, s.gateway.ready(), s.vm())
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
            _ if !s.gateway.ready() => {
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
        lease: &std::fs::File,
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
            gateway: Default::default(),
            transition: Default::default(),
            permit: Default::default(),
            stopped: AtomicBool::new(false),
            authorized: AtomicBool::new(true),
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
        let listener = authority::Listener::open(&place.dir, lease)?;
        this.spawn("controls-permit", move |s| listener.serve(s))?;
        this.spawn("controls-grant", actions::authority)?;
        this.spawn("controls-remote", actions::remote)?;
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
            s.gateway.clone(),
            Arc::new(move |cfg, inbox, dispatcher, tickets, history_ready| {
                if let Some(s) = weak.upgrade() {
                    s.cache.capture(
                        cfg,
                        inbox,
                        dispatcher,
                        tickets,
                        s.gateway.ready() && history_ready,
                        !history_ready,
                    );
                }
            }),
        )?;
        s.slots
            .set(Arc::new(slots))
            .map_err(|_| invalid("duplicate Discord slot owner"))?;
        let weak = Arc::downgrade(s);
        s.voice
            .set_transcript_handler(Arc::new(move |agent, origin, text| {
                let s = weak.upgrade().ok_or_else(stale)?;
                let result = s
                    .slots
                    .get()
                    .ok_or_else(stale)?
                    .writer(agent)?
                    .transcript(origin, text);
                if result.is_err() {
                    let text =
                        "Voice stopped. The last utterance wasn’t saved. Please send it in a DM."
                            .to_owned();
                    s.cache.result(text.clone());
                    let _ = s.notices.try_send(Notice::Message {
                        key: crate::ipc::spawn::now_ms(),
                        text,
                    });
                }
                result
            }));
        Ok(())
    }

    pub(super) fn connect(&mut self, verified: bool) -> io::Result<(VoiceControl, Arc<Callbacks>)> {
        self.disconnect();
        let s = &self.endpoint.state;
        self.epoch = self
            .epoch
            .checked_add(1)
            .ok_or_else(|| invalid("Discord epoch overflow"))?;
        s.activate(self.epoch, verified);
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
        self.endpoint.state.gateway.epoch.load(Ordering::Acquire) == self.epoch
    }
    pub(super) fn supervisor_update(&self, required: bool) {
        self.endpoint
            .state
            .cache
            .update_required
            .store(required, Ordering::Release);
    }
    pub(super) fn verify_remote(&self) -> bool {
        actions::verified(&self.endpoint.state)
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
            s.gateway.ready(),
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
        if self.connected() && s.authorized.load(Ordering::Acquire) {
            s.gateway.repaired.fetch_max(self.epoch, Ordering::Release);
        }
    }

    pub(super) fn status(&self) -> Value {
        let s = &self.endpoint.state;
        json!({"supported":true,"generation":s.registration.generation,
            "active":s.current(self.epoch,&s.registration.generation),
            "ready":s.current(self.epoch,&s.registration.generation) && s.gateway.ready(),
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
        if let Some(id) = inbox.take_reply_acknowledgement()?
            && let Ok(key) = id.parse()
        {
            s.cache.result(ANSWER_RECEIPT.to_owned());
            let _ = s.notices.try_send(Notice::Message {
                key,
                text: ANSWER_RECEIPT.to_owned(),
            });
        }
        if let Some(id) = inbox.take_reply_guidance()?
            && let Ok(key) = id.parse()
        {
            let _ = s.notices.try_send(Notice::Message {
                key,
                text: REPLY_GUIDANCE.into(),
            });
        }
        s.cache.capture(
            &s.cfg,
            inbox,
            dispatcher,
            &mut self.tickets,
            s.gateway.ready(),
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
    fn verify_reply(&self, generation: &str) -> bool {
        self.as_ref().is_some_and(|p| {
            p.endpoint
                .state
                .verify_generation(p.epoch, generation)
                .is_ok()
        })
    }
    fn pending(&self, primary: &Inbox) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        for slot in ["codex", "claude"] {
            // The slot writer independently checks decisions, watches, sends and their sources.
            // Only a changed human revision needs a new intake pin in primary.
            let Ok(Some(data)) = primary.selected_snapshot(slot) else {
                continue;
            };
            for (id, row) in data["messages"].as_object().unwrap() {
                if matches!(field(row, "state"), "prepared" | "cancelled")
                    && row["reply_target"].is_object()
                    && primary.late_data()["reply_routes"][id]["slot"] == slot
                {
                    ids.push(id.clone());
                }
            }
        }
        Ok(ids)
    }

    fn locate(&self, primary: &Inbox, id: &str) -> io::Result<Option<(String, Value)>> {
        let mut found = None;
        for slot in ["codex", "claude"] {
            if let Some(data) = primary.selected_snapshot(slot)?
                && let Some(original) = receipt::reply_original(&data, id)?
                && found.replace((slot.into(), original)).is_some()
            {
                return Err(stale());
            }
        }
        Ok(found)
    }

    fn changed(&self, primary: &Inbox, id: &str) {
        let Some(slots) = self.as_ref().and_then(|p| p.endpoint.state.slots.get()) else {
            return;
        };
        for slot in ["codex", "claude"] {
            if let Ok(Some(writer)) = slots.retained(slot)
                && primary.selected_snapshot(slot).map_or(true, |data| {
                    data.is_some_and(|d| {
                        !d["messages"][id].is_null()
                            || receipt::presentation::reserved(&d, id)
                            || d["messages"]
                                .as_object()
                                .unwrap()
                                .values()
                                .any(|row| row["reply_target"]["message_id"] == id)
                            || d["decisions"].as_object().is_some_and(|rows| {
                                rows.values().any(|card| card["answer"]["id"] == id)
                            })
                    })
                })
            {
                let _ = writer.request_repair();
            }
        }
    }

    fn admit(&self, slot: &str, source: &Value, target: &Value) -> io::Result<Option<Value>> {
        let writer = self
            .as_ref()
            .and_then(|p| p.endpoint.state.slots.get())
            .ok_or_else(stale)?
            .retained(slot)?
            .ok_or_else(stale)?;
        let (source, target) = (source.clone(), target.clone());
        let personal = self.as_ref().ok_or_else(stale)?;
        let state = personal.endpoint.state.clone();
        let epoch = personal.epoch;
        let row = writer.repair(move |cfg, inbox, api, _| {
            Ok(inbox
                .admit_routed(
                    &source,
                    &target,
                    |id| api.owner_message(cfg, id),
                    |generation| state.verify_generation(epoch, generation).is_ok(),
                )?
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
        writer.repair(move |_, inbox, _, _| {
            if !inbox.refresh_personal(&id, None, |_| Ok(None))? {
                inbox.withdraw(&id)?;
            }
            Ok(Value::Null)
        })?;
        Ok(())
    }

    fn observe(&self, primary: &mut Inbox, message: &Value, via: Observation) -> io::Result<()> {
        let Some(slot) = primary.pin_observation(message)? else {
            return Ok(());
        };
        if let Some(slots) = self.as_ref().and_then(|p| p.endpoint.state.slots.get())
            && let Ok(Some(writer)) = slots.retained(&slot)
        {
            // The durable nonce pin is released only on read-back by the intake writer.
            let _ = writer.observe(message.clone(), via);
        }
        Ok(())
    }
}
