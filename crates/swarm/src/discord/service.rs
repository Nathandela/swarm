//! Discord connector. Personal calls and guild worker admissions each own their Gateway event order.
use super::config::{Config, Place, invalid, snowflake};
use super::controls::{Personal, registration};
use super::enrolled_worker::authority::Service as Authority;
use super::{
    dispatcher::Dispatcher,
    gateway,
    receipt::{Inbox, Observation, PersonalTargets},
    rest::Discord,
};
use crate::socket::DeadlineReader;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(super) mod routes;

const STOP_WAIT: Duration = Duration::from_secs(2);

pub(super) fn run(place: &Place, cfg: &Config, unattended: bool) -> io::Result<()> {
    let personal = cfg.text("mode") == "personal";
    if !personal && !super::guild::enabled(cfg) {
        return Err(io::Error::other(
            "the Rust foreground connector requires an owner DM or enrolled guild with a configured owner",
        ));
    }
    let (lease, _app_lease, listener) = place.claim(cfg)?;
    let mut bridge = Bridge::new(place.dir.join("bridge.sock"), listener)?;
    let lock = lease.metadata()?;
    bridge.lock_id = (lock.dev(), lock.ino());
    let _call_listener = super::call_runtime::listen(cfg, &place.dir, &bridge.calls)?;
    let api = Discord::connect(cfg)?;
    api.verify_app(cfg)?;
    let mut initial = None;
    if personal {
        api.verify_dm(cfg, None)?;
        match registration::current(place, cfg) {
            Ok(Some(reg)) => {
                let mut controls = Personal::start(place, cfg, &api, reg, &bridge.calls, &lease)?;
                let verified = controls.verify_remote();
                if !verified {
                    eprintln!("discord: command verification pending, serving text only");
                }
                // Serve reads before any inbox, supervisor or dispatcher recovery, even with calls enabled.
                match gateway::open(cfg) {
                    Ok((socket, cursor)) => {
                        let (voice, callbacks) = controls.connect(verified)?;
                        initial = Some(super::call_runtime::Driver::start_with_controls(
                            socket,
                            cursor,
                            cfg,
                            &place.dir,
                            None,
                            &bridge.calls,
                            voice,
                            Some(callbacks),
                        ));
                    }
                    Err(e) if budget_pause(&e).is_some() => {}
                    Err(e) => return Err(e),
                }
                bridge.controls = Some(controls);
            }
            Ok(None) => {}
            Err(_) => eprintln!("discord: personal commands unverified, serving text only"),
        }
    }
    if cfg.managed()
        && let Err(err) = super::unit::ensure_supervisor(cfg, unattended)
    {
        if !personal {
            return Err(err);
        }
        eprintln!("discord: supervisor unavailable, saving verified personal messages");
    }
    let mut inbox = Inbox::open(&place.dir, cfg)?;
    if personal {
        inbox.retention_lease = Some(lease.try_clone()?);
    }
    if unattended
        && cfg.managed()
        && let Err(error) = super::linked_board::record(&place.dir)
    {
        eprintln!("discord: main board registration: {error}");
    }
    if personal {
        run_personal(place, cfg, bridge, inbox, api, initial)
    } else {
        run_guild(place, cfg, bridge, inbox, api, VecDeque::new())
    }
}

fn run_personal(
    place: &Place,
    cfg: &Config,
    mut bridge: Bridge,
    mut inbox: Inbox,
    api: Discord,
    mut initial: Option<super::call_runtime::Driver>,
) -> io::Result<()> {
    if inbox.replies_floor().is_none() {
        let baseline = api.owner_history(cfg, "", 1)?;
        let baseline = baseline
            .first()
            .and_then(|message| message["id"].as_str())
            .unwrap_or("");
        inbox.enable_replies(baseline)?;
    }
    if let Some(controls) = &bridge.controls
        && controls.open_slots().is_err()
    {
        eprintln!("discord: selected voice discussions unavailable, preserving primary text");
    }
    let (mut dispatcher, enrolled) = bridge
        .dispatcher(open_dispatcher(cfg, &inbox, &place.dir))
        .unzip();
    let mut _enrolled = enrolled.flatten();
    let mut reprobe = Reprobe::deferred();
    let mut pending_event = None;
    let mut dispatch_wait = None;
    let mut worker_read_after = None;
    let mut worker_send = None;
    let mut retry_route = None;
    let mut next_repair = Instant::now();
    let mut reconnect = false;
    'gateway: loop {
        let connection = if let Some(driver) = initial.take() {
            let scope = if cfg.0["calls"]["mode"] == "personal" {
                dispatcher.as_ref().map(|d| d.scope(cfg))
            } else {
                None
            };
            if let Some(scope) = &scope {
                driver.adopt_personal_scope(scope.clone())?;
            }
            Some((driver, scope))
        } else {
            personal_gateway(
                place,
                cfg,
                &mut bridge,
                &mut inbox,
                dispatcher.as_ref(),
                reconnect,
            )?
        };
        let Some((driver, mut scope)) = connection else {
            return Ok(());
        };
        reconnect = true;
        let mut backoff = Backoff::default();
        while let Err(error) = repair(
            &mut inbox,
            |before| api.owner_history(cfg, before, 100),
            |id| api.owner_message(cfg, id),
            &bridge.controls,
        ) {
            inbox.ensure_healthy()?;
            driver
                .discussion_ready
                .store(false, std::sync::atomic::Ordering::Release);
            if let Some(controls) = &mut bridge.controls {
                controls.refresh(&inbox, dispatcher.as_ref(), true);
                if !controls.connected() {
                    continue 'gateway;
                }
            }
            if serve_for(&bridge, cfg, &mut inbox, backoff.after(&error))? {
                return Ok(());
            }
            if driver.disconnected() {
                continue 'gateway;
            }
        }
        if let Some(controls) = &bridge.controls {
            controls.ready();
        }
        if dispatcher.is_none() {
            eprintln!(
                "discord: personal Gateway connected. Verified requests are queued locally pending native dispatcher support."
            );
        }
        let mut next = Instant::now();
        loop {
            if let Some(controls) = &mut bridge.controls {
                controls.tick(
                    &mut inbox,
                    dispatcher.as_ref(),
                    held(&dispatch_wait, dispatcher.as_ref()),
                )?;
            } else {
                text_reply_notice(place, cfg, &api, &mut inbox)?;
            }
            if bridge.serve(
                cfg,
                &mut inbox,
                driver.sequence.load(std::sync::atomic::Ordering::Acquire),
                routes::View {
                    connected: true,
                    primary: dispatcher.is_some(),
                    selected: dispatcher.as_ref(),
                    history_ready: true,
                    unhealthy: held(&dispatch_wait, dispatcher.as_ref()),
                    additional: &[],
                },
                driver.status(),
            )? {
                return Ok(());
            }
            if let Some(event) = pending_event.take() {
                match ingest_personal(cfg, &mut inbox, &event, &api, &bridge.controls) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        pending_event = Some(event);
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            let wait = next
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(200));
            match driver.inbound.recv_timeout(wait) {
                Ok(Ok(super::call_runtime::Ingress::Discord(event))) => {
                    match ingest_personal(cfg, &mut inbox, &event, &api, &bridge.controls) {
                        Ok(()) => {}
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            pending_event = Some(event)
                        }
                        Err(error) => return Err(error),
                    }
                    // Drain the ordered Gateway feed before scheduling native work.
                    continue;
                }
                Ok(Ok(super::call_runtime::Ingress::Transcript(origin, text))) => {
                    if let Some(scope) = &scope
                        && ready(
                            &inbox,
                            true,
                            held(&dispatch_wait, dispatcher.as_ref()),
                            scope,
                        )
                        && super::call_runtime::verify_live(&place.dir, &origin).is_ok()
                    {
                        inbox.admit_voice(scope, origin, &text)?;
                    }
                    continue;
                }
                Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    continue 'gateway;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= next {
                if Instant::now() >= next_repair {
                    let _ = inbox.retry_personal(
                        |id| api.owner_message(cfg, id),
                        &bridge.controls,
                        &mut retry_route,
                    );
                    inbox.ensure_healthy()?;
                    next_repair = Instant::now() + Duration::from_secs(5);
                }
                if let Err(error) = super::worker::tick(
                    cfg,
                    &mut inbox,
                    &api,
                    &mut worker_read_after,
                    &mut worker_send,
                ) {
                    inbox.ensure_healthy()?;
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) {
                        return Err(error);
                    }
                }
                let mut waiting = false;
                if let Some(dispatcher) = &dispatcher {
                    waiting = note_dispatch_wait(
                        &mut dispatch_wait,
                        dispatcher.tick_calls(cfg, &mut inbox, &api, Some((&place.dir, &driver))),
                    );
                    inbox.ensure_healthy()?;
                    driver.discussion_ready.store(
                        scope.as_ref().is_some_and(|scope| {
                            ready(&inbox, true, held(&dispatch_wait, Some(dispatcher)), scope)
                        }),
                        std::sync::atomic::Ordering::Release,
                    );
                } else {
                    match reprobe.tick(&mut bridge, cfg, &mut inbox, &api, |inbox| {
                        open_dispatcher(cfg, inbox, &place.dir)
                    }) {
                        Ok(Some((found, authority))) => {
                            eprintln!(
                                "discord: native dispatcher is available; adopting it on this Gateway"
                            );
                            _enrolled = authority;
                            if cfg.0["calls"]["mode"] == "personal" {
                                if bridge.controls.is_none() {
                                    dispatcher = Some(found);
                                    continue 'gateway;
                                }
                                let adopted = found.scope(cfg);
                                driver.adopt_personal_scope(adopted.clone())?;
                                scope = Some(adopted);
                            }
                            dispatcher = Some(found);
                        }
                        // A notice that cannot be staged or posted keeps the Gateway too.
                        held => waiting = note_dispatch_wait(&mut dispatch_wait, held.map(drop)),
                    }
                }
                inbox.ensure_healthy()?;
                next = Instant::now()
                    + if waiting {
                        Duration::from_secs(5)
                    } else if cfg.0["calls"].is_object() {
                        Duration::from_millis(200)
                    } else {
                        Duration::from_secs(1)
                    };
            }
            inbox.tick_views(cfg, &api)?;
        }
    }
}

// A plain enrollment has no callback worker, but still owes private reply guidance.
pub(super) fn text_reply_notice(
    place: &Place,
    cfg: &Config,
    api: &Discord,
    inbox: &mut Inbox,
) -> io::Result<()> {
    let (id, text) = if let Some(id) = inbox.take_reply_guidance()? {
        (id, super::controls::REPLY_GUIDANCE)
    } else if let Some(id) = inbox.take_reply_acknowledgement()? {
        (id, super::controls::ANSWER_RECEIPT)
    } else {
        return Ok(());
    };
    if api.message_ready()
        && api.verify_credential(cfg).is_ok()
        && api.verify_dm(cfg, None).is_ok()
        && place.load().is_ok_and(|current| current.0 == cfg.0)
        && place.ensure_owned(cfg).is_ok()
    {
        let nonce = super::receipt::hash(&json!([
            "private_notice",
            cfg.text("installation_id"),
            id,
            text
        ]))?;
        let _ = api.quiet_receipt(cfg, &nonce[..24], text);
    }
    Ok(())
}

fn ingest_personal(
    cfg: &Config,
    inbox: &mut Inbox,
    event: &Value,
    api: &Discord,
    controls: &Option<Personal>,
) -> io::Result<()> {
    let id = crate::ipc::field(&event["d"], "id");
    let new = event["t"] == "MESSAGE_CREATE"
        && event["d"]["author"]["id"] == cfg.text("owner_id")
        && event["d"]["channel_id"] == cfg.text("dm_channel_id")
        && snowflake(id)
        && inbox.message(id).is_null()
        && inbox.late_data()["reply_routes"][id].is_null();
    ingest_routed(cfg, inbox, event, |id| api.owner_message(cfg, id), controls)?;
    if new
        && let Some(controls) = controls
        && (inbox.message(id)["state"] == "prepared"
            || inbox.late_data()["reply_routes"][id]["state"] == "admitted")
    {
        controls.saved(id);
    }
    Ok(())
}

