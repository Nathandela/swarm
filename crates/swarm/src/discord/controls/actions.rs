//! Carry an acknowledged action to its single authority. Never execute from callback threads.
use super::{Command, Job, Notice, State, launch, registration, slots, stale};
use crate::discord::{
    config::{Config, invalid},
    receipt::{
        self, Inbox,
        presentation::Answer,
        queue::{Outcome, Tickets},
    },
    rest::{Discord, Post},
};
use crate::ipc::{field, guarded::Voice};
use crate::supervisor::late_mail_peer;
use serde_json::{Value, json};
use std::{
    io,
    path::Path,
    sync::{Arc, atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

const INBOX_WAIT: Duration = Duration::from_millis(250);

pub(super) fn authority(state: Arc<State>) {
    while !state.stopped.load(Ordering::Acquire) {
        if !state.local_grant() {
            state.authorized.store(false, Ordering::Release);
            state.set_ready(false);
            state.voice.revoke();
            break;
        }
        thread::park_timeout(INBOX_WAIT);
    }
}

pub(super) fn verified(s: &State) -> bool {
    registration::verified(&s.place, &s.cfg, &s.api)
        .ok()
        .flatten()
        .as_ref()
        == Some(&s.registration)
}

// Keep the cheap local revocation check independent of Discord and the message writer.
pub(super) fn remote(s: Arc<State>) {
    let mut next = Instant::now() + Duration::from_secs(60);
    let mut seen = 0;
    while !s.stopped.load(Ordering::Acquire) && s.authorized.load(Ordering::Acquire) {
        let epoch = s.epoch.load(Ordering::Acquire);
        let active = s.verified_epoch.load(Ordering::Acquire);
        if epoch != 0 && (Instant::now() >= next || (seen != epoch && active == 0)) {
            seen = if active == 0 { epoch } else { 0 };
            if active == 0 {
                if verified(&s) && s.epoch.load(Ordering::Acquire) == epoch && s.local_grant() {
                    seen = 0;
                    if s.verified_epoch
                        .compare_exchange(0, epoch, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        s.set_ready(true);
                    }
                }
            } else if registration::verify_command(&s.place, &s.cfg, &s.api, &s.registration)
                .is_err()
            {
                s.unverified(epoch);
            }
            next = Instant::now()
                + Duration::from_secs(if s.verified_epoch.load(Ordering::Acquire) == 0 {
                    10
                } else {
                    60
                });
        }
        thread::park_timeout(INBOX_WAIT);
    }
}

pub(super) fn roster(s: Arc<State>) {
    if !s.vm() {
        return;
    }
    while !s.stopped.load(Ordering::Acquire) && s.authorized.load(Ordering::Acquire) {
        let refresh = || -> io::Result<()> {
            let end = Instant::now() + Duration::from_millis(900);
            let pin = late_mail_peer::route(
                s.place.supervisor_root(),
                Path::new(s.cfg.text("daemon_socket")),
            )?;
            let mut client = late_mail_peer::connect(&pin, end)?;
            let left = end
                .checked_duration_since(Instant::now())
                .ok_or_else(stale)?;
            let response = client.exchange(json!({"op":"list"}), "list", left)?;
            let rows = match &response["sessions"] {
                Value::Null => &[][..],
                Value::Array(rows) => rows.as_slice(),
                _ => return Err(stale()),
            };
            if !s.local_grant() {
                return Err(stale());
            }
            s.cache.update_roster(client.endpoint(), rows);
            Ok(())
        };
        let _ = refresh();
        thread::park_timeout(Duration::from_secs(2));
    }
}

pub(super) fn notices(s: Arc<State>, rx: mpsc::Receiver<Notice>) {
    while !s.stopped.load(Ordering::Acquire) {
        let Ok(notice) = rx.recv_timeout(INBOX_WAIT) else {
            continue;
        };
        if !s.authorized.load(Ordering::Acquire)
            || !s.api.message_ready()
            || s.api.verify_dm(&s.cfg, None).is_err()
            || !s.local_grant()
        {
            continue;
        }
        match notice {
            Notice::Saved(id) => s.api.saved_reaction(&s.cfg, &id),
            Notice::Arm { ref start, .. }
                if !s.voice.current(start)
                    || !matches!(s.voice.status(), "armed" | "leave and re-enter") =>
            {
                continue;
            }
            Notice::Message { key, text } | Notice::Arm { key, text, .. } => {
                // Every result has a durable owner or a status readback. Do not replay a lost POST.
                let Ok(nonce) =
                    receipt::hash(&json!(["control", s.registration.generation, key, text]))
                else {
                    continue;
                };
                if let Post::Unconfirmed = s.api.quiet_receipt(&s.cfg, &nonce[..24], &text) {
                    eprintln!("discord: private control receipt unconfirmed");
                }
            }
        }
    }
}

pub(super) fn launches(s: Arc<State>, rx: mpsc::Receiver<Job>) {
    if !s.vm() {
        return;
    }
    let mut journal = launch::Journal::open(&s.place.dir, s.cfg.text("installation_id")).ok();
    let mut refresh = Instant::now();
    while !s.stopped.load(Ordering::Acquire) {
        if Instant::now() >= refresh {
            if let Some(journal) = &mut journal {
                if s.authorized.load(Ordering::Acquire) {
                    let _ = journal.reconcile(&s.place, &s.cfg);
                }
                s.cache.launch_result(journal.summary());
            } else {
                s.cache
                    .launch_result("Launch receipts need local repair.".into());
            }
            refresh = Instant::now() + Duration::from_secs(5);
        }
        let Ok(job) = rx.recv_timeout(INBOX_WAIT) else {
            continue;
        };
        let event = &job.event;
        if s.check(event).is_err() {
            continue;
        }
        let response = match &mut journal {
            Some(journal) => {
                let result = journal.submit(&s, event);
                s.cache.launch_result(journal.summary());
                match result {
                    Ok(message)=>message,
                    Err(error) if error.kind()==io::ErrorKind::WouldBlock=>"Launch limit reached. Try again later.".into(),
                    Err(_)=>"Launch not confirmed. Check /swarm status and the local board before retrying.".into()
                }
            }
            None => "Launch receipts need local repair. Nothing started.".into(),
        };
        if s.current(event.epoch, &event.generation) {
            let _ = s.notices.try_send(Notice::Message {
                key: event.id,
                text: response,
            });
        }
    }
}

fn arm(s: &State, job: &mut Job) -> io::Result<String> {
    let event = &job.event;
    s.check_command(event)?;
    let Command::Voice { agent } = &event.command else {
        return Err(stale());
    };
    let pending = job.arm.as_mut().ok_or_else(stale)?;
    let start = pending.start.as_ref().ok_or_else(stale)?;
    let writer = s.slots.get().ok_or_else(stale)?.writer(agent)?;
    let client = launch::connect(&s.place, &s.cfg, true)?;
    let guard = launch::authorize(
        &s.place,
        &s.cfg,
        event,
        agent,
        client.endpoint(),
        Some(Voice {
            epoch: event.epoch,
            sequence: event.sequence,
            slot: agent.clone(),
        }),
    )?;
    drop(client);
    s.voice.confirmed(
        start,
        serde_json::to_value(&guard)?,
        guard.deadline.remaining()?,
    )?;
    s.check(event)?;
    if !s.voice.current(start) || !s.ready.load(Ordering::Acquire) {
        return Err(stale());
    }
    let scope = writer.start(&guard, start)?;
    if !s.current(event.epoch, &event.generation)
        || !s.ready.load(Ordering::Acquire)
        || !s.local_grant()
    {
        return Err(stale());
    }
    s.voice.arm(start, scope)?;
    pending.start = None;
    let room = field(&s.cfg.0["calls"], "room_id");
    let label = if crate::discord::config::snowflake(room) {
        format!("<#{room}>")
    } else {
        "your configured private voice room".into()
    };
    Ok(format!(
        "**{agent} is ready.** Enter {label} alone and unmuted within 30s. If already there, leave and re-enter. Use /swarm hangup to finish."
    ))
}

pub(super) fn voices(s: Arc<State>, rx: mpsc::Receiver<Job>) {
    while !s.stopped.load(Ordering::Acquire) {
        let Ok(mut job) = rx.recv_timeout(INBOX_WAIT) else {
            continue;
        };
        let start = job.arm.as_ref().and_then(|arm| arm.start.clone());
        let result = arm(&s, &mut job);
        if let (Ok(text), Some(start)) = (&result, start) {
            if s.current(job.event.epoch, &job.event.generation) && s.voice.current(&start) {
                s.cache.result(String::new());
                let _ = s.notices.try_send(Notice::Arm {
                    key: job.event.id,
                    start,
                    text: text.clone(),
                });
            }
            continue;
        }
        if result.is_err()
            && job
                .arm
                .as_ref()
                .and_then(|arm| arm.start.as_ref())
                .is_some_and(|start| s.voice.superseded(start))
        {
            continue;
        }
        let message=result.unwrap_or_else(|_|"Voice could not start. Check room permissions, speech settings and the selected agent on the board.".into());
        s.done(&job.event, message);
    }
}

pub(super) fn linked(s: Arc<State>, rx: mpsc::Receiver<Job>) {
    while !s.stopped.load(Ordering::Acquire) {
        let Ok(job) = rx.recv_timeout(INBOX_WAIT) else {
            continue;
        };
        let Some(target) = &job.target else {
            continue;
        };
        let event = job.event.clone();
        let state = s.clone();
        let action = s
            .slots
            .get()
            .ok_or_else(stale)
            .and_then(|slots| slots.retained(&target.slot)?.ok_or_else(stale))
            .and_then(|writer| {
                writer.apply(move |cfg, inbox, api, tickets| {
                    apply(&state, &job, cfg, inbox, api, tickets).map(Value::String)
                })
            });
        let result = match action {
            Ok(Value::String(text)) => text,
            _ => "Action unconfirmed. Reopen the original discussion to check.".into(),
        };
        s.done(&event, result);
    }
}

pub(super) fn apply(
    s: &State,
    job: &Job,
    cfg: &Config,
    inbox: &mut Inbox,
    api: &Discord,
    tickets: &mut Tickets,
) -> io::Result<String> {
    let event = &job.event;
    s.check_command(event)?;
    let target = job.target.as_ref().ok_or_else(stale)?;
    if !s.ready.load(Ordering::Acquire) || slots::slot(cfg) != target.slot {
        return Err(stale());
    }
    let dir = inbox.place_dir().to_path_buf();
    let generation = &event.generation;
    let authorize = || {
        let guard = registration::lock_presentation(&dir, cfg, generation)?;
        s.check(event)?;
        if !s.ready.load(Ordering::Acquire) {
            return Err(stale());
        }
        Ok(guard)
    };
    let message = |id: &str| api.owner_message(cfg, id)?.ok_or_else(stale);
    match &event.command {
        Command::Cancel { code } => {
            let result = tickets.cancel(
                inbox,
                cfg,
                (&target.slot, generation),
                code,
                |id| api.owner_message(cfg, id),
                authorize,
            )?;
            Ok(match result {
                Outcome::Cancelled => "Cancelled. That message won’t start work.",
                Outcome::AlreadyClaimed => {
                    "Already claimed. The work is still running or awaiting confirmation."
                }
                Outcome::Stale => "That item changed. Check /swarm queue for the current one.",
            }
            .into())
        }
        Command::Watch { code, mode } => inbox.watch_action(
            generation,
            code,
            mode,
            cfg,
            |id| api.owner_message(cfg, id),
            authorize,
        ),
        Command::Button {
            message_id,
            custom_id,
        } => {
            if let Some(id) = &target.source {
                let original = message(id)?;
                if !inbox.current_personal(inbox.message(id), &original, |key| {
                    api.owner_message(cfg, key)
                })? {
                    return Err(stale());
                }
                let card = message(message_id)?;
                if inbox.answer_preflight(cfg, &card)? != *id {
                    return Err(stale());
                }
                let _grant = authorize()?;
                inbox
                    .answer_card(
                        generation,
                        &card,
                        &original,
                        Answer::Click {
                            id: event.id,
                            custom_id,
                        },
                    )
                    .map(str::to_owned)
            } else {
                let card = message(message_id)?;
                inbox.watch_button(
                    generation,
                    &card,
                    custom_id,
                    cfg,
                    |id| api.owner_message(cfg, id),
                    authorize,
                )
            }
        }
        _ => Err(invalid("Unsupported inbox action")),
    }
}
