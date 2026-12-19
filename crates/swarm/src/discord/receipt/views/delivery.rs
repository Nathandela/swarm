//! The connector is the only writer. A worker performs at most one read or claimed write at a time.
use super::*;
use crate::discord::receipt::presentation::watches::WatchSource;
use crate::discord::{controls::registration, receipt::presentation};
use crate::ipc::spawn::now_ms;

enum Response {
    Checked(io::Result<(Option<Value>, Option<WatchSource>)>),
    Sent(Post),
}

struct Flight {
    key: String,
    nonce: String,
    claimed: bool,
    started: Instant,
    handle: JoinHandle<Response>,
}

#[derive(Default)]
pub(in crate::discord::receipt) struct Worker {
    running: Option<Flight>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(flight) = self.running.take() {
            let _ = flight.handle.join();
        }
    }
}

#[cfg(test)]
impl Worker {
    pub(super) fn wait(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self
            .running
            .as_ref()
            .is_some_and(|f| !f.handle.is_finished())
        {
            assert!(Instant::now() < deadline, "view worker did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn correct_message(data: &Value, message: &Value, id: Option<&str>, payload: &Value) -> bool {
    let scope = &data["identity"];
    let remote_id = field(message, "id");
    within_floor(data, remote_id)
        && id.is_none_or(|id| id == remote_id)
        && crate::discord::rest::views::from_bot(
            message,
            scope[1].as_str().unwrap(),
            scope[3].as_str().unwrap(),
        )
        && matches(message, payload)
}

impl View {
    fn can_edit(&self, data: &Value, message: &Value, desired: &Revision) -> bool {
        if self.card.is_some() {
            let mut enabled = desired.payload.clone();
            for row in enabled["components"].as_array_mut().unwrap() {
                for button in row["components"].as_array_mut().unwrap() {
                    button["disabled"] = json!(false);
                }
            }
            correct_message(data, message, self.target(), &enabled)
        } else {
            self.confirmed
                .as_ref()
                .is_some_and(|r| correct_message(data, message, self.target(), &r.payload))
        }
    }

    fn acknowledge(&mut self, data: &Value, message: &Value) -> bool {
        let Some(sent) = self.sending.as_ref() else {
            return false;
        };
        let id = field(message, "id");
        if self.target().is_none()
            && (message["nonce"] != sent.nonce
                || reserved(data, id)
                || data["outbox"]
                    .as_object()
                    .is_some_and(|outbox| outbox.values().any(|r| r["message_id"] == id)))
            || !correct_message(data, message, self.target(), &sent.payload)
        {
            return false;
        }
        self.confirmed = self.sending.take();
        self.confirmed.as_mut().unwrap().message_id = Some(id.to_owned());
        self.retry_at = 0;
        true
    }
}

fn candidate(data: &Value, generation: Option<&str>, now: u64) -> Option<(String, bool)> {
    data["views"]
        .as_object()?
        .iter()
        .filter_map(|(key, row)| {
            let claimed = row["sending"].is_object();
            let due = if claimed {
                0
            } else {
                row["desired"]["due_ms"].as_u64()?
            };
            let ready = due.max(row["retry_at"].as_u64()?);
            let priority = if claimed {
                0
            } else if row["card"].is_string() {
                1
            } else {
                2
            };
            (generation.is_none_or(|g| row["generation"] == g) && ready <= now)
                .then_some((priority, ready, key, claimed))
        })
        .min()
        .map(|(_, _, key, claimed)| (key.clone(), claimed))
}

impl Inbox {
    fn save_view(&mut self, key: &str, row: View) -> io::Result<()> {
        let mut next = self.data.clone();
        row.store(&mut next, key)?;
        self.save(next)
    }

    pub(in crate::discord::receipt) fn observe_view(
        &mut self,
        message: &Value,
    ) -> io::Result<bool> {
        let Some(nonce) = message["nonce"].as_str() else {
            return Ok(false);
        };
        let Some((key, _)) = self.data["views"].as_object().and_then(|rows| {
            rows.iter().find(|(_, row)| {
                row["sending"]["nonce"] == nonce
                    && row["confirmed"].is_null()
                    && row["card"].is_null()
            })
        }) else {
            return Ok(false);
        };
        let key = key.clone();
        let mut row = View::load(&self.data, &key)?;
        if !row.acknowledge(&self.data, message) {
            return Ok(false);
        }
        self.save_view(&key, row)?;
        Ok(true)
    }

    pub(in crate::discord) fn tick_views(&mut self, cfg: &Config, api: &Discord) -> io::Result<()> {
        let now = now_ms();
        if self.view_worker.running.is_none() && candidate(&self.data, None, now).is_none() {
            return Ok(());
        }
        let directory = self.place_dir().to_owned();
        let generation = registration::presentation_generation(&directory, cfg)
            .ok()
            .flatten();
        self.advance_views(
            cfg,
            api,
            generation.as_deref(),
            now,
            |data, key, row, revision| {
                let grant =
                    registration::lock_presentation(&directory, cfg, &row.generation).ok()?;
                presentation::valid_view(
                    data,
                    key,
                    &row.generation,
                    &revision.payload,
                    row.card.as_deref(),
                )
                .then_some(grant)
            },
        )
    }

    pub(super) fn advance_views<G>(
        &mut self,
        cfg: &Config,
        api: &Discord,
        generation: Option<&str>,
        now: u64,
        guard: impl FnOnce(&Value, &str, &View, &Revision) -> Option<G>,
    ) -> io::Result<()> {
        self.ensure_healthy()?;
        let [installation, app, owner, channel, socket] = self.identity();
        if cfg.text("mode") != "personal"
            || self.data["identity"][6].as_str().unwrap_or_default() != cfg.text("discussion_slot")
            || [installation, app, owner, channel, socket]
                != [
                    "installation_id",
                    "application_id",
                    "owner_id",
                    "dm_channel_id",
                    "daemon_socket",
                ]
                .map(|key| cfg.text(key))
        {
            return Err(malformed());
        }
        if self
            .view_worker
            .running
            .as_ref()
            .is_some_and(|f| !f.handle.is_finished())
        {
            return Ok(());
        }
        if let Some(flight) = self.view_worker.running.take() {
            let key = &flight.key;
            let outcome = flight
                .handle
                .join()
                .map_err(|_| invalid("Discord view worker stopped"))?;
            if self.data["views"].get(key).is_none() {
                return Ok(());
            }
            let mut row = View::load(&self.data, key)?;
            if (if flight.claimed {
                &row.sending
            } else {
                &row.desired
            })
            .as_ref()
            .is_none_or(|r| r.nonce != flight.nonce)
            {
                return Ok(());
            };
            match outcome {
                Response::Sent(post) => {
                    match post {
                        Post::RateLimited(delay) => {
                            if !row.stopped && row.desired.is_none() {
                                row.desired = row.sending.take();
                            }
                            row.sending = None;
                            row.retry_at = now.saturating_add(delay);
                        }
                        Post::Acknowledged(message) if row.acknowledge(&self.data, &message) => {}
                        // A lost acknowledgement never permits a second write.
                        _ => return Ok(()),
                    }
                }
                Response::Checked(Ok((Some(message), _)))
                    if flight.claimed && row.acknowledge(&self.data, &message) => {}
                Response::Checked(Ok((message, source))) if !flight.claimed => {
                    let revision = row.desired.as_ref().ok_or_else(malformed)?;
                    let current = !row.stopped
                        && generation == Some(&row.generation)
                        && flight.started.elapsed() <= Duration::from_secs(5)
                        && api.message_ready()
                        && api.verify_credential(cfg).is_ok()
                        && source.is_none_or(|s| s.current(self, key));
                    let Some(_grant) = current
                        .then(|| guard(&self.data, key, &row, revision))
                        .flatten()
                    else {
                        // A withdrawn source must not win selection on every tick.
                        row.retry_at = now.saturating_add(60_000);
                        return self.save_view(key, row);
                    };
                    let target = row.target().map(str::to_owned);
                    if let Some(message) = message {
                        if correct_message(&self.data, &message, row.target(), &revision.payload) {
                            row.sending = row.desired.take();
                            if !row.acknowledge(&self.data, &message) {
                                return Err(malformed());
                            }
                            return self.save_view(key, row);
                        }
                        if !row.can_edit(&self.data, &message, revision) {
                            row.retry_at = now.saturating_add(60_000);
                            return self.save_view(key, row);
                        }
                    } else if target.is_some() {
                        // A missing or inaccessible target is never authority to post another card.
                        row.retry_at = now.saturating_add(60_000);
                        return self.save_view(key, row);
                    }
                    let payload = revision.payload.clone();
                    row.sending = row.desired.take();
                    row.retry_at = 0;
                    self.save_view(key, row)?;
                    let (api, cfg, nonce) = (api.clone(), cfg.clone(), flight.nonce.clone());
                    self.view_worker.running = Some(Flight {
                        key: flight.key,
                        nonce: flight.nonce,
                        claimed: true,
                        started: Instant::now(),
                        handle: std::thread::Builder::new().spawn(move || {
                            Response::Sent(match target {
                                Some(id) => api.edit_view(&cfg, &id, &payload),
                                None => api.post_view(&cfg, &nonce, &payload),
                            })
                        })?,
                    });
                    return Ok(());
                }
                Response::Checked(_) => row.retry_at = now.saturating_add(60_000),
            }
            return self.save_view(key, row);
        }
        let Some((key, claimed)) = generation.and_then(|g| candidate(&self.data, Some(g), now))
        else {
            return Ok(());
        };
        let row = View::load(&self.data, &key)?;
        if !api.message_ready()
            || (!claimed && row.card.is_none() && !self.pending_publications().is_empty())
        {
            return Ok(());
        }
        let target = row.target().map(str::to_owned);
        let watch = if !claimed && row.card.is_none() {
            self.data["watches"].get(&key).cloned()
        } else {
            None
        };
        let revision = if claimed { row.sending } else { row.desired }.ok_or_else(malformed)?;
        let (api, cfg, nonce) = (api.clone(), cfg.clone(), revision.nonce);
        self.view_worker.running = Some(Flight {
            key,
            nonce: nonce.clone(),
            claimed,
            started: Instant::now(),
            handle: std::thread::Builder::new().spawn(move || {
                Response::Checked(api.verify_credential(&cfg).and_then(|()| {
                    let message = match target {
                        Some(id) => api.owner_message(&cfg, &id),
                        None if claimed => {
                            let history = api.owner_history(&cfg, "", 100)?;
                            let mut matches = history
                                .into_iter()
                                .filter(|message| message["nonce"] == nonce);
                            let first = matches.next();
                            Ok(first.filter(|_| matches.next().is_none()))
                        }
                        None => api.verify_dm(&cfg, None).map(|_| None),
                    }?;
                    let source = watch
                        .as_ref()
                        .map(|w| WatchSource::read(&cfg, w, |id| api.late_owner_message(&cfg, id)))
                        .transpose()?;
                    Ok((message, source))
                }))
            })?,
        });
        Ok(())
    }
}