/// Start the reader before waiting for channel history or a native manager.
/// Calls run only under a dispatcher's scope. `None` means a stop arrived while waiting.
fn personal_gateway(
    place: &Place,
    cfg: &Config,
    bridge: &mut Bridge,
    inbox: &mut Inbox,
    dispatcher: Option<&Dispatcher>,
    reconnect: bool,
) -> io::Result<Option<(super::call_runtime::Driver, Option<Value>)>> {
    let Some(((socket, cursor), verified)) = open_gateway(
        inbox,
        |_| {
            let verified = bridge
                .controls
                .as_ref()
                .is_some_and(Personal::verify_remote);
            gateway::open(cfg).map(|pair| (pair, verified))
        },
        |inbox, pause| serve_for(bridge, cfg, inbox, pause),
        reconnect,
    )?
    else {
        return Ok(None);
    };
    // Serialize binding the call control socket with normal disconnect.
    let call_start = cfg.0["calls"].is_object().then(|| place.lock()).transpose();
    let scope = match &call_start {
        Ok(_) if cfg.0["calls"]["mode"] != "personal-command" => {
            dispatcher.map(|dispatcher| dispatcher.scope(cfg))
        }
        Ok(_) => None,
        Err(_) => None,
    };
    let driver = if let Some(controls) = &mut bridge.controls {
        let (voice, callbacks) = controls.connect(verified)?;
        super::call_runtime::Driver::start_with_controls(
            socket,
            cursor,
            cfg,
            &place.dir,
            scope.clone(),
            &bridge.calls,
            voice,
            Some(callbacks),
        )
    } else {
        super::call_runtime::Driver::start(
            socket,
            cursor,
            cfg,
            &place.dir,
            scope.clone(),
            &bridge.calls,
        )
    };
    drop(call_start);
    Ok(Some((driver, scope)))
}

/// Adopts the persisted launch and, for an enrolled project, starts send authority.
fn open_dispatcher(
    cfg: &Config,
    inbox: &Inbox,
    dir: &std::path::Path,
) -> Result<(Dispatcher, Option<Authority>), String> {
    let found = Dispatcher::open(cfg, dir).map_err(|_| "native dispatcher unavailable")??;
    if !inbox.manager().is_null() && !found.adopt(inbox.manager()) {
        return Err("persisted native manager launch differs from this place".into());
    }
    let authority = (cfg.text("project_access") == "enrolled")
        .then(|| found.start_send_authority(cfg))
        .transpose()
        .map_err(|_| "native dispatcher send authority unavailable")?;
    Ok((found, authority))
}

const REPROBE_EVERY: Duration = Duration::from_secs(60);

/// Without a usable dispatcher the Gateway stays connected: re-probe it every
/// minute and tell a waiting owner why, once per held DM
/// (v0.29.32:internal/discord/teammate_outbox.go:168-187).
#[derive(Default)]
struct Reprobe {
    next: Option<Instant>,
    stalled: Option<(String, Instant)>,
}

impl Reprobe {
    fn deferred() -> Self {
        Self {
            next: Some(Instant::now() + REPROBE_EVERY),
            ..Self::default()
        }
    }

    fn due(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|at| now < at) {
            return false;
        }
        self.next = Some(now + REPROBE_EVERY);
        true
    }

    fn tick<T>(
        &mut self,
        bridge: &mut Bridge,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl super::dispatcher::Audience,
        open: impl FnOnce(&Inbox) -> Result<T, String>,
    ) -> io::Result<Option<T>> {
        if self.due(Instant::now()) {
            let opened = open(inbox);
            if let Some(found) = bridge.dispatcher(opened) {
                return Ok(Some(found));
            }
        }
        super::dispatcher::notice_stall(
            cfg,
            inbox,
            api,
            &mut self.stalled,
            true,
            false,
            Inbox::stage_disabled_notice,
        )?;
        Ok(None)
    }
}

/// A dispatcher waiting on native reconciliation keeps its Gateway session.
/// Exiting would only make the service re-identify every few seconds.
fn note_dispatch_wait(last: &mut Option<String>, result: io::Result<()>) -> bool {
    match result {
        Ok(()) => {
            *last = None;
            false
        }
        Err(error) => {
            let reason = error.to_string();
            if last.as_deref() != Some(reason.as_str()) {
                eprintln!("discord: dispatcher is waiting for native reconciliation: {reason}");
                *last = Some(reason);
            }
            true
        }
    }
}

struct LinkedDiscussion<'a> {
    cfg: Config,
    thread: super::team_thread::ThreadAudience<'a>,
    inbox: Inbox,
    dispatcher: Option<super::dispatcher::Dispatcher>,
    _enrolled: Option<super::enrolled_worker::authority::Service>,
    dispatch_wait: Option<String>,
    reprobe: Reprobe,
    history_ready: bool,
    next_history_check: Instant,
}

impl<'a> LinkedDiscussion<'a> {
    fn open(
        place: &Place,
        route: super::team_thread::Route,
        cfg: Config,
        api: &'a Discord,
    ) -> io::Result<Self> {
        let directory = route.directory(&place.dir.canonicalize()?)?;
        crate::supervisor::runtime::private_dir(&directory)?;
        let mut inbox = Inbox::open(&directory, &cfg)?;
        if inbox.cursor().is_none() {
            inbox.checkpoint("")?;
        }
        let thread = super::team_thread::ThreadAudience { route, api };
        let (dispatcher, enrolled) = open_dispatcher(&cfg, &inbox, &directory)
            .map_err(|reason| eprintln!("discord: {reason}"))
            .ok()
            .unzip();
        Ok(Self {
            cfg,
            thread,
            inbox,
            dispatcher,
            _enrolled: enrolled.flatten(),
            dispatch_wait: None,
            reprobe: Reprobe::deferred(),
            history_ready: false,
            next_history_check: Instant::now(),
        })
    }

    fn scope(&self, place: &Place) -> io::Result<Option<Value>> {
        let Some(dispatcher) = &self.dispatcher else {
            return Ok(None);
        };
        let mut scope = dispatcher.scope(&self.cfg);
        scope["call_place"] = json!(place.dir.canonicalize()?);
        Ok(Some(scope))
    }

    fn repair_history(&mut self) -> io::Result<()> {
        self.history_ready =
            refresh_linked_history(&self.cfg, &mut self.inbox, &self.thread).unwrap_or(false);
        self.inbox.ensure_healthy()
    }

    fn tick(&mut self, place: &Place, driver: &super::call_runtime::Driver) -> io::Result<()> {
        if Instant::now() >= self.next_history_check {
            self.next_history_check = Instant::now() + Duration::from_secs(5);
            if !self.history_ready {
                self.repair_history()?;
            }
            let _ = super::team_history::send_gap_notice(&self.cfg, &mut self.inbox, &self.thread);
            self.inbox.ensure_healthy()?;
        }
        if self.history_ready
            && let Some(dispatcher) = &self.dispatcher
        {
            note_dispatch_wait(
                &mut self.dispatch_wait,
                dispatcher.tick_calls(
                    &self.cfg,
                    &mut self.inbox,
                    &self.thread,
                    Some((&place.dir, driver)),
                ),
            );
            self.inbox.ensure_healthy()?;
        }
        Ok(())
    }
}

fn held(wait: &Option<String>, dispatcher: Option<&Dispatcher>) -> bool {
    wait.is_some() || dispatcher.is_none_or(Dispatcher::blocked)
}

fn ready(inbox: &Inbox, history_ready: bool, held: bool, scope: &Value) -> bool {
    let manager = inbox.manager();
    let binding = &manager["binding"];
    history_ready
        && !held
        && inbox.ensure_healthy().is_ok()
        && routes::unconfirmed(inbox) == 0
        && !inbox.manager_exit_held()
        && !inbox.team_gap_pending()
        && manager["activation_hold"].is_null()
        && manager["retirement"].is_null()
        && manager["launch"] == scope["launch"]
        && binding["conversation_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        && binding["conversation_id"] == scope["launch"]["manager"]["conversation_id"]
        && binding["session"].as_str().is_some_and(|s| !s.is_empty())
        && binding["session"] == manager["session"]
        && binding["session_instance"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
}

fn call_ready(
    inbox: &Inbox,
    history_ready: bool,
    primary_held: bool,
    additional: &[LinkedDiscussion<'_>],
    scope: Option<&Value>,
) -> bool {
    let Some(scope) = scope else {
        return false;
    };
    if scope["call_place"].is_null() {
        return ready(inbox, history_ready, primary_held, scope);
    }
    additional.iter().any(|slot| {
        slot.thread.route.matches(scope)
            && ready(
                &slot.inbox,
                slot.history_ready,
                held(&slot.dispatch_wait, slot.dispatcher.as_ref()),
                scope,
            )
    })
}

/// Probe at most one eligible discussion per pass, even after a long outage.
fn due_route(
    cursor: &mut usize,
    count: usize,
    mut due: impl FnMut(usize) -> bool,
) -> Option<usize> {
    for _ in 0..count {
        let index = *cursor % count;
        *cursor = (index + 1) % count;
        if due(index) {
            return Some(index);
        }
    }
    None
}

fn run_guild(
    place: &Place,
    cfg: &Config,
    mut bridge: Bridge,
    mut inbox: Inbox,
    api: Discord,
    mut guild_events: VecDeque<Value>,
) -> io::Result<()> {
    if inbox.cursor().is_none() {
        inbox.checkpoint("")?;
    }
    if inbox.thread_creation_linked(cfg) {
        inbox.finish_thread_creation(cfg)?;
    } else if let Some(route) = super::thread_creation::recover(cfg, &inbox, &api)? {
        let next = place.link_automatic(cfg, route)?;
        inbox.finish_thread_creation(&next)?;
        if next.0 != cfg.0 {
            drop(inbox);
            let inbox = Inbox::open(&place.dir, &next)?;
            return run_guild(place, &next, bridge, inbox, api, guild_events);
        }
    }
    let mut enrollment = cfg.clone();
    let _guild_authority = {
        let verifier = Discord::connect(cfg)?;
        super::worker_proof::Service::bind(
            &place.dir,
            place.supervisor_root().to_owned(),
            cfg.clone(),
            move |cfg, guild, channel, id| {
                super::guild::current(&verifier, cfg, guild, channel, id)
            },
        )?
    };
    let mut dispatch_wait = None;
    let mut worker_read_after = None;
    let mut worker_send: Option<super::worker::Flight> = None;
    let mut reprobe = Reprobe::deferred();
    let mut probe_cursor = 0;
    let thread = super::team_thread::Route::configured(cfg)?
        .map(|route| super::team_thread::ThreadAudience { route, api: &api });
    let (mut dispatcher, enrolled) = thread
        .as_ref()
        .and_then(|_| bridge.dispatcher(open_dispatcher(cfg, &inbox, &place.dir)))
        .unzip();
    let mut _enrolled = enrolled.flatten();
    let mut additional = super::team_thread::Route::additional(cfg)?
        .into_iter()
        .map(|(route, cfg)| LinkedDiscussion::open(place, route, cfg, &api))
        .collect::<io::Result<Vec<_>>>()?;
    for discussion in
        std::iter::once(&mut inbox).chain(additional.iter_mut().map(|slot| &mut slot.inbox))
    {
        // A new Gateway identify can have an offline interval even after a clean stop.
        if discussion.team_cursor().is_some() && !discussion.team_gap_pending() {
            discussion.mark_team_gap()?;
        }
    }
    let mut scope = if let Some(selected) = additional
        .iter()
        .find(|slot| slot.thread.route.accepts_voice(cfg))
    {
        selected.scope(place)?
    } else {
        dispatcher
            .as_ref()
            .filter(|_| thread.as_ref().is_some_and(|t| t.route.accepts_voice(cfg)))
            .map(|dispatcher| dispatcher.scope(cfg))
    };
    let connect = |bridge: &Bridge,
                   cfg: &Config,
                   inbox: &mut Inbox,
                   additional: &mut [LinkedDiscussion<'_>],
                   scope: Option<Value>,
                   reconnect| {
        open_gateway(
            &mut (inbox, additional),
            |(inbox, slots)| {
                guild_gateway(
                    place,
                    cfg,
                    inbox,
                    thread.as_ref(),
                    slots,
                    scope.clone(),
                    &bridge.calls,
                )
            },
            |(inbox, slots), pause| {
                for slot in slots.iter() {
                    slot.inbox.ensure_healthy()?;
                }
                serve_for(bridge, cfg, inbox, pause)
            },
            reconnect,
        )
    };
    let Some((mut driver, mut history_ready)) = connect(
        &bridge,
        &enrollment,
        &mut inbox,
        &mut additional,
        scope.clone(),
        false,
    )?
    else {
        return Ok(());
    };
    if bridge.notices.is_none() {
        bridge.notices =
            super::schedule_notice::Watch::start(&place.dir, cfg, &api, bridge.lock_id)?;
    }
    let mut next_history_check = Instant::now();
    use super::call_runtime::Ingress;
    use std::sync::atomic::Ordering;
    loop {
        if worker_send
            .as_ref()
            .is_some_and(|send| send.join.is_finished())
        {
            let _ = worker_send.take().unwrap().join.join();
        }
        if worker_send.is_none() {
            loop {
                let event = guild_events.pop_front();
                let route = match &event {
                    Some(event) => {
                        super::thread_creation::ingest(&enrollment, &mut inbox, &api, event)?
                    }
                    None => super::thread_creation::retry_due(&enrollment, &mut inbox, &api)?,
                };
                if let Some(route) = route {
                    let next = place.link_automatic(&enrollment, route.clone())?;
                    inbox.finish_thread_creation(&next)?;
                    if thread.is_none() {
                        drop(driver);
                        drop(additional);
                        drop(_guild_authority);
                        drop(inbox);
                        let inbox = Inbox::open(&place.dir, &next)?;
                        return run_guild(place, &next, bridge, inbox, api, guild_events);
                    }
                    add_linked(place, &api, &next, &route, &mut additional)?;
                    enrollment = next;
                }
                let Some(event) = event else { break };
                ingest_guild(
                    cfg,
                    &mut inbox,
                    &api,
                    thread.as_ref(),
                    history_ready,
                    &mut additional,
                    &event,
                )?;
            }
        }
        if bridge.serve(
            &enrollment,
            &mut inbox,
            driver.sequence.load(Ordering::Acquire),
            routes::View {
                connected: true,
                primary: dispatcher.is_some(),
                selected: dispatcher.as_ref(),
                history_ready,
                unhealthy: held(&dispatch_wait, dispatcher.as_ref()),
                additional: &additional,
            },
            driver.status(),
        )? {
            return Ok(());
        }
        let mut reopen = false;
        if worker_send.is_none() {
            let now = Instant::now();
            if let Some(index) = due_route(&mut probe_cursor, additional.len() + 1, |index| {
                if index == 0 {
                    thread.is_some() && history_ready && dispatcher.is_none() && reprobe.due(now)
                } else {
                    let slot = &mut additional[index - 1];
                    slot.history_ready && slot.dispatcher.is_none() && slot.reprobe.due(now)
                }
            }) {
                if index == 0 {
                    if let Some((found, authority)) =
                        bridge.dispatcher(open_dispatcher(cfg, &inbox, &place.dir))
                    {
                        _enrolled = authority;
                        dispatcher = Some(found);
                        if thread.as_ref().is_some_and(|t| t.route.accepts_voice(cfg)) {
                            scope = dispatcher.as_ref().map(|d| d.scope(cfg));
                            reopen = true;
                        }
                    }
                } else {
                    let slot = &mut additional[index - 1];
                    let directory = slot.thread.route.directory(&place.dir.canonicalize()?)?;
                    match open_dispatcher(&slot.cfg, &slot.inbox, &directory) {
                        Ok((found, authority)) => {
                            slot._enrolled = authority;
                            slot.dispatcher = Some(found);
                            if slot.thread.route.accepts_voice(cfg) {
                                scope = slot.scope(place)?;
                                reopen = true;
                            }
                        }
                        Err(reason) => {
                            note_dispatch_wait(
                                &mut slot.dispatch_wait,
                                Err(io::Error::other(reason)),
                            );
                        }
                    }
                }
            }
            if let Some(thread) = &thread {
                if Instant::now() >= next_history_check {
                    next_history_check = Instant::now() + Duration::from_secs(5);
                    if !history_ready {
                        history_ready =
                            refresh_linked_history(cfg, &mut inbox, thread).unwrap_or(false);
                        inbox.ensure_healthy()?;
                    }
                    let _ = super::team_history::send_gap_notice(cfg, &mut inbox, thread);
                    inbox.ensure_healthy()?;
                }
                if history_ready && let Some(dispatcher) = &dispatcher {
                    note_dispatch_wait(
                        &mut dispatch_wait,
                        dispatcher.tick_calls(cfg, &mut inbox, thread, Some((&place.dir, &driver))),
                    );
                    inbox.ensure_healthy()?;
                }
            }
            for slot in &mut additional {
                slot.tick(place, &driver)?;
            }
            driver.discussion_ready.store(
                !reopen
                    && call_ready(
                        &inbox,
                        history_ready,
                        held(&dispatch_wait, dispatcher.as_ref()),
                        &additional,
                        scope.as_ref(),
                    ),
                Ordering::Release,
            );
            // Give every free pass to the discussions before starting another worker flight.
            if !reopen {
                super::worker::tick(
                    cfg,
                    &mut inbox,
                    &api,
                    &mut worker_read_after,
                    &mut worker_send,
                )?;
            }
        }
        let incoming = if reopen {
            None
        } else {
            match driver.inbound.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(Ingress::Discord(event))) => Some(event),
                Ok(Ok(Ingress::Transcript(origin, text))) => {
                    if let Some(scope) = &scope
                        && call_ready(
                            &inbox,
                            history_ready,
                            held(&dispatch_wait, dispatcher.as_ref()),
                            &additional,
                            Some(scope),
                        )
                        && super::call_runtime::verify_live(&place.dir, &origin).is_ok()
                    {
                        if scope["call_place"].is_null() {
                            inbox.admit_voice(scope, origin, &text)?;
                        } else if let Some(slot) = additional
                            .iter_mut()
                            .find(|slot| slot.thread.route.matches(scope))
                        {
                            slot.inbox.admit_voice(scope, origin, &text)?;
                        }
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            }
        };
        if let Some(event) = incoming {
            if let Some(flight) = &worker_send {
                use super::worker_proof::Invalidation;
                match super::worker_proof::invalidates(
                    cfg,
                    inbox.worker_source(&flight.operation),
                    &event,
                ) {
                    Invalidation::None => {}
                    Invalidation::Refresh => super::worker_proof::invalidate(&place.dir, None)?,
                    Invalidation::Cancel => {
                        super::worker_proof::invalidate(&place.dir, Some(&flight.operation))?
                    }
                }

                if !super::guild::needs_ingest(&enrollment, &inbox, &event, &guild_events)
                    && !thread
                        .as_ref()
                        .is_some_and(|thread| thread.route.matches(&event["d"]))
                    && !additional
                        .iter()
                        .any(|slot| slot.thread.route.matches(&event["d"]))
                {
                    continue;
                }
            }
            // Direct and deferred events share the same thread opening and admission path.
            if guild_events.len() < 128 {
                guild_events.push_back(event);
                continue;
            }
            eprintln!(
                "discord: guild event backlog exceeded its safe bound during a worker effect"
            );
        }
        // Retire the only Gateway owner before reconnecting. A disputed
        // native effect remains in its original ledger entry.
        driver.discussion_ready.store(false, Ordering::Release);
        if let Some(flight) = worker_send.take() {
            super::worker_proof::invalidate(&place.dir, Some(&flight.operation))?;
            let _ = flight.join.join();
        }
        drop(driver);
        inbox.mark_team_gap()?;
        for slot in &mut additional {
            slot.inbox.mark_team_gap()?;
        }
        if bridge.serve(
            &enrollment,
            &mut inbox,
            0,
            routes::View::offline(),
            "unavailable",
        )? {
            return Ok(());
        }
        let Some(connected) = connect(
            &bridge,
            &enrollment,
            &mut inbox,
            &mut additional,
            scope.clone(),
            true,
        )?
        else {
            return Ok(());
        };
        (driver, history_ready) = connected;
        next_history_check = Instant::now();
    }
}

fn refresh_linked_history(
    cfg: &Config,
    inbox: &mut Inbox,
    thread: &super::team_thread::ThreadAudience<'_>,
) -> io::Result<bool> {
    use super::dispatcher::Audience;
    let ready = super::team_history::repair(cfg, inbox, thread)?;
    if ready
        && thread.route.starter.is_some()
        && inbox.manager().is_null()
        && !inbox.has_team_source(&thread.route.thread)
        && let Some(source) = thread.current(cfg, &thread.route.thread)?
        && super::team_thread::explicit(cfg, &source)
    {
        thread.admit(cfg, inbox, &source)?;
    }
    Ok(ready)
}

fn add_linked<'a>(
    place: &Place,
    api: &'a Discord,
    cfg: &Config,
    route: &Value,
    additional: &mut Vec<LinkedDiscussion<'a>>,
) -> io::Result<()> {
    if additional.iter().any(|slot| {
        slot.thread.route.identity()
            == json!({"guild_id":route["guild_id"],"thread_id":route["thread_id"]})
    }) {
        return Ok(());
    }
    let (route, cfg) = super::team_thread::Route::additional(cfg)?
        .into_iter()
        .find(|(linked, _)| {
            route["guild_id"] == linked.guild && route["thread_id"] == linked.thread
        })
        .ok_or_else(|| invalid("verified new thread lacks its durable linked scope"))?;
    let mut slot = LinkedDiscussion::open(place, route, cfg, api)?;
    slot.repair_history()?;
    additional.push(slot);
    Ok(())
}

/// Opens the Gateway, waiting out a spent IDENTIFY budget in process so the
/// unit does not restart every 10s. `None` means a stop arrived while waiting.
#[cfg(test)]
fn open_after_budget<T>(
    mut open: impl FnMut() -> io::Result<T>,
    mut wait: impl FnMut(Duration) -> io::Result<bool>,
) -> io::Result<Option<T>> {
    open_gateway(&mut (), |_| open(), |_, pause| wait(pause), false)
}

/// As `open_after_budget`, lending `context` to each attempt and wait. A
/// reconnect also waits out every other failure under a backoff that starts
/// afresh with each call.
fn open_gateway<P, T>(
    context: &mut P,
    mut open: impl FnMut(&mut P) -> io::Result<T>,
    mut wait: impl FnMut(&mut P, Duration) -> io::Result<bool>,
    reconnect: bool,
) -> io::Result<Option<T>> {
    let mut backoff = reconnect.then(Backoff::default);
    loop {
        let error = match open(context) {
            Ok(opened) => return Ok(Some(opened)),
            Err(error) => error,
        };
        let Some(pause) = backoff
            .as_mut()
            .map(|backoff| backoff.after(&error))
            .or_else(|| budget_pause(&error))
        else {
            return Err(error);
        };
        eprintln!("discord: Gateway open is waiting: {error}");
        if wait(context, pause)? {
            return Ok(None);
        }
    }
}

fn budget_pause(error: &io::Error) -> Option<Duration> {
    gateway::identify_retry_at(error).map(|at| {
        at.duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
    })
}

/// Go-style reconnect delay: 1s doubling to 32s, fresh per reconnect
/// (v0.29.32:internal/discord/sdk.go:274,311-324). A spent IDENTIFY budget
/// waits until it refills instead.
struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self {
        Self(Duration::from_secs(1))
    }
}

impl Backoff {
    fn after(&mut self, error: &io::Error) -> Duration {
        budget_pause(error).unwrap_or_else(|| {
            let delay = self.0;
            self.0 = (delay * 2).min(Duration::from_secs(32));
            delay
        })
    }
}

/// Keeps the bridge responsive for `pause`; true when it asked to stop.
fn serve_for(
    bridge: &Bridge,
    cfg: &Config,
    inbox: &mut Inbox,
    pause: Duration,
) -> io::Result<bool> {
    let until = Instant::now() + pause;
    loop {
        inbox.ensure_healthy()?;
        if bridge.serve(cfg, inbox, 0, routes::View::offline(), "unavailable")? {
            return Ok(true);
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

fn guild_gateway(
    place: &Place,
    cfg: &Config,
    inbox: &mut Inbox,
    thread: Option<&super::team_thread::ThreadAudience<'_>>,
    additional: &mut [LinkedDiscussion<'_>],
    scope: Option<Value>,
    calls: &super::call_room::Continuity,
) -> io::Result<(super::call_runtime::Driver, bool)> {
    let (socket, cursor) = gateway::open(cfg)?;
    let history_ready = match thread {
        Some(thread) => refresh_linked_history(cfg, inbox, thread).unwrap_or(false),
        None => true,
    };
    inbox.ensure_healthy()?;
    for slot in additional.iter_mut() {
        slot.repair_history()?;
    }
    let call_start = cfg.0["calls"].is_object().then(|| place.lock()).transpose();
    let scope = if call_start.is_ok() { scope } else { None };
    let driver = super::call_runtime::Driver::start(socket, cursor, cfg, &place.dir, scope, calls);
    drop(call_start);
    Ok((driver, history_ready))
}

fn ingest_guild(
    cfg: &Config,
    inbox: &mut Inbox,
    api: &Discord,
    thread: Option<&super::team_thread::ThreadAudience<'_>>,
    history_ready: bool,
    additional: &mut [LinkedDiscussion<'_>],
    event: &Value,
) -> io::Result<()> {
    if let Some(slot) = additional
        .iter_mut()
        .find(|slot| slot.thread.route.matches(&event["d"]))
    {
        super::team_history::observe_gap_notice(&slot.cfg, &mut slot.inbox, &slot.thread, event)?;
        if !slot.history_ready {
            return Ok(());
        }
        if super::team_thread::ingest(&slot.cfg, &mut slot.inbox, &slot.thread, event)? {
            checkpoint_linked(&mut slot.inbox, event)?;
            return Ok(());
        }
    }
    if let Some(thread) = thread.filter(|thread| thread.route.matches(&event["d"])) {
        super::team_history::observe_gap_notice(cfg, inbox, thread, event)?;
        if !history_ready {
            return Ok(());
        }
    }
    let handled = match thread {
        Some(thread) => super::team_thread::ingest(cfg, inbox, thread, event)?,
        None => false,
    };
    if !handled {
        super::guild::ingest(
            cfg,
            inbox,
            event,
            crate::ipc::spawn::now_ms(),
            |guild, channel, id| super::guild::current(api, cfg, guild, channel, id),
        )?;
    }
    if thread.is_some_and(|thread| thread.route.matches(&event["d"])) {
        checkpoint_linked(inbox, event)?;
    }
    Ok(())
}

fn checkpoint_linked(inbox: &mut Inbox, event: &Value) -> io::Result<()> {
    if event["t"] == "MESSAGE_CREATE"
        && let Some(id) = event["d"]["id"].as_str().filter(|id| snowflake(id))
    {
        inbox.checkpoint_team(id)?;
    }
    Ok(())
}

pub(super) fn repair(
    inbox: &mut Inbox,
    mut page: impl FnMut(&str) -> io::Result<Vec<Value>>,
    mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
    targets: &impl PersonalTargets,
) -> io::Result<()> {
    let cursor = inbox
        .cursor()
        .ok_or_else(|| invalid("personal history consent boundary is unavailable"))?
        .parse::<u64>()
        .unwrap_or_default();
    let pending: std::collections::BTreeSet<_> = inbox.pending_ids().into_iter().collect();
    let mut before = String::new();
    let mut snapshots = std::collections::BTreeMap::new();
    for _ in 0..4 {
        let rows = page(&before)?;
        let mut lowest = u64::MAX;
        for row in &rows {
            let id = row["id"]
                .as_str()
                .filter(|id| snowflake(id))
                .and_then(|id| id.parse::<u64>().ok())
                .ok_or_else(|| invalid("personal history message has no valid identity"))?;
            if !before.is_empty() && id >= before.parse::<u64>().unwrap_or_default() {
                return Err(invalid("personal history pagination did not progress"));
            }
            lowest = lowest.min(id);
            if snapshots.insert(id, row.clone()).is_some() {
                return Err(invalid(
                    "personal history contains duplicate message identities",
                ));
            }
        }
        if rows.len() < 100 || lowest <= cursor {
            let newest = snapshots.last_key_value().map(|(id, _)| id.to_string());
            inbox.expire_choices(crate::ipc::spawn::now_ms())?;
            let cards = inbox.active_card_ids();
            let mut reconcile: std::collections::BTreeSet<_> = snapshots.keys().copied().collect();
            reconcile.extend(&pending);
            reconcile.extend(inbox.history_references());
            for id in &cards {
                if !snowflake(id) {
                    return Err(invalid("invalid personal decision reference"));
                }
                reconcile.insert(id.parse::<u64>().unwrap());
            }
            for id in reconcile {
                let key = id.to_string();
                // A very old pending message must not extend the contiguous history window.
                let exact;
                let row = if id < lowest && rows.len() == 100 {
                    exact = current(&key)?;
                    if exact.as_ref().is_some_and(|row| {
                        row["id"] != key
                            || row["channel_id"] != inbox.late_data()["identity"][3]
                            || !row["guild_id"].is_null()
                    }) {
                        return Err(invalid(
                            "personal history recheck returned a different source",
                        ));
                    }
                    exact.as_ref()
                } else {
                    snapshots.get(&id)
                };
                if inbox.refresh_personal(&key, row, &mut current)? {
                    continue;
                }
                if inbox.late_source_known(&key) {
                    if row.is_none_or(|row| {
                        super::late_mail::proposal::source_changed(inbox, &key, row)
                    }) {
                        inbox.invalidate_late(&key)?;
                    }
                    continue;
                }
                if let Some(row) = row {
                    if row["author"]["id"] == inbox.late_data()["identity"][1] {
                        if !inbox.observe(row, Observation::History)? {
                            targets.observe(inbox, row, Observation::History)?;
                        }
                        continue;
                    }
                    if inbox
                        .route_personal(
                            row,
                            |requested| {
                                if requested == key && id < lowest {
                                    Ok(Some(row.clone()))
                                } else {
                                    current(requested)
                                }
                            },
                            targets,
                        )?
                        .is_some()
                    {
                        continue;
                    }
                }
                if pending.contains(&id) {
                    inbox.withdraw(&key)?;
                }
            }
            let mut routed: std::collections::BTreeSet<_> =
                inbox.pending_routes().into_iter().collect();
            routed.extend(targets.pending(inbox)?);
            for id in routed {
                if !id
                    .parse::<u64>()
                    .is_ok_and(|id| snapshots.contains_key(&id))
                {
                    inbox.repair_personal(&id, &mut current, targets)?;
                }
            }
            if let Some(newest) = newest {
                inbox.checkpoint(&newest)?;
            }
            return Ok(());
        }
        before = lowest.to_string();
    }
    // shortcut: bounded startup history, lift after paginated repair and native FIFO reconcile.
    Err(io::Error::other(
        "personal history repair exceeded its startup page limit",
    ))
}

#[cfg(test)]
pub(super) fn ingest(
    cfg: &Config,
    inbox: &mut Inbox,
    event: &Value,
    current: impl FnMut(&str) -> io::Result<Option<Value>>,
) -> io::Result<()> {
    ingest_routed(cfg, inbox, event, current, &())
}

pub(super) fn ingest_routed(
    cfg: &Config,
    inbox: &mut Inbox,
    event: &Value,
    mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
    targets: &impl PersonalTargets,
) -> io::Result<()> {
    let message = &event["d"];
    let channel = cfg.text("dm_channel_id");
    if message["channel_id"] != channel || !message["guild_id"].is_null() {
        return Ok(());
    }
    if event["t"] == "MESSAGE_DELETE_BULK" {
        if let Some(ids) = message["ids"].as_array() {
            for id in ids
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| snowflake(id))
            {
                remove_personal(inbox, id, targets)?;
            }
        }
        return Ok(());
    }
    let Some(id) = message["id"].as_str().filter(|id| snowflake(id)) else {
        return Ok(());
    };
    if !inbox.within_consent(id) {
        return Ok(());
    }
    if event["t"] == "MESSAGE_UPDATE" {
        targets.changed(inbox, id);
    }
    match event["t"].as_str() {
        Some("MESSAGE_CREATE") if message["author"]["id"] == cfg.text("application_id") => {
            if !inbox.observe(message, Observation::Gateway)? {
                targets.observe(inbox, message, Observation::Gateway)?;
            }
            inbox.checkpoint(id)?;
        }
        Some("MESSAGE_UPDATE") if inbox.late_source_known(id) => {
            if super::late_mail::proposal::source_changed(inbox, id, message) {
                inbox.invalidate_owner(id)?;
            }
        }
        Some("MESSAGE_CREATE" | "MESSAGE_UPDATE")
            if event["t"] == "MESSAGE_UPDATE"
                || message["author"]["id"] == cfg.text("owner_id") =>
        {
            if let Some(source) = current(id)? {
                if source["id"] != id {
                    return Err(invalid(
                        "Discord message recheck returned a different source ID",
                    ));
                }
                if inbox.refresh_personal(id, Some(&source), &mut current)? {
                    if event["t"] == "MESSAGE_CREATE" {
                        inbox.checkpoint(id)?;
                    }
                    return Ok(());
                }
                let admitted = inbox.route_personal(
                    &source,
                    |requested| {
                        if requested == id {
                            Ok(Some(source.clone()))
                        } else {
                            current(requested)
                        }
                    },
                    targets,
                )?;
                if admitted.is_none() && event["t"] == "MESSAGE_UPDATE" {
                    inbox.withdraw(id)?;
                }
            } else {
                remove_personal(inbox, id, targets)?;
            }
            if event["t"] == "MESSAGE_CREATE" {
                inbox.checkpoint(id)?;
            }
        }
        Some("MESSAGE_DELETE") => remove_personal(inbox, id, targets)?,
        _ => {}
    }
    Ok(())
}

fn remove_personal(inbox: &mut Inbox, id: &str, targets: &impl PersonalTargets) -> io::Result<()> {
    targets.changed(inbox, id);
    if inbox.refresh_personal(id, None, |_| Ok(None))? {
        return Ok(());
    }
    if inbox.late_source_known(id) {
        inbox.invalidate_late(id)
    } else {
        inbox.withdraw_personal(id, targets)
    }
}

struct Bridge {
    path: PathBuf,
    listener: UnixListener,
    identity: (u64, u64),
    lock_id: (u64, u64),
    notices: Option<super::schedule_notice::Watch>,
    disabled_reason: String,
    calls: super::call_room::Continuity,
    controls: Option<Personal>,
}

impl Bridge {
    fn new(path: PathBuf, listener: UnixListener) -> io::Result<Self> {
        let meta = fs::symlink_metadata(&path)?;
        let this = Self {
            path,
            listener,
            identity: (meta.dev(), meta.ino()),
            lock_id: (0, 0),
            notices: None,
            disabled_reason: String::new(),
            calls: Default::default(),
            controls: None,
        };
        this.listener.set_nonblocking(true)?;
        Ok(this)
    }

    /// Keeps the reason a dispatcher is disabled for /status, logging each new one once.
    fn dispatcher<T>(&mut self, opened: Result<T, String>) -> Option<T> {
        if let Some(personal) = &self.controls {
            personal.supervisor_update(opened.as_ref().is_err_and(|reason| {
                reason.strip_prefix("native dispatcher disabled: ")
                    == Some(super::config::INBOX_UPGRADE)
            }));
        }
        match opened {
            Ok(dispatcher) => {
                self.disabled_reason.clear();
                Some(dispatcher)
            }
            Err(raw) => {
                let reason = match raw.as_str() {
                    "native dispatcher disabled: daemon lacks manager-launch" => raw,
                    _ if raw.strip_prefix("native dispatcher disabled: ")
                        == Some(super::config::INBOX_UPGRADE) =>
                    {
                        raw
                    }
                    _ => "native dispatcher disabled: supervisor unavailable".to_owned(),
                };
                if reason != self.disabled_reason {
                    eprintln!("discord: {reason}");
                    self.disabled_reason = reason;
                }
                None
            }
        }
    }

    fn serve<'a>(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        sequence: u64,
        routes: impl Into<routes::View<'a>>,
        calls: &str,
    ) -> io::Result<bool> {
        inbox.ensure_healthy()?;
        let (mut client, _) = match self.listener.accept() {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(err) => return Err(err),
        };
        let stop = request(&mut client, cfg, inbox, sequence, routes, calls, Some(self));
        // Malformed requests are local, but an uncertain receipt poisons the writer.
        inbox.ensure_healthy()?;
        Ok(stop.unwrap_or(false))
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path)
            .is_ok_and(|meta| (meta.dev(), meta.ino()) == self.identity)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Default)]
struct QueueStatus {
    active: usize,
    admitting: usize,
    prepared: usize,
    sending: usize,
    held: bool,
    startup_held: bool,
    blocked: usize,
    discussions: Vec<Value>,
    deliveries: Vec<Value>,
}

impl QueueStatus {
    fn phase(&self) -> &'static str {
        if self.admitting > 0 {
            "awaiting_native_admission"
        } else if self.active > 0 {
            "awaiting_turn_settlement"
        } else {
            "none"
        }
    }
    fn add(&mut self, inbox: &Inbox, thread: &str, unavailable: bool) {
        let (prepared, sending) = inbox.pending_counts();
        self.prepared += prepared;
        self.sending += sending;
        self.held |= inbox.manager_exit_held();
        self.startup_held |= inbox.manager_startup_exit_held();
        let input = &inbox.manager()["input"];
        if input["turn_id"].is_string() {
            self.active += 1;
        } else if !input.is_null() {
            self.admitting += 1;
        }
        let blocked = unavailable || inbox.manager_exit_held();
        self.blocked += usize::from(blocked);
        if let Some(rows) = inbox.worker_status().as_array_mut() {
            self.deliveries.append(rows);
        }
        let mut row = native_manager_status(inbox).unwrap_or_else(|| json!({}));
        if row["native"].is_object() || prepared + sending > 0 || blocked {
            if !thread.is_empty() {
                row["thread_id"] = json!(thread);
            }
            row["pending"] = json!(inbox.pending_count());
            row["blocked"] = json!(blocked);
            self.discussions.push(row);
        }
    }
}

fn request<'a>(
    stream: &mut UnixStream,
    cfg: &Config,
    inbox: &mut Inbox,
    sequence: u64,
    routes: impl Into<routes::View<'a>>,
    calls: &str,
    bridge: Option<&Bridge>,
) -> io::Result<bool> {
    stream.set_write_timeout(Some(STOP_WAIT))?;
    let stop = {
        let mut reader =
            BufReader::new(DeadlineReader(stream, Instant::now() + STOP_WAIT).take(8193));
        let mut first = String::new();
        reader.read_line(&mut first)?;
        let mut length = 0usize;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header)? == 0 {
                return Err(invalid("incomplete local headers"));
            }
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                if name.eq_ignore_ascii_case("Content-Length") {
                    length = value
                        .trim()
                        .parse()
                        .map_err(|_| invalid("invalid local content length"))?;
                }
                if name.eq_ignore_ascii_case("Transfer-Encoding") {
                    return Err(invalid("invalid local transfer encoding"));
                }
            }
        }
        if length > 128 {
            return Err(invalid("local request body too large"));
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        let mut parts = first.split_whitespace();
        let Some(method) = parts.next() else {
            return Err(invalid("missing local method"));
        };
        let Some(path) = parts.next() else {
            return Err(invalid("missing local path"));
        };
        if !matches!(parts.next(), Some("HTTP/1.0" | "HTTP/1.1")) || parts.next().is_some() {
            return Err(invalid("invalid local HTTP request"));
        }
        let identity = Sha256::digest(cfg.text("installation_id").as_bytes());
        let stop_path = format!("/installation-v1/{identity:x}/shutdown");
        let stop = method == "POST" && path == stop_path && body == b"{}";
        let routes = routes.into();
        if method == "GET" && path == "/status" && length == 0 {
            let mut status = cfg.status();
            status["connected"] = json!(routes.connected);
            if cfg.0["calls"].is_object() {
                status["calls"] = json!(calls);
            }
            routes.project(cfg, inbox, &mut status, sequence);
            if cfg.text("mode") == "personal" {
                status["controls"] =
                    if let Some(controls) = bridge.and_then(|b| b.controls.as_ref()) {
                        controls.project_routes(&mut status);
                        controls.status()
                    } else {
                        json!({"supported":true,"active":false})
                    };
            }
            if let Some(bridge) = bridge.filter(|bridge| !bridge.disabled_reason.is_empty()) {
                status["connector"]["disabled_reason"] = json!(bridge.disabled_reason);
                if cfg.text("mode") == "personal"
                    && bridge
                        .disabled_reason
                        .strip_prefix("native dispatcher disabled: ")
                        == Some(super::config::INBOX_UPGRADE)
                    && status["connected"] == true
                    && status["connector"]["routes"][0].is_object()
                {
                    routes::supervisor_update(&mut status["connector"]["routes"][0]);
                }
            }
            if let Some(watch) = bridge.and_then(|bridge| bridge.notices.as_ref()) {
                match watch.issues() {
                    Ok(issues) if !issues.is_empty() => status["schedule_notices"] = json!(issues),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        status["schedule_notices_error"] =
                            json!("Schedule notice ledger is temporarily locked.");
                    }
                    Err(_) => {
                        status["schedule_notices_error"] =
                            json!("Schedule notice ledger could not be read.");
                    }
                }
            }
            respond(stream, "200 OK", status)?;
        } else if method == "POST"
            && [
                format!("/installation-v1/{identity:x}/exclude"),
                format!("/installation-v1/{identity:x}/include"),
            ]
            .iter()
            .any(|route| route == path)
        {
            let target: Value = serde_json::from_slice(&body)?;
            let target = target["target_id"]
                .as_str()
                .ok_or_else(|| invalid("missing worker session ID"))?;
            inbox.set_worker_excluded(target, path.ends_with("/exclude"))?;
            let mut status = cfg.status();
            status["connected"] = json!(routes.connected);
            status["connector"] = json!({"worker_deliveries":inbox.worker_status()});
            respond(stream, "200 OK", status)?;
        } else if stop {
            respond(stream, "200 OK", json!({"stopped":true}))?;
        } else if method == "POST"
            && path.starts_with("/installation-v1/")
            && path.ends_with("/shutdown")
        {
            respond(
                stream,
                "403 Forbidden",
                json!({"error":"discord: installation does not match or shutdown body is invalid"}),
            )?;
        } else {
            respond(
                stream,
                "405 Method Not Allowed",
                json!({"error":"discord: operation is unavailable in this connector"}),
            )?;
        }
        stop
    };
    Ok(stop)
}

fn native_manager_status(inbox: &Inbox) -> Option<Value> {
    let manager = inbox.manager();
    let conversation = manager["launch"]["manager"]["conversation_id"].as_str()?;
    let generation = manager["generation"].as_u64()?;
    if conversation.is_empty()
        || conversation.len() > 256
        || conversation.chars().any(char::is_control)
        || generation == 0
    {
        return None;
    }
    let valid_session = |session: &str| {
        session.len() <= 256
            && !session.chars().any(char::is_control)
            && session.split_once('/').is_some_and(|(endpoint, local)| {
                !endpoint.is_empty() && !local.is_empty() && !local.contains('/')
            })
    };
    let valid_instance = |instance: &str| {
        !instance.is_empty() && instance.len() <= 256 && !instance.chars().any(char::is_control)
    };
    let binding = if manager["binding"].is_object() {
        &manager["binding"]
    } else {
        &manager["resume_request"]["binding"]
    };
    if binding.is_object() && binding["conversation_id"] != conversation {
        return None;
    }
    let mut native = json!({"state":if inbox.manager_exit_held() {
        "held"
    } else if manager["binding"].is_object() {
        if manager["retirement"].is_object() {"parking"} else {"active"}
    } else if manager["resume_request"].is_object() {"parked"} else {"starting"}});
    if inbox.manager_startup_exit_held() {
        native["diagnostic"] =
            json!("The manager exited during startup. Queued messages are saved.");
    } else if inbox.manager_exit_held() {
        native["diagnostic"] =
            json!("The bound manager exited. Queued messages await owner reconciliation.");
    }
    let session = binding["session"].as_str().unwrap_or_default();
    let instance = binding["session_instance"].as_str().unwrap_or_default();
    if valid_session(session) && valid_instance(instance) {
        native["manager_session"] = json!(session);
        native["manager_instance"] = json!(instance);
    }
    let pending_session = manager["pending_manager_session"]
        .as_str()
        .unwrap_or_default();
    if !inbox.manager_startup_exit_held()
        && manager["binding"].is_null()
        && manager["session"] == pending_session
        && valid_session(pending_session)
    {
        native["pending_manager_session"] = json!(pending_session);
        if let Some(instance) = inbox
            .pending_manager_instance()
            .filter(|id| valid_instance(id))
        {
            native["pending_manager_instance"] = json!(instance);
        }
    }
    if manager["activation_hold"]["cause"] == "direct_input" {
        native["diagnostic"] =
            json!("manual intervention: direct terminal activity needs reconciliation");
    }
    Some(json!({"id":conversation,"native":native}))
}

fn respond(stream: &mut UnixStream, status: &str, body: Value) -> io::Result<()> {
    let bytes = serde_json::to_vec(&body)?;
    write!(
        stream,
        "HTTP/1.0 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        bytes.len()
    )?;
    stream.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::runtime;

    #[test]
    fn guild_reprobes_are_independent_and_fair_across_all_configured_routes() {
        let mut probes: [Reprobe; 17] = std::array::from_fn(|_| Reprobe::default());
        let mut cursor = 3;
        let now = Instant::now();
        for index in (3..17).chain(0..3) {
            assert_eq!(
                due_route(&mut cursor, probes.len(), |i| probes[i].due(now)),
                Some(index)
            );
        }
        assert_eq!(
            due_route(&mut cursor, probes.len(), |i| probes[i].due(now)),
            None
        );
        let later = now + REPROBE_EVERY;
        assert_eq!(
            due_route(&mut cursor, probes.len(), |i| i != 3
                && probes[i].due(later)),
            Some(4)
        );
        assert_eq!(
            due_route(&mut cursor, probes.len(), |i| probes[i].due(later)),
            Some(5)
        );
    }

    #[test]
    fn a_binding_does_not_authorize_voice_during_reconciliation() {
        let dir = fixture_dir();
        let mut inbox = Inbox::open(&dir, &config()).unwrap();
        let scope = json!({"launch":{"manager":{"conversation_id":"discussion"}}});
        let mut manager = json!({"launch":scope["launch"], "session":"ep/worker",
            "binding":{"session":"ep/worker","session_instance":"instance","conversation_id":"discussion"}});
        inbox.set_manager(manager.clone()).unwrap();
        assert!(call_ready(&inbox, true, false, &[], Some(&scope)));
        assert!(!call_ready(&inbox, false, false, &[], Some(&scope)));
        assert!(!call_ready(&inbox, true, true, &[], Some(&scope)));
        assert!(!call_ready(
            &inbox,
            true,
            false,
            &[],
            Some(&json!({"launch":{}}))
        ));
        inbox.hold_exited_manager();
        assert!(!call_ready(&inbox, true, false, &[], Some(&scope)));
        inbox.clear_exited_manager_hold();
        manager["activation_hold"] = json!({"cause":"direct_input"});
        inbox.set_manager(manager).unwrap();
        assert!(!call_ready(&inbox, true, false, &[], Some(&scope)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dispatcher_waits_keep_the_gateway_and_report_each_new_reason_once() {
        let mut last = None;
        assert!(!note_dispatch_wait(&mut last, Ok(())));
        assert!(note_dispatch_wait(&mut last, Err(io::Error::other("held"))));
        assert_eq!(last.as_deref(), Some("held"));
        assert!(note_dispatch_wait(&mut last, Err(io::Error::other("held"))));
        assert!(!note_dispatch_wait(&mut last, Ok(())));
        assert!(last.is_none());
    }

    fn spent_budget() -> io::Error {
        let dir = fixture_dir();
        let ledger = dir.join("identify.json");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let refused = (0..=20)
            .find_map(|_| gateway::admit_identify(&ledger, now).err())
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
        refused
    }

    #[test]
    fn spent_identify_budget_waits_once_in_process_before_reopening() {
        let mut opens = 0;
        let mut waits = Vec::new();
        let opened = open_after_budget(
            || {
                opens += 1;
                if opens == 1 {
                    Err(spent_budget())
                } else {
                    Ok("ready")
                }
            },
            |pause| {
                waits.push(pause);
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(opened, Some("ready"));
        assert_eq!(opens, 2);
        assert_eq!(waits.len(), 1);
        assert!(waits[0] > Duration::from_secs(3_000), "{waits:?}");
    }

    #[test]
    fn other_gateway_failures_still_exit_and_a_stop_ends_the_budget_wait() {
        let mut waits = 0;
        let failed = open_after_budget(
            || Err::<(), _>(io::Error::other("TLS failed")),
            |_| {
                waits += 1;
                Ok(false)
            },
        );
        assert_eq!(failed.unwrap_err().to_string(), "TLS failed");
        assert_eq!(waits, 0);
        let stopped = open_after_budget(|| Err::<(), _>(spent_budget()), |_| Ok(true));
        assert_eq!(stopped.unwrap(), None);
    }

    #[test]
    fn guild_reconnect_delays_double_to_32s() {
        let failure = io::Error::other("Discord Gateway TCP connect failed");
        let mut backoff = Backoff::default();
        let delays: Vec<_> = (0..7).map(|_| backoff.after(&failure).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 32]);
        let spent = backoff.after(&spent_budget());
        assert!(spent > Duration::from_secs(3_000), "{spent:?}");
    }

    #[test]
    fn guild_reconnect_retries_every_failure_and_restarts_at_1s_after_success() {
        let mut waits = Vec::new();
        for failures in [7, 1] {
            let mut left = failures;
            let opened = open_gateway(
                &mut (),
                |_| {
                    if left == 0 {
                        return Ok("ready");
                    }
                    left -= 1;
                    Err(io::Error::other("Discord Gateway TCP connect failed"))
                },
                |_, pause| {
                    waits.push(pause.as_secs());
                    Ok(false)
                },
                true,
            );
            assert_eq!(opened.unwrap(), Some("ready"));
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 32, 1]);
    }

    fn fixture_dir() -> PathBuf {
        let root =
            crate::test_temp::root().join(format!("swarm-dm-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        root
    }

    fn config() -> Config {
        Config(json!({
            "version":1, "name":"fixture", "enabled":true, "mode":"personal",
            "installation_id":"issued", "application_id":"200", "owner_id":"300",
            "dm_channel_id":"400", "daemon_socket":"/fixture/supervisor",
        }))
    }

    fn owner_source(id: &str, content: &str) -> Value {
        json!({"id":id, "channel_id":"400", "content":content, "type":0,
               "attachments":[], "author":{"id":"300"}})
    }

    #[test]
    fn guild_gap_notices_use_bounded_thread_custody_and_exact_wire_receipts() {
        use super::super::{receipt::TEAM_GAP_NOTICE, team_history, team_thread};
        use std::{
            io::{BufRead, BufReader},
            net::TcpListener,
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            },
            thread,
        };

        struct Wire {
            rows: Vec<Value>,
            posts: Vec<Value>,
            primary_parent: &'static str,
            primary_mute: bool,
            primary_history: bool,
            source_failure: Option<(u16, bool)>,
            linked_history: bool,
            linked_history_reads: usize,
        }
        let wire = Arc::new(Mutex::new(Wire {
            rows: Vec::new(),
            posts: Vec::new(),
            primary_parent: "10",
            primary_mute: false,
            primary_history: true,
            source_failure: None,
            linked_history: false,
            linked_history_reads: 0,
        }));
        let bound = TcpListener::bind("127.0.0.1:0").unwrap();
        bound.set_nonblocking(true).unwrap();
        let port = bound.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let fixture = {
            let wire = Arc::clone(&wire);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let mut socket = match bound.accept() {
                        Ok((socket, _)) => socket,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(error) => panic!("accept {error}"),
                    };
                    socket.set_nonblocking(false).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let mut reader = BufReader::new(&mut socket);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let request = line
                        .trim_end()
                        .strip_suffix(" HTTP/1.1")
                        .unwrap()
                        .to_owned();
                    let mut size = 0;
                    let mut authenticated = false;
                    loop {
                        line.clear();
                        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                        let (key, value) = line.split_once(':').unwrap();
                        if key.eq_ignore_ascii_case("content-length") {
                            size = value.trim().parse().unwrap();
                        }
                        if key.eq_ignore_ascii_case("authorization") {
                            authenticated = value.trim() == "Bot fixture-token";
                        }
                    }
                    assert!(authenticated);
                    let (method, path) = request.split_once(' ').unwrap();
                    let path = path.strip_prefix("/api/v10/").unwrap();
                    let mut data = wire.lock().unwrap();
                    let mut status = 200;
                    let value = match path.split('/').collect::<Vec<_>>().as_slice() {
                        ["channels", id @ ("2" | "5")] => {
                            let parent = if *id == "2" {
                                data.primary_parent
                            } else {
                                "11"
                            };
                            json!({"id":id,"guild_id":"1","parent_id":parent,"type":11,
                                "thread_metadata":{"archived":false,"locked":false}})
                        }
                        ["channels", id @ ("10" | "11" | "12")] => {
                            json!({"id":id,"guild_id":"1","type":0})
                        }
                        ["guilds", "1", "members", id @ ("3" | "7")] => {
                            json!({"user":{"id":id,"bot":*id=="3"}})
                        }
                        ["channels", parent, "permissions", "member", actor] => {
                            let permissions = match (*parent, *actor) {
                                (_, "3") if data.primary_mute => (1 << 10) | (1 << 16),
                                ("10", "3") if !data.primary_history => (1u64 << 10) | (1 << 38),
                                ("11", "3") if !data.linked_history => (1u64 << 10) | (1 << 38),
                                _ => 8,
                            };
                            json!({"permissions":permissions.to_string()})
                        }
                        ["channels", "2", "messages?limit=100"] => json!(data.rows),
                        ["channels", "5", "messages?limit=100"] => {
                            data.linked_history_reads += 1;
                            assert!(data.linked_history);
                            json!([])
                        }
                        ["channels", "2", "messages", id] => {
                            if *id == "27"
                                && let Some((code, revoke)) = data.source_failure
                            {
                                thread::sleep(Duration::from_millis(15));
                                if revoke {
                                    data.primary_history = false;
                                }
                                status = code;
                                json!({})
                            } else {
                                data.rows
                                    .iter()
                                    .find(|row| row["id"] == *id)
                                    .unwrap()
                                    .clone()
                            }
                        }
                        ["channels", id @ ("2" | "5"), "messages"] if method == "POST" => {
                            let mut bytes = vec![0; size];
                            reader.read_exact(&mut bytes).unwrap();
                            let body: Value = serde_json::from_slice(&bytes).unwrap();
                            assert_eq!(body["enforce_nonce"], true);
                            assert_eq!(body["content"], TEAM_GAP_NOTICE);
                            assert_eq!(body["allowed_mentions"]["parse"], json!([]));
                            data.posts.push(json!({"thread":id,"nonce":body["nonce"]}));
                            if *id == "2" {
                                continue;
                            } // The write could have succeeded.
                            json!({"id":"41","channel_id":id,"type":0,"nonce":body["nonce"],
                                "author":{"id":"3","bot":true},"content":body["content"],"attachments":[]})
                        }
                        _ => panic!("unexpected REST request {request}"),
                    };
                    drop(data);
                    let body = value.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).unwrap();
                }
            })
        };

        let dir = fixture_dir();
        let linked_dir = dir.join("linked");
        runtime::private_dir(&linked_dir).unwrap();
        let token = dir.join("token");
        runtime::write_atomic(&token, |file| file.write_all(b"fixture-token")).unwrap();
        let cfg = Config(
            json!({"mode":"teammate","installation_id":"fixture","application_id":"3",
            "owner_id":"4","guild_ids":["1"],"token_file":token,"team_discussion":{"guild_id":"1","thread_id":"2"}}),
        );
        let mut linked_cfg = cfg.clone();
        linked_cfg.0["team_discussion"]["thread_id"] = json!("5");
        let api = Discord::loopback_fixture(&cfg, port).unwrap();
        let primary = team_thread::ThreadAudience {
            route: team_thread::Route::configured(&cfg).unwrap().unwrap(),
            api: &api,
        };
        let linked = team_thread::ThreadAudience {
            route: team_thread::Route::configured(&linked_cfg)
                .unwrap()
                .unwrap(),
            api: &api,
        };
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let mut linked_inbox = Inbox::open(&linked_dir, &linked_cfg).unwrap();
        let row = |id: &str, author: &str, content: &str| {
            json!({"id":id,"channel_id":"2","guild_id":"1",
            "type":0,"author":{"id":author,"bot":author=="3"},"content":content,"attachments":[]})
        };
        inbox.checkpoint("").unwrap();
        linked_inbox.checkpoint("").unwrap();
        inbox.checkpoint_team("20").unwrap();
        linked_inbox.checkpoint_team("20").unwrap();
        let known = row("23", "7", "Known and compacted");
        inbox
            .admit_team(&cfg, &primary.route, &known)
            .unwrap()
            .unwrap();
        inbox.withdraw("23").unwrap();
        wire.lock().unwrap().rows = vec![
            row("26", "3", "Earlier automated reply"),
            row("25", "7", "<@3> voice join"),
            known,
            row("20", "7", "Before the gap"),
        ];
        inbox.mark_team_gap().unwrap();
        assert!(team_history::repair(&cfg, &mut inbox, &primary).unwrap());
        assert!(!inbox.team_gap_pending());
        assert!(inbox.pending_team_gap(u64::MAX).is_none());
        assert_eq!(inbox.team_cursor(), Some("26"));

        let mut unknown = row("27", "7", "<@3> missed request");
        unknown["mentions"] = json!([{"id":"3"}]);
        wire.lock().unwrap().rows.insert(0, unknown);
        inbox.mark_team_gap().unwrap();
        wire.lock().unwrap().source_failure = Some((403, false));
        assert_eq!(
            team_history::repair(&cfg, &mut inbox, &primary)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        let staged = inbox.pending_team_gap(u64::MAX).unwrap();
        assert_eq!(inbox.team_cursor(), Some("26"));
        assert!(inbox.team_gap_pending());
        assert!(!inbox.has_team_source("27"));
        // A successful permission summary cannot explain an individual 403 away.
        team_history::send_gap_notice(&cfg, &mut inbox, &primary).unwrap();
        assert!(wire.lock().unwrap().posts.is_empty());

        wire.lock().unwrap().source_failure = Some((404, true));
        assert!(team_history::repair(&cfg, &mut inbox, &primary).is_err());
        assert_eq!(inbox.team_cursor(), Some("26"));
        assert!(inbox.team_gap_pending());
        let mut data = wire.lock().unwrap();
        data.primary_history = true;
        data.source_failure = Some((404, false));
        drop(data);
        assert!(primary.history_current(&cfg, "27", "10").unwrap().is_none());

        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(
            inbox.pending_team_gap(u64::MAX).unwrap().nonce,
            staged.nonce
        );
        assert_eq!(inbox.team_cursor(), Some("26"));
        assert!(inbox.team_gap_pending());
        wire.lock().unwrap().source_failure = None;
        assert!(team_history::repair(&cfg, &mut inbox, &primary).unwrap());
        assert!(inbox.has_team_source("27"));
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let notice = inbox.pending_team_gap(u64::MAX).unwrap();
        assert_eq!(inbox.team_cursor(), Some("27"));
        assert!(!inbox.team_gap_pending());
        wire.lock().unwrap().primary_mute = true;
        assert!(team_history::send_gap_notice(&cfg, &mut inbox, &primary).is_err());
        let mut data = wire.lock().unwrap();
        data.primary_mute = false;
        data.primary_parent = "12";
        drop(data);
        team_history::send_gap_notice(&cfg, &mut inbox, &primary).unwrap();
        assert!(wire.lock().unwrap().posts.is_empty());
        wire.lock().unwrap().primary_parent = "10";
        team_history::send_gap_notice(&cfg, &mut inbox, &primary).unwrap();
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        team_history::send_gap_notice(&cfg, &mut inbox, &primary).unwrap();
        assert_eq!(
            wire.lock().unwrap().posts,
            [json!({"thread":"2","nonce":notice.nonce})]
        );

        linked_inbox.mark_team_gap().unwrap();
        assert!(!team_history::repair(&linked_cfg, &mut linked_inbox, &linked).unwrap());
        assert!(linked_inbox.team_gap_pending());
        assert_eq!(linked_inbox.team_cursor(), Some("20"));
        let linked_notice = linked_inbox.pending_team_gap(u64::MAX).unwrap();
        assert_ne!(linked_notice.nonce, notice.nonce);
        team_history::send_gap_notice(&linked_cfg, &mut linked_inbox, &linked).unwrap();
        assert!(linked_inbox.pending_team_gap(u64::MAX).is_none());
        assert_eq!(wire.lock().unwrap().linked_history_reads, 0);
        let mut additional = [LinkedDiscussion {
            cfg: linked_cfg,
            thread: linked,
            inbox: linked_inbox,
            dispatcher: None,
            _enrolled: None,
            dispatch_wait: None,
            reprobe: Reprobe::deferred(),
            history_ready: false,
            next_history_check: Instant::now(),
        }];
        let mut exact = json!({"t":"MESSAGE_CREATE","d":{"id":"40","guild_id":"1","channel_id":"2",
            "author":{"id":"3","bot":true},"type":0,"content":TEAM_GAP_NOTICE,"nonce":notice.nonce,"attachments":[]}});
        let mut wrong = exact.clone();
        wrong["d"]["channel_id"] = json!("5");
        ingest_guild(
            &cfg,
            &mut inbox,
            &api,
            Some(&primary),
            true,
            &mut additional,
            &wrong,
        )
        .unwrap();
        wrong = exact.clone();
        wrong["d"]["content"] = json!("lookalike");
        ingest_guild(
            &cfg,
            &mut inbox,
            &api,
            Some(&primary),
            true,
            &mut additional,
            &wrong,
        )
        .unwrap();
        let ledger = dir.join("rust-text-v1.json");
        assert_eq!(
            runtime::read_json(&ledger).unwrap()["team_gap_notices"][&notice.nonce]["state"],
            "sending"
        );
        ingest_guild(
            &cfg,
            &mut inbox,
            &api,
            Some(&primary),
            true,
            &mut additional,
            &exact,
        )
        .unwrap();
        exact["d"]["id"] = json!("42");
        ingest_guild(
            &cfg,
            &mut inbox,
            &api,
            Some(&primary),
            true,
            &mut additional,
            &exact,
        )
        .unwrap();
        let primary_ledger = runtime::read_json(&ledger).unwrap();
        assert_eq!(
            primary_ledger["team_gap_notices"][&notice.nonce]["message_id"],
            "40"
        );
        assert_eq!(
            primary_ledger["team_gap_notices"][&notice.nonce]["evidence"],
            "gateway_seen"
        );
        let linked_ledger = runtime::read_json(&linked_dir.join("rust-text-v1.json")).unwrap();
        assert_eq!(
            linked_ledger["team_gap_notices"][&linked_notice.nonce]["message_id"],
            "41"
        );
        assert_eq!(
            linked_ledger["team_gap_notices"][&linked_notice.nonce]["evidence"],
            "rest_acknowledged"
        );
        wire.lock().unwrap().linked_history = true;
        additional[0].repair_history().unwrap();
        assert!(additional[0].history_ready);
        assert!(!additional[0].inbox.team_gap_pending());
        team_history::send_gap_notice(
            &additional[0].cfg,
            &mut additional[0].inbox,
            &additional[0].thread,
        )
        .unwrap();
        assert_eq!(
            wire.lock().unwrap().posts,
            [
                json!({"thread":"2","nonce":notice.nonce}),
                json!({"thread":"5","nonce":linked_notice.nonce})
            ]
        );

        // If authenticated history returns the nonce, it can settle a lost ACK too.
        let mut later = row("43", "7", "<@3> a separate missed request");
        later["mentions"] = json!([{"id":"3"}]);
        wire.lock().unwrap().rows.insert(0, later);
        inbox.mark_team_gap().unwrap();
        assert!(team_history::repair(&cfg, &mut inbox, &primary).unwrap());
        let later_notice = inbox.pending_team_gap(u64::MAX).unwrap();
        assert_ne!(later_notice.nonce, notice.nonce);
        team_history::send_gap_notice(&cfg, &mut inbox, &primary).unwrap();
        let mut readback = row("46", "3", TEAM_GAP_NOTICE);
        readback["nonce"] = json!(later_notice.nonce);
        wire.lock().unwrap().rows.insert(0, readback);
        assert!(team_history::repair(&cfg, &mut inbox, &primary).unwrap());
        let completed = runtime::read_json(&ledger).unwrap();
        assert_eq!(
            completed["team_gap_notices"][&later_notice.nonce]["message_id"],
            "46"
        );
        assert_eq!(
            completed["team_gap_notices"][&later_notice.nonce]["evidence"],
            "history_seen"
        );
        team_history::send_gap_notice(&cfg, &mut inbox, &primary).unwrap();
        assert_eq!(wire.lock().unwrap().posts.len(), 3);
        stop.store(true, Ordering::Relaxed);
        fixture.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn history_checkpoint_waits_for_an_inflight_native_effect() {
        let dir = fixture_dir();
        let mut inbox = Inbox::open(&dir, &config()).unwrap();
        let held = crate::discord::worker_input::lock_ledger(&dir).unwrap();
        let (started, start) = std::sync::mpsc::channel();
        let (complete, result) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            started.send(()).unwrap();
            let saved = inbox.checkpoint("1000");
            complete.send(saved).unwrap();
        });
        start.recv().unwrap();
        assert!(matches!(
            result.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(held);
        result
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap()
            .unwrap();
        writer.join().unwrap();
        assert_eq!(Inbox::open(&dir, &config()).unwrap().cursor(), Some("1000"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_partial_approval_edit_tombstones_the_grant_without_another_rest_read() {
        let cfg = config();
        let dir = fixture_dir();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("1000").unwrap();
        let row = json!({"id":"proposal","state":"verified","request":{},"card":"1001","body":"fixture card",
            "anchor":{"source":"999","approval":{"card":"1001","reply":"1002"}}});
        inbox.late_operation(&row, 1).unwrap();
        let observe = |inbox: &mut Inbox, update: Value| {
            ingest(
                &cfg,
                inbox,
                &json!({"t":"MESSAGE_UPDATE","d":update}),
                |_| panic!("unexpected REST"),
            )
            .unwrap()
        };
        observe(
            &mut inbox,
            json!({"id":"1001","channel_id":"400","content":"fixture card"}),
        );
        observe(
            &mut inbox,
            json!({"id":"1002","channel_id":"400","content":"Approve","embeds":[]}),
        );
        assert!(inbox.late_data()["late_invalidations"]["1002"].is_null());
        observe(
            &mut inbox,
            json!({"id":"1002","channel_id":"400","attachments":[{"id":"other"}]}),
        );
        drop(inbox);
        let reopened = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(reopened.late_data()["late_invalidations"]["1002"], true);
        assert!(reopened.late_data()["late_invalidations"]["1001"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_source_edit_and_bulk_delete_tombstone_only_the_accepted_revision() {
        let cfg = config();
        let dir = fixture_dir();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("1000").unwrap();
        for (id, mark) in [("1001", "a"), ("1002", "b"), ("1003", "c")] {
            let row = inbox
                .admit(&owner_source(id, "mailbox offer a-worker incarnation"))
                .unwrap()
                .unwrap();
            let manager = json!({"binding":{"provider":"codex","late_mail":crate::supervisor::late_mail_peer::CAP},
                "input":{"turn_id":id,"composer":{"manager_admission":{"nonce":mark.repeat(64)}}}});
            inbox
                .cutover(id, crate::ipc::field(&row, "revision"), manager.clone())
                .unwrap();
            inbox.settled_input(id, manager).unwrap();
        }
        let forbidden_rest = |_: &str| panic!("an exact observed invalidation reached REST");
        ingest(
            &cfg,
            &mut inbox,
            &json!({"t":"MESSAGE_UPDATE","d":{"id":"1001","channel_id":"400",
            "edited_timestamp":"2026-12-01T00:00:00Z"}}),
            forbidden_rest,
        )
        .unwrap();
        ingest(
            &cfg,
            &mut inbox,
            &json!({"t":"MESSAGE_DELETE_BULK","d":{"ids":["1002"],"channel_id":"400"}}),
            forbidden_rest,
        )
        .unwrap();
        ingest(
            &cfg,
            &mut inbox,
            &json!({"t":"MESSAGE_DELETE","d":{"id":"1003","channel_id":"401"}}),
            forbidden_rest,
        )
        .unwrap();
        drop(inbox);
        let inbox = Inbox::open(&dir, &cfg).unwrap();
        for (id, invalidated) in [("1001", true), ("1002", true), ("1003", false)] {
            let row = inbox.late_source(id);
            assert_eq!(row["state"], "accepted");
            assert_eq!(row["native_turn_id"], id);
            assert_eq!(inbox.late_invalidated(id, &row["revision"]), invalidated);
            assert!(!inbox.late_invalidated(id, &json!("different-revision")));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dm_admission_repair_dedup_deletion_and_late_exact_receipt_survive_restart() {
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("1000").unwrap();
        let live = owner_source("1002", "current");
        let hint = |message: &Value| json!({"t":"MESSAGE_CREATE", "d":message});
        let mut foreign = live.clone();
        foreign["channel_id"] = json!("401");
        ingest(&cfg, &mut inbox, &hint(&foreign), |_| {
            panic!("outside-DM event reached REST")
        })
        .unwrap();
        ingest(&cfg, &mut inbox, &hint(&live), |_| Ok(Some(live.clone()))).unwrap();
        ingest(&cfg, &mut inbox, &hint(&live), |_| Ok(Some(live.clone()))).unwrap();
        assert_eq!(inbox.pending_count(), 1);
        assert_eq!(inbox.cursor(), Some("1002"));
        let pre_enrollment = owner_source("999", "historical edit");
        ingest(
            &cfg,
            &mut inbox,
            &json!({"t":"MESSAGE_UPDATE","d":pre_enrollment}),
            |_| panic!("historical edit reached REST"),
        )
        .unwrap();
        let mut conflict = live.clone();
        conflict["content"] = json!("unverified rewrite");
        assert!(
            ingest(&cfg, &mut inbox, &hint(&live), |_| Ok(Some(
                conflict.clone()
            )))
            .is_err()
        );
        let removed = owner_source("1004", "deleted while disconnected");
        ingest(&cfg, &mut inbox, &hint(&removed), |_| {
            Ok(Some(removed.clone()))
        })
        .unwrap();
        assert_eq!(inbox.cursor(), Some("1004"));
        drop(inbox);

        let file = dir.join("rust-text-v1.json");
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let (nonce, proof) = super::super::receipt::fixture_publication("confirmed text");
        inbox
            .prepare_publication(&nonce, proof, Value::Null)
            .unwrap();
        inbox.publication_state(&nonce, "sending", None).unwrap();
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let old = owner_source("999", "prior to selected boundary");
        let gap = owner_source("1001", "missing while disconnected");
        let mut edited = live.clone();
        edited["content"] = json!("edited while disconnected");
        edited["edited_timestamp"] = json!("2026-11-25T09:10:00Z");
        let confirmation = json!({"id":"1005", "author":{"id":"200","bot":true},
            "nonce":nonce, "channel_id":"400", "content":"confirmed text"});
        let mut wrong = confirmation.clone();
        wrong["channel_id"] = json!("401");
        inbox.observe(&wrong, Observation::Gateway).unwrap();
        assert_eq!(
            runtime::read_json(&file).unwrap()["outbox"][&nonce]["state"],
            "sending"
        );
        repair(
            &mut inbox,
            |_| {
                Ok(vec![
                    confirmation.clone(),
                    edited.clone(),
                    gap.clone(),
                    old.clone(),
                ])
            },
            |_| panic!(),
            &(),
        )
        .unwrap();
        assert_eq!(inbox.cursor(), Some("1005"));
        assert_eq!(inbox.pending_count(), 2);
        let state = runtime::read_json(&file).unwrap();
        assert_eq!(
            state["messages"]["1001"]["text"],
            "missing while disconnected"
        );
        assert_eq!(state["outbox"][&nonce]["message_id"], "1005");
        assert_eq!(state["outbox"][&nonce]["history_seen"], true);
        assert_eq!(
            state["messages"]["1002"]["text"],
            "edited while disconnected"
        );
        assert_eq!(state["messages"]["1004"]["state"], "withdrawn");
        assert!(state["messages"]["999"].is_null());
        ingest(
            &cfg,
            &mut inbox,
            &json!({"t":"MESSAGE_DELETE","d":{"id":"1002","channel_id":"400"}}),
            |_| panic!(),
        )
        .unwrap();
        assert_eq!(inbox.pending_count(), 1);
        drop(inbox);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(inbox.pending_count(), 1);
        ingest(&cfg, &mut inbox, &hint(&live), |_| Ok(Some(live.clone()))).unwrap();
        assert_eq!(inbox.pending_count(), 1);
        let mut wrong = cfg.clone();
        wrong.0["owner_id"] = json!("301");
        assert!(Inbox::open(&dir, &wrong).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incomplete_four_page_repair_has_no_effect_and_version_one_cannot_guess_consent() {
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("1000").unwrap();
        inbox
            .admit(&owner_source("1001", "keep until absence is proven"))
            .unwrap();
        inbox.checkpoint("2000").unwrap();
        let file = dir.join("rust-text-v1.json");
        let prior = fs::read(&file).unwrap();
        let mut reads = 0;
        assert!(
            repair(
                &mut inbox,
                |before| {
                    let upper = 2500 - reads * 100;
                    assert_eq!(
                        before,
                        if reads == 0 {
                            String::new()
                        } else {
                            (upper + 1).to_string()
                        }
                    );
                    reads += 1;
                    Ok((upper - 99..=upper)
                        .rev()
                        .map(|n| owner_source(&n.to_string(), "verified"))
                        .collect())
                },
                |_| panic!(),
                &()
            )
            .is_err()
        );
        assert_eq!(reads, 4);
        assert_eq!(fs::read(&file).unwrap(), prior);
        assert_eq!(inbox.pending_count(), 1);
        drop(inbox);

        let mut legacy: Value = serde_json::from_slice(&prior).unwrap();
        legacy["version"] = json!(1);
        legacy.as_object_mut().unwrap().remove("consent_floor");
        runtime::write_json(&file, &legacy).unwrap();
        assert!(Inbox::open(&dir, &cfg).is_err());
        assert_eq!(runtime::read_json(&file).unwrap(), legacy);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn private_runtime_reports_queue_and_accepts_only_bound_shutdown() {
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("400").unwrap();
        let first = inbox.admit(&owner_source("401", "first")).unwrap().unwrap();
        inbox
            .cutover(
                "401",
                first["revision"].as_str().unwrap(),
                json!({"input":{"composer":{"manager_admission":{"nonce":"a".repeat(64)}}}}),
            )
            .unwrap();
        inbox
            .admit(&owner_source("402", "queued"))
            .unwrap()
            .unwrap();
        let socket = dir.join("bridge.sock");
        let listener = runtime::bind(&socket).unwrap();
        let bridge = Bridge::new(socket.clone(), listener).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if bridge
                    .serve(&cfg, &mut inbox, 12, false, "inactive")
                    .unwrap()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("bound shutdown did not stop bridge");
        });
        let status = super::super::local::call(&dir, "status", "", None).unwrap();
        assert_eq!(status["connector"]["state"], "receipt_only");
        assert_eq!(status["connector"]["pending_admissions"], 2);
        assert_eq!(status["connector"]["blocked_discussions"], 1);
        assert_eq!(status["connector"]["prepared_admissions"], 1);
        assert_eq!(status["connector"]["sending_admissions"], 1);
        assert_eq!(status["connector"]["manager_exit_held"], false);
        assert_eq!(
            status["connector"]["manager_input"],
            "awaiting_native_admission"
        );
        assert_eq!(status["teammate"]["pending"], 2);
        assert_eq!(status["teammate"]["gateway_sequence"], 12);
        let target = "ep-1234abcd/1234567890abcdef12345678";
        let change = json!({"target_id":target});
        assert!(super::super::local::call(&dir, "exclude", "", Some(("other", &change))).is_err());
        super::super::local::call(&dir, "exclude", "", Some(("issued", &change))).unwrap();
        let file = dir.join("rust-text-v1.json");
        assert_eq!(
            runtime::read_json(&file).unwrap()["worker_excluded"][target],
            true
        );
        super::super::local::call(&dir, "include", "", Some(("issued", &change))).unwrap();
        assert!(runtime::read_json(&file).unwrap()["worker_excluded"][target].is_null());
        let body = json!({});
        assert!(super::super::local::call(&dir, "shutdown", "", Some(("other", &body))).is_err());
        assert_eq!(
            super::super::local::call(&dir, "shutdown", "", Some(("issued", &body))).unwrap()["stopped"],
            true
        );
        server.join().unwrap();
        assert!(!socket.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_shutdown_path_cannot_continue_after_an_uncertain_receipt_write() {
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let socket = dir.join("bridge.sock");
        let bridge = Bridge::new(socket.clone(), runtime::bind(&socket).unwrap()).unwrap();
        inbox.fail_after_commit = true;
        assert!(inbox.checkpoint("400").is_err());
        assert!(
            bridge
                .serve(&cfg, &mut inbox, 0, false, "inactive")
                .is_err()
        );
        drop(bridge);
        drop(inbox);
        let inbox = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(inbox.cursor(), Some("400"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn identify_backoff_never_reports_an_active_gateway() {
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let socket = dir.join("bridge.sock");
        let bridge = Bridge::new(socket.clone(), runtime::bind(&socket).unwrap()).unwrap();
        let server = std::thread::spawn(move || {
            assert!(serve_for(&bridge, &cfg, &mut inbox, Duration::from_secs(5)).unwrap());
        });
        let status = super::super::local::call(&dir, "status", "", None).unwrap();
        assert_eq!(status["connected"], false);
        assert!(
            Place::fixture(dir.clone())
                .probe_gateway(&config(), Some(&status))
                .unwrap_err()
                .to_string()
                .contains("wait for reconnect")
        );
        assert_eq!(status["connector"]["routes"][0]["state"], "unavailable");
        super::super::local::call(&dir, "shutdown", "", Some(("issued", &json!({})))).unwrap();
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn private_runtime_reports_why_the_dispatcher_is_disabled() {
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        let socket = dir.join("bridge.sock");
        let mut bridge = Bridge::new(socket.clone(), runtime::bind(&socket).unwrap()).unwrap();
        bridge.disabled_reason = "native dispatcher disabled: daemon lacks manager-launch".into();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if bridge
                    .serve(&cfg, &mut inbox, 0, false, "inactive")
                    .unwrap()
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("bound shutdown did not stop bridge");
        });
        let status = super::super::local::call(&dir, "status", "", None).unwrap();
        assert_eq!(status["connected"], true);
        assert_eq!(
            status["connector"]["disabled_reason"],
            "native dispatcher disabled: daemon lacks manager-launch"
        );
        super::super::local::call(&dir, "shutdown", "", Some(("issued", &json!({})))).unwrap();
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unusable_dispatcher_keeps_the_dm_queued_tells_the_owner_once_then_is_adopted() {
        use super::super::{dispatcher::Audience, rest::Post};
        use crate::supervisor::mail_files::Captured;
        use std::cell::RefCell;
        struct Owner(RefCell<Vec<String>>);
        impl Audience for Owner {
            fn current(&self, _: &Config, _: &str) -> io::Result<Option<Value>> {
                Ok(None)
            }
            fn verify(&self, _: &Config) -> io::Result<()> {
                Ok(())
            }
            fn post(
                &self,
                _: &Config,
                _: &str,
                body: &str,
                _: Option<&str>,
                _: &[Captured],
            ) -> Post {
                self.0.borrow_mut().push(body.into());
                Post::Unconfirmed
            }
        }
        fn disabled(opens: &mut u32) -> Result<(), String> {
            *opens += 1;
            Err("native dispatcher disabled: dial /private/PRIVATE/daemon.sock".into())
        }
        let dir = fixture_dir();
        let cfg = config();
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("400").unwrap();
        inbox.admit(&owner_source("401", "hello")).unwrap().unwrap();
        let socket = dir.join("bridge.sock");
        let mut bridge = Bridge::new(socket.clone(), runtime::bind(&socket).unwrap()).unwrap();
        let owner = Owner(RefCell::new(Vec::new()));
        let mut reprobe = Reprobe::default();
        let mut opens = 0;
        for _ in 0..2 {
            let found = reprobe.tick(&mut bridge, &cfg, &mut inbox, &owner, |_| {
                disabled(&mut opens)
            });
            assert!(found.unwrap().is_none());
        }
        assert_eq!(opens, 1, "the re-probe waits a minute");
        assert!(owner.0.borrow().is_empty(), "a short wait stays quiet");
        assert_eq!(
            bridge.disabled_reason,
            "native dispatcher disabled: supervisor unavailable"
        );

        reprobe.stalled.as_mut().unwrap().1 -= super::super::dispatcher::STALL_NOTICE_AFTER;
        for _ in 0..3 {
            let found = reprobe.tick(&mut bridge, &cfg, &mut inbox, &owner, |_| {
                disabled(&mut opens)
            });
            assert!(found.unwrap().is_none());
        }
        assert_eq!(
            *owner.0.borrow(),
            [
                "The dispatcher is unavailable: the agent service cannot be reached. Your message is saved and will be answered once it is back."
            ]
        );
        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "401");

        reprobe.next = Some(Instant::now());
        let found = reprobe.tick(&mut bridge, &cfg, &mut inbox, &owner, |_| Ok(()));
        assert_eq!(found.unwrap(), Some(()));
        assert!(bridge.disabled_reason.is_empty());
        assert_eq!(owner.0.borrow().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn idle_primary_does_not_hide_a_blocked_linked_message() {
        let dir = fixture_dir();
        runtime::private_dir(&dir.join("linked")).unwrap();
        let cfg = config();
        let primary = Inbox::open(&dir, &cfg).unwrap();
        let mut linked = Inbox::open(&dir.join("linked"), &cfg).unwrap();
        linked.checkpoint("400").unwrap();
        linked
            .admit(&owner_source("401", "private message"))
            .unwrap()
            .unwrap();
        let mut queues = QueueStatus::default();
        queues.add(&primary, "10", false);
        queues.add(&linked, "20", true);
        assert_eq!((queues.prepared, queues.sending, queues.blocked), (1, 0, 1));
        assert_eq!(
            queues.discussions,
            vec![json!({"thread_id":"20","pending":1,"blocked":true})]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn private_runtime_projects_pending_manager_child_status() {
        for (name, manager, state, old_session, old_instance, pending_valid, roster_fresh) in [
            (
                "first launch",
                json!({
                    "generation":1,"launch_operation":"launch:1:first",
                    "launch":{"manager":{"conversation_id":"voice-first"}},
                    "session":"ep/child-first","binding":null,
                    "pending_manager_session":"ep/child-first",
                    "pending_manager_instance":"child-first-inst",
                    "activation_hold":{"cause":"direct_input"}
                }),
                "starting",
                None,
                None,
                true,
                true,
            ),
            (
                "parked wake",
                json!({
                    "generation":2,"launch_operation":"launch:2:wake",
                    "launch":{"manager":{"conversation_id":"voice-parked"}},
                    "session":"ep/child-wake","binding":null,
                    "resume_request":{"binding":{"session":"ep/old","session_instance":"old-inst",
                        "conversation_id":"voice-parked"}},
                    "pending_manager_session":"ep/child-wake",
                    "pending_manager_instance":"child-wake-inst",
                    "activation_hold":{"cause":"direct_input"}
                }),
                "parked",
                Some("ep/old"),
                Some("old-inst"),
                true,
                true,
            ),
            (
                "stalled roster",
                json!({
                    "generation":1,"launch_operation":"launch:1:first",
                    "launch":{"manager":{"conversation_id":"voice-first"}},
                    "session":"ep/child-first","binding":null,
                    "pending_manager_session":"ep/child-first",
                    "pending_manager_instance":"child-first-inst",
                    "activation_hold":{"cause":"direct_input"}
                }),
                "starting",
                None,
                None,
                true,
                false,
            ),
            (
                "mismatched pending child",
                json!({
                    "generation":1,"launch_operation":"launch:1:first",
                    "launch":{"manager":{"conversation_id":"voice-first"}},
                    "session":"ep/child-first","binding":null,
                    "pending_manager_session":"ep/other-child",
                    "pending_manager_instance":"other-inst",
                    "activation_hold":{"cause":"direct_input"}
                }),
                "starting",
                None,
                None,
                false,
                true,
            ),
        ] {
            let dir = fixture_dir();
            let cfg = config();
            let mut inbox = Inbox::open(&dir, &cfg).unwrap();
            let expected_manager = manager.clone();
            inbox.set_manager(manager).unwrap();
            if roster_fresh {
                inbox.note_pending_roster(
                    expected_manager["generation"].as_u64().unwrap(),
                    expected_manager["pending_manager_session"]
                        .as_str()
                        .unwrap(),
                    expected_manager["pending_manager_instance"]
                        .as_str()
                        .unwrap(),
                );
            }
            let (mut server, mut client) = std::os::unix::net::UnixStream::pair().unwrap();
            write!(
                client,
                "GET /status HTTP/1.0\r\nHost: local\r\nContent-Length: 0\r\n\r\n"
            )
            .unwrap();
            request(&mut server, &cfg, &mut inbox, 4, false, "inactive", None).unwrap();
            drop(server);
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            let body = response.split_once("\r\n\r\n").unwrap().1;
            let status: Value = serde_json::from_str(body).unwrap();
            let native = &status["teammate"]["discussions"][0]["native"];
            assert_eq!(native["state"], state, "{name}: {native}");
            assert_eq!(
                native["manager_session"],
                json!(old_session),
                "{name}: {native}"
            );
            assert_eq!(
                native["manager_instance"],
                json!(old_instance),
                "{name}: {native}"
            );
            assert_eq!(
                native["pending_manager_session"],
                if pending_valid {
                    expected_manager["session"].clone()
                } else {
                    Value::Null
                },
                "{name}: {native}"
            );
            assert_eq!(
                native["pending_manager_instance"],
                if pending_valid && roster_fresh {
                    expected_manager["pending_manager_instance"].clone()
                } else {
                    Value::Null
                },
                "{name}: {native}"
            );
            assert!(
                native["diagnostic"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("direct terminal activity"),
                "{name}: {native}"
            );
            drop(inbox);
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
