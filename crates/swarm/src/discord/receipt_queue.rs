//! Volatile owner controls over the existing personal inbox.
use super::*;
use crate::discord::worker;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const MAX_AGE: Duration = Duration::from_secs(300);
const FRESH: Duration = Duration::from_secs(5);
const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::discord) enum Phase {
    Saved,
    Sending,
    Accepted,
}

#[derive(Clone)]
pub(in crate::discord) struct Item {
    pub(in crate::discord) message_id: String,
    pub(in crate::discord) age_ms: u64,
    pub(in crate::discord) phase: Phase,
    pub(in crate::discord) code: Option<String>,
}

#[derive(Clone, Default)]
pub(in crate::discord) struct View {
    pub(in crate::discord) items: Vec<Item>,
    pub(in crate::discord) waiting: usize,
    pub(in crate::discord) unconfirmed: usize,
    pub(in crate::discord) oldest_age_ms: Option<u64>,
    pub(in crate::discord) recent_without_reply: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::discord) enum Outcome {
    Cancelled,
    AlreadyClaimed,
    Stale,
}

struct Ticket {
    issued: Instant,
    code: String,
    revision: String,
    admission: String,
}

#[derive(Default)]
pub(in crate::discord) struct Tickets {
    scope: String,
    refreshed: Option<Instant>,
    by_message: HashMap<String, Ticket>,
}

fn scope(inbox: &Inbox, cfg: &Config, slot: &str, generation: &str) -> io::Result<String> {
    let identity = &inbox.data["identity"];
    let requested = cfg
        .0
        .get("discussion_slot")
        .map_or("primary", |v| v.as_str().unwrap_or_default());
    if cfg.text("mode") != "personal"
        || !cfg.enabled()
        || !inbox.data["team_discussion"].is_null()
        || cfg.text("installation_id").is_empty()
        || cfg.text("daemon_socket").is_empty()
        || !["owner_id", "application_id", "dm_channel_id"]
            .into_iter()
            .all(|key| snowflake(cfg.text(key)))
        || slot != requested
        || generation.len() > 128
        || inbox.identity()
            != [
                "installation_id",
                "application_id",
                "owner_id",
                "dm_channel_id",
                "daemon_socket",
            ]
            .map(|key| cfg.text(key))
        || !match slot {
            "primary" => identity.as_array().is_some_and(|ids| ids.len() == 5),
            "codex" | "claude" => identity[5] == "personal-command" && identity[6] == slot,
            _ => false,
        }
    {
        return Err(invalid("queue is outside the enrolled personal discussion"));
    }
    hash(&json!([identity, inbox.file, generation]))
}

fn valid_revision(value: &Value) -> bool {
    value.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn edit(stamp: &Value) -> io::Result<Option<OffsetDateTime>> {
    if stamp.is_null() {
        return Ok(None);
    }
    stamp
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
        .map(Some)
        .ok_or_else(|| invalid("unverified Discord edit time"))
}

pub(super) fn cancelled_revision(prior: &Value, edited: &Value) -> io::Result<bool> {
    if prior["state"] == "cancelled" {
        return Ok(edit(edited)? <= edit(&prior["edited_at"])?);
    }
    // A delayed history page must not overwrite or withdraw a newer live edit.
    if !prior["last_cancelled"].is_null()
        && *edited != prior["edited_at"]
        && edit(edited)? <= edit(&prior["edited_at"])?
    {
        return Err(invalid("Discord observation predates the current edit"));
    }
    Ok(false)
}

fn owner_source(inbox: &Inbox, id: &str, row: &Value) -> io::Result<bool> {
    let [_, _, owner, dm, endpoint] = inbox.identity();
    Ok(snowflake(id)
        && inbox.within_consent(id)
        && row["authority"] == "owner_direct"
        && row["author"]["id"] == owner
        && row["route"] == json!({"message_id":id, "channel_id":dm, "guild_id":""})
        && row["supervisor_socket"] == endpoint
        && row["webhook_id"].is_null()
        && row["voice_origin"].is_null()
        && inbox.data["reply_routes"][id].is_null()
        && valid_revision(&row["revision"])
        && row["operation_id"] == inbox.admission_operation(id)?)
}

pub(super) fn verify_cancellations(inbox: &Inbox) -> io::Result<()> {
    for (id, row) in inbox.data["messages"].as_object().unwrap() {
        let previous = &row["last_cancelled"];
        let terminal = row["state"] == "cancelled";
        if !terminal && row.get("last_cancelled").is_none() {
            continue;
        }
        if inbox.data["version"] != ROUTING_VERSION
            || !inbox.data["team_discussion"].is_null()
            || !owner_source(inbox, id, row)?
            || row.get("edited_at").is_none()
            || if terminal {
                row.get("last_cancelled").is_some()
                    || !row["text"].is_null()
                    || !row["worker_operation"].is_null()
                    || !row["native_input_id"].is_null()
                    || edit(&row["edited_at"]).is_err()
            } else {
                previous.as_object().is_none_or(|fields| fields.len() != 2)
                    || !valid_revision(&previous["revision"])
                    || previous.get("edited_at").is_none()
                    || row["revision"] == previous["revision"]
                    || edit(&row["edited_at"])? <= edit(&previous["edited_at"])?
            }
        {
            return Err(invalid("invalid Discord cancellation receipt"));
        }
    }
    Ok(())
}

fn claimed(inbox: &Inbox) -> HashSet<&str> {
    let data = &inbox.data;
    let manager = inbox.manager();
    let mut ids = HashSet::new();
    for input in [
        &manager["input"],
        &manager["handoff"],
        &manager["retirement"]["exhausted_input"],
    ] {
        ids.insert(field(input, "source_id"));
    }
    for request in data["worker_inputs"]
        .as_object()
        .into_iter()
        .flat_map(|r| r.values())
    {
        ids.insert(field(request, "source_id"));
    }
    for operation in inbox
        .late_operations()
        .as_object()
        .into_iter()
        .flat_map(|r| r.values())
    {
        ids.insert(field(operation, "card"));
        ids.insert(field(&operation["anchor"], "source"));
        ids.insert(field(&operation["anchor"]["approval"], "reply"));
    }
    for entry in data["outbox"].as_object().unwrap().values() {
        if entry["state"] != "withdrawn" && !retention::confirmed(entry) {
            ids.insert(field(&entry["proof"], "source_id"));
            ids.insert(field(&entry["proof"], "message_id"));
        }
    }
    ids
}

fn cancellable(inbox: &Inbox, id: &str, row: &Value, claimed: &HashSet<&str>) -> bool {
    row["state"] == "prepared"
        && !claimed.contains(id)
        && inbox.data["late_invalidations"][id].is_null()
        && row["text"].is_string()
        && row
            .get("edited_at")
            .is_some_and(|stamp| edit(stamp).is_ok())
        && row["addressed_text"].is_null()
        && row["worker_operation"].is_null()
        && row["native_binding"].is_null()
        && row["native_input_id"].is_null()
        && row["native_turn_id"].is_null()
        && row["replayed_from"].is_null()
        && (row["reply_target"].is_object()
            || worker::target_text(worker::source_text(row)).is_none())
}

impl Tickets {
    pub(in crate::discord) fn snapshot(
        &mut self,
        inbox: &Inbox,
        cfg: &Config,
        slot: &str,
        generation: &str,
    ) -> io::Result<View> {
        self.refreshed = None;
        inbox.ensure_healthy()?;
        let current = scope(inbox, cfg, slot, generation)?;
        if self.scope != current {
            self.by_message.clear();
            self.scope = current;
        }
        let messages = inbox.data["messages"].as_object().unwrap();
        if messages.len() > MAX_RECORDS {
            return Err(invalid("Discord queue exceeds its admission limit"));
        }
        let captured = Instant::now();
        let now = crate::ipc::spawn::now_ms();
        self.by_message.retain(|id, ticket| {
            let row = inbox.message(id);
            ticket.issued.elapsed() < MAX_AGE
                && row["revision"] == ticket.revision
                && matches!(field(row, "state"), "prepared" | "sending" | "accepted")
        });
        let mut used: HashSet<_> = self.by_message.values().map(|t| t.code.clone()).collect();
        let claimed = claimed(inbox);
        let mut view = View::default();
        for (id, row) in messages {
            let phase = match field(row, "state") {
                "prepared" => Phase::Saved,
                "sending" => Phase::Sending,
                "accepted"
                    if inbox.manager()["input"]["source_id"] == *id
                        && inbox.manager()["input"]["worker_wake"].is_null()
                        && row["native_turn_id"].is_string()
                        && row["native_turn_id"] == inbox.manager()["input"]["turn_id"] =>
                {
                    Phase::Accepted
                }
                _ => continue,
            };
            if !owner_source(inbox, id, row)? {
                continue;
            }
            let created = DISCORD_EPOCH_MS + (id.parse::<u64>().unwrap() >> 22);
            let age_ms = now.saturating_sub(created);
            match phase {
                Phase::Saved => {
                    view.waiting += 1;
                    view.oldest_age_ms = Some(view.oldest_age_ms.unwrap_or(0).max(age_ms));
                }
                Phase::Sending => view.unconfirmed += 1,
                Phase::Accepted => {}
            }
            let code = if !generation.is_empty() && cancellable(inbox, id, row, &claimed) {
                let admission = hash(row)?;
                if self
                    .by_message
                    .get(id)
                    .is_none_or(|t| t.admission != admission)
                {
                    let code = runtime::random_id()?[..16].to_owned();
                    if !used.insert(code.clone()) {
                        return Err(invalid("ambiguous Discord item code"));
                    }
                    self.by_message.insert(
                        id.clone(),
                        Ticket {
                            issued: captured,
                            code,
                            revision: field(row, "revision").into(),
                            admission,
                        },
                    );
                }
                Some(self.by_message[id].code.clone())
            } else {
                if phase == Phase::Saved {
                    self.by_message.remove(id);
                }
                None
            };
            view.items.push(Item {
                message_id: id.clone(),
                age_ms,
                phase,
                code,
            });
        }
        // Recovery is read-only. A silent turn is never put back in the work queue.
        if slot == "primary"
            && let Some(id) = inbox.recent_without_reply(now)
            && owner_source(inbox, id, inbox.message(id))?
        {
            view.recent_without_reply = Some(id.to_owned());
        }
        view.items
            .sort_unstable_by_key(|item| item.message_id.parse::<u64>().unwrap());
        self.refreshed = Some(captured);
        Ok(view)
    }

    pub(in crate::discord) fn cancel<G>(
        &mut self,
        inbox: &mut Inbox,
        cfg: &Config,
        (slot, generation): (&str, &str),
        code: &str,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
        authorize: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<Outcome> {
        inbox.ensure_healthy()?;
        let Some(id) = self
            .by_message
            .iter()
            .find(|(_, ticket)| ticket.code == code)
            .map(|(id, _)| id.clone())
        else {
            return Ok(Outcome::Stale);
        };
        let ticket = self.by_message.remove(&id).unwrap();
        let fresh = || {
            ticket.issued.elapsed() < MAX_AGE
                && self.refreshed.is_some_and(|at| at.elapsed() <= FRESH)
        };
        let row = inbox.message(&id);
        if !fresh()
            || generation.is_empty()
            || inbox.checking_publication
            || scope(inbox, cfg, slot, generation).as_ref().ok() != Some(&self.scope)
            || !owner_source(inbox, &id, row)?
            || row["revision"] != ticket.revision
        {
            return Ok(Outcome::Stale);
        }
        if matches!(field(row, "state"), "sending" | "accepted") {
            return Ok(Outcome::AlreadyClaimed);
        }
        if !cancellable(inbox, &id, row, &claimed(inbox)) || hash(row)? != ticket.admission {
            return Ok(Outcome::Stale);
        }
        let Some(source) = current(&id)? else {
            return Ok(Outcome::Stale);
        };
        if !inbox.current_personal(row, &source, current)? {
            return Ok(Outcome::Stale);
        }
        let attachments = row["received_files"].is_array().then(|| row.clone());
        let mut next = inbox.data.clone();
        next["version"] = json!(ROUTING_VERSION);
        let record = next["messages"][&id].as_object_mut().unwrap();
        record.shift_remove("text");
        record.shift_remove("last_cancelled");
        record.insert("state".into(), json!("cancelled"));
        // Finish remote reads before taking either guard. The writer compares the full disk image.
        let grant = authorize()?;
        let writer = inbox.late_writer()?;
        if !fresh() || hash(inbox.message(&id))? != ticket.admission {
            return Ok(Outcome::Stale);
        }
        inbox.write_locked(next)?;
        drop(writer);
        drop(grant);
        if let Some(old) = attachments {
            inbox.retire_attachments(&id, &old)?;
        }
        Ok(Outcome::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str) -> Value {
        json!({"id":id,"channel_id":"400","author":{"id":"300"},"content":"private request","type":0,"attachments":[]})
    }

    struct Queue {
        dir: PathBuf,
        cfg: Config,
        inbox: Inbox,
        tickets: Tickets,
    }

    impl Queue {
        fn new() -> Self {
            let dir = crate::test_temp::root().join(runtime::random_id().unwrap());
            runtime::private_dir(&dir).unwrap();
            let cfg = Config(
                json!({"enabled":true,"mode":"personal","installation_id":"fixture",
                "application_id":"200","owner_id":"300","dm_channel_id":"400","daemon_socket":"/fixture/supervisor"}),
            );
            let mut inbox = Inbox::open(&dir, &cfg).unwrap();
            inbox.checkpoint("100").unwrap();
            inbox.admit(&source("101")).unwrap().unwrap();
            Self {
                dir,
                cfg,
                inbox,
                tickets: Tickets::default(),
            }
        }

        fn view(&mut self) -> View {
            self.tickets
                .snapshot(&self.inbox, &self.cfg, "primary", "grant")
                .unwrap()
        }

        fn code(&mut self) -> String {
            self.view().items[0].code.clone().unwrap()
        }

        fn cancel(&mut self, code: &str, source: Option<Value>) -> io::Result<Outcome> {
            self.tickets.cancel(
                &mut self.inbox,
                &self.cfg,
                ("primary", "grant"),
                code,
                |_| Ok(source.clone()),
                || Ok(()),
            )
        }

        fn reopen(&mut self) {
            self.inbox = Inbox::open(&self.dir, &self.cfg).unwrap();
            self.tickets = Tickets::default();
        }
    }

    impl Drop for Queue {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    #[test]
    fn snapshots_are_ordered_read_only_and_tickets_expire_without_sliding() {
        let mut q = Queue::new();
        q.inbox.admit(&source("1000")).unwrap();
        q.inbox.admit(&source("105")).unwrap();
        let before = std::fs::read(&q.inbox.file).unwrap();
        let view = q.view();
        assert_eq!((view.waiting, view.unconfirmed), (3, 0));
        assert_eq!(
            view.items
                .iter()
                .map(|item| item.message_id.as_str())
                .collect::<Vec<_>>(),
            ["101", "105", "1000"]
        );
        assert_eq!(view.oldest_age_ms, Some(view.items[0].age_ms));
        assert!(view.items.iter().all(|item| item.phase == Phase::Saved));
        assert_eq!(
            view.items
                .iter()
                .map(|item| &item.code)
                .collect::<HashSet<_>>()
                .len(),
            3
        );
        let first = q.code();
        assert_eq!(first.len(), 16);
        assert_eq!(view.items[0].code.as_ref(), Some(&first));
        let issued = q.tickets.by_message["101"].issued;
        assert_eq!(first, q.code());
        assert_eq!(q.tickets.by_message["101"].issued, issued);
        q.tickets.by_message.get_mut("101").unwrap().issued -= MAX_AGE;
        assert_eq!(
            q.cancel(&first, Some(source("101"))).unwrap(),
            Outcome::Stale
        );
        let second = q.code();
        assert_ne!(second, first);
        q.tickets.refreshed = Some(Instant::now() - FRESH);
        assert_eq!(
            q.cancel(&second, Some(source("101"))).unwrap(),
            Outcome::Stale
        );
        let third = q.code();
        let read_only = q.tickets.snapshot(&q.inbox, &q.cfg, "primary", "").unwrap();
        assert_eq!(read_only.waiting, 3);
        assert!(read_only.items.iter().all(|item| item.code.is_none()));
        assert_ne!(q.code(), third);
        let code = q.code();
        q.reopen();
        assert_ne!(q.code(), code);
        assert_eq!(
            q.cancel(&code, Some(source("101"))).unwrap(),
            Outcome::Stale
        );
        assert_eq!(std::fs::read(&q.inbox.file).unwrap(), before);
    }

    fn complete(inbox: &mut Inbox, id: &str, now: u64, publications: &[String]) -> io::Result<()> {
        let turn = format!("turn-{id}");
        let row = inbox.message(id);
        let rev = field(row, "revision").to_owned();
        let binding = json!({"conversation_id":"discord-teammate-first","provider":"codex"});
        let origin = json!({"message_id":id,"installation_id":"fixture","kind":"owner_direct","actor_id":"300",
            "requester_id":"300","channel_id":"400","discussion_id":"first",
            "revision":rev,"request_id":row["operation_id"]});
        let nonce = crate::discord::manager_nonce(
            "first",
            &origin["request_id"],
            &origin["revision"],
            &binding,
            &json!(0),
        )?;
        let mut manager = json!({"binding":binding,"input":{"source_id":id,
            "composer":{"origin":origin,"manager_admission":{"nonce":nonce,"binding":binding,"expected_external_input":0}}}});
        inbox.cutover(id, &rev, manager.clone())?;
        manager["input"]["turn_id"] = json!(turn);
        inbox.settled_input(id, manager.clone())?;
        let observation = json!({"state":"completed","native_input_id":nonce,"native_turn_id":turn,"external_input":0});

        inbox.retire_completed_input(manager, &observation, now, publications, false)
    }

    #[test]
    fn no_written_reply_is_a_recent_verified_observation_and_never_work() -> io::Result<()> {
        let mut q = Queue::new();
        let now = crate::ipc::spawn::now_ms();
        complete(&mut q.inbox, "101", now, &[])?;
        q.reopen();
        let before = runtime::read_json(&q.inbox.file)?;
        let view = q.view();
        assert!(view.items.is_empty() && view.waiting == 0 && view.unconfirmed == 0);
        assert_eq!(view.recent_without_reply.as_deref(), Some("101"));
        assert_eq!(runtime::read_json(&q.inbox.file)?, before);
        assert!(
            q.inbox
                .recent_without_reply(now + reply_notice::WINDOW_MS)
                .is_none()
        );
        q.inbox.data["messages"]["101"]["native_completion"]["digest"] = json!("changed");
        assert!(q.view().recent_without_reply.is_none());
        Ok(())
    }

    #[test]
    fn recover_tracks_the_last_completed_edit_and_rechecks_its_source() -> io::Result<()> {
        let mut q = Queue::new();
        let now = crate::ipc::spawn::now_ms();
        let code = q.code();
        assert_eq!(q.cancel(&code, Some(source("101")))?, Outcome::Cancelled);
        q.inbox.admit(&source("102"))?;
        complete(&mut q.inbox, "102", now - 1, &[])?;
        let mut edited = source("101");
        edited["edited_timestamp"] = json!("2026-12-19T10:30:00Z");
        edited["content"] = json!("new request");
        q.inbox.admit(&edited)?;
        complete(&mut q.inbox, "101", now, &[])?;
        q.reopen();
        assert_eq!(q.view().recent_without_reply.as_deref(), Some("101"));
        assert_eq!(q.inbox.history_references(), [101].into());
        q.inbox.refresh_personal("101", None, |_| unreachable!())?;
        q.reopen();
        assert!(q.inbox.history_references().is_empty());
        assert!(q.view().recent_without_reply.is_none());
        Ok(())
    }

    #[test]
    fn a_later_reply_suppresses_recovery_through_compaction_and_the_next_turn() -> io::Result<()> {
        let mut q = Queue::new();
        let now = crate::ipc::spawn::now_ms();
        complete(&mut q.inbox, "101", now, &[])?;
        let (nonce, proof) = fixture_publication("worker result");
        let mut data = q.inbox.data.clone();
        data["outbox"][&nonce] = json!({"proof":proof,"proof_digest":hash(&proof)?,"body":proof["body"],
            "state":"sent","rest_acknowledged":true,"message_id":"4001"});
        retention::retire_settled_publications(&mut data, now);
        q.inbox.save(data)?;
        q.reopen();
        assert!(q.view().recent_without_reply.is_none());
        assert!(q.inbox.history_references().is_empty());
        let mut expired = q.inbox.data.clone();
        retention::retire_settled_publications(&mut expired, now + reply_notice::WINDOW_MS);
        assert!(expired["outbox"][&nonce].is_null());
        q.inbox.admit(&source("102"))?;
        // Equal completion timestamps use the larger Discord snowflake.
        complete(&mut q.inbox, "102", now, &["reply".into()])?;
        let mut data = q.inbox.data.clone();
        retention::retire_settled_publications(&mut data, now);
        q.inbox.save(data)?;
        assert!(q.inbox.publication(&nonce).is_null());
        assert!(q.view().recent_without_reply.is_none());
        q.inbox.withdraw("102")?;
        q.reopen();
        assert!(q.view().recent_without_reply.is_none());
        assert!(q.inbox.history_references().is_empty());
        Ok(())
    }

    #[test]
    fn cancellation_survives_restart_and_only_a_new_edit_can_be_queued() {
        let mut q = Queue::new();
        let code = q.code();
        let revision = q.inbox.message("101")["revision"].clone();
        assert_eq!(
            q.cancel(&code, Some(source("101"))).unwrap(),
            Outcome::Cancelled
        );
        assert_eq!(
            q.cancel(&code, Some(source("101"))).unwrap(),
            Outcome::Stale
        );
        assert_eq!(q.inbox.data["version"], ROUTING_VERSION);
        assert_eq!(q.inbox.message("101")["state"], "cancelled");
        assert!(q.inbox.message("101")["text"].is_null());
        assert!(
            !std::fs::read_to_string(&q.inbox.file)
                .unwrap()
                .contains(&code)
        );
        assert!(
            q.inbox
                .cutover("101", revision.as_str().unwrap(), json!({}))
                .is_err()
        );
        q.reopen();
        assert!(q.inbox.admit(&source("101")).unwrap().is_none());
        q.inbox.withdraw("101").unwrap();
        assert_eq!(q.inbox.message("101")["state"], "cancelled");
        assert!(q.inbox.next_prepared().is_none());
        let mut edited = source("101");
        edited["edited_timestamp"] = json!("2026-12-19T10:30:00.123456Z");
        edited["content"] = json!("different request");
        let saved = q.inbox.admit(&edited).unwrap().unwrap();
        assert_ne!(saved["revision"], revision);
        assert_eq!(saved["last_cancelled"]["revision"], revision);
        q.reopen();
        assert!(q.inbox.admit(&source("101")).is_err());
        assert_eq!(q.inbox.admit(&edited).unwrap().unwrap(), saved);
        let new_code = q.code();
        assert_ne!(new_code, code);
        assert_eq!(
            q.cancel(&new_code, Some(edited.clone())).unwrap(),
            Outcome::Cancelled
        );
        q.reopen();
        for stamp in [
            Value::Null,
            json!("2026-12-19T10:30:00Z"),
            json!("2026-12-19T11:30:00.123456+01:00"),
        ] {
            edited["edited_timestamp"] = stamp;
            assert!(q.inbox.admit(&edited).unwrap().is_none());
        }
        edited["edited_timestamp"] = json!("2026-12-19T10:30:00.123457Z");
        q.inbox.admit(&edited).unwrap().unwrap();
        assert_eq!(q.view().waiting, 1);
        let mut damaged = q.inbox.data.clone();
        damaged["version"] = json!(VOICE_VERSION);
        runtime::write_json(&q.inbox.file, &damaged).unwrap();
        assert!(Inbox::open(&q.dir, &q.cfg).is_err());
    }

    #[test]
    fn late_gateway_and_history_leave_the_terminal_and_keep_the_next_message() {
        use crate::discord::service;

        let mut q = Queue::new();
        let code = q.code();
        q.cancel(&code, Some(source("101"))).unwrap();
        q.reopen();
        let terminal = q.inbox.message("101").clone();
        for event in ["MESSAGE_CREATE", "MESSAGE_UPDATE", "MESSAGE_DELETE"] {
            service::ingest(
                &q.cfg,
                &mut q.inbox,
                &json!({"t":event,"d":source("101")}),
                |id| Ok(Some(source(id))),
            )
            .unwrap();
        }
        service::repair(
            &mut q.inbox,
            |_| Ok(vec![source("102"), source("101")]),
            |id| Ok(Some(source(id))),
            &(),
        )
        .unwrap();
        assert_eq!(q.inbox.cursor(), Some("102"));
        q.reopen();
        assert_eq!(q.inbox.message("101"), &terminal);
        assert_eq!(q.inbox.pending_ids(), [102]);
        assert_eq!(q.view().items[0].message_id, "102");
    }

    #[test]
    fn changed_or_missing_source_and_changed_authority_burn_the_code_without_writing() {
        let mut q = Queue::new();
        let before = q.inbox.data.clone();
        for (field, replacement) in [
            ("id", json!("102")),
            ("channel_id", json!("499")),
            ("author", json!({"id":"301"})),
            ("author", json!({"id":"300","bot":true})),
            ("author", json!({"id":"300","system":true})),
            ("guild_id", json!("42")),
            ("webhook_id", json!("55")),
            ("content", json!("changed")),
            ("type", json!(19)),
            ("attachments", json!([{}])),
            ("edited_timestamp", json!("2026-12-19T10:00:00Z")),
        ] {
            let code = q.code();
            let mut changed = source("101");
            changed[field] = replacement;
            assert_eq!(
                q.cancel(&code, Some(changed)).unwrap(),
                Outcome::Stale,
                "{field}"
            );
            assert_eq!(
                q.cancel(&code, Some(source("101"))).unwrap(),
                Outcome::Stale
            );
        }
        let deleted = q.code();
        assert_eq!(q.cancel(&deleted, None).unwrap(), Outcome::Stale);
        for (slot, generation) in [("codex", "grant"), ("primary", "other"), ("primary", "")] {
            let code = q.code();
            let outcome = q
                .tickets
                .cancel(
                    &mut q.inbox,
                    &q.cfg,
                    (slot, generation),
                    &code,
                    |_| panic!("foreign code read the source"),
                    || Ok(()),
                )
                .unwrap();
            assert_eq!(outcome, Outcome::Stale);
        }
        let mut other = q.cfg.clone();
        other.0["daemon_socket"] = json!("/fixture/other");
        let code = q.code();
        let outcome = q
            .tickets
            .cancel(
                &mut q.inbox,
                &other,
                ("primary", "grant"),
                &code,
                |_| panic!("wrong supervisor"),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(outcome, Outcome::Stale);
        let code = q.code();
        let result = q.tickets.cancel(
            &mut q.inbox,
            &q.cfg,
            ("primary", "grant"),
            &code,
            |id| {
                let _ledger = crate::discord::worker_input::lock_ledger(&q.dir)?;
                Ok(Some(source(id)))
            },
            || Err::<(), _>(invalid("revoked")),
        );
        assert_eq!(result.unwrap_err().to_string(), "revoked");
        assert_eq!(q.inbox.data, before);
        assert_eq!(runtime::read_json(&q.inbox.file).unwrap(), before);
    }

    #[test]
    fn a_claim_wins_before_or_during_cancellation_and_completed_turns_leave_the_view() {
        let mut q = Queue::new();
        let code = q.code();
        let revision = field(q.inbox.message("101"), "revision").to_owned();
        let mut manager = json!({"input":{"source_id":"101","composer":{"manager_admission":{"nonce":"a".repeat(64)}}}});
        q.inbox.cutover("101", &revision, manager.clone()).unwrap();
        let sending = q.view();
        assert_eq!((sending.waiting, sending.unconfirmed), (0, 1));
        assert_eq!(sending.items[0].phase, Phase::Sending);
        assert!(sending.items[0].code.is_none());
        assert_eq!(q.cancel(&code, None).unwrap(), Outcome::AlreadyClaimed);
        manager["input"]["turn_id"] = json!("turn");
        q.inbox.settled_input("101", manager).unwrap();
        let active = q.view();
        assert_eq!(active.items[0].phase, Phase::Accepted);
        assert!(active.items[0].code.is_none());
        q.inbox.set_manager(Value::Null).unwrap();
        assert!(q.view().items.is_empty());

        let mut q = Queue::new();
        let code = q.code();
        let mut concurrent = Inbox::open(&q.dir, &q.cfg).unwrap();
        let result = q.tickets.cancel(&mut q.inbox,&q.cfg,("primary","grant"),&code,
            |id|Ok(Some(source(id))),|| concurrent.cutover("101",&revision,
                json!({"input":{"source_id":"101","composer":{"manager_admission":{"nonce":"b".repeat(64)}}}})));
        assert!(result.is_err());
        q.reopen();
        assert_eq!(q.inbox.message("101")["state"], "sending");
    }

    #[test]
    fn foreign_routes_voice_workers_approvals_and_unresolved_sends_never_get_codes() {
        let mut q = Queue::new();
        let saved = q.inbox.data.clone();
        for (field, value) in [
            ("worker_operation", json!("semantic")),
            ("replayed_from", json!({})),
            ("native_input_id", json!("turn")),
            (
                "text",
                json!("ep-aabbccdd/00112233445566778899aabb worker input"),
            ),
            ("voice_origin", json!({})),
            ("authority", json!("team_participant")),
            ("author", json!({"id":"301"})),
            ("supervisor_socket", json!("/foreign")),
            ("operation_id", json!("other")),
            (
                "route",
                json!({"guild_id":"11","channel_id":"400","message_id":"101"}),
            ),
        ] {
            let code = q.code();
            q.inbox.data["messages"]["101"][field] = value;
            assert!(
                q.view().items.iter().all(|item| item.code.is_none()),
                "{field}"
            );
            assert_eq!(
                q.cancel(&code, Some(source("101"))).unwrap(),
                Outcome::Stale
            );
            q.inbox.data = saved.clone();
        }
        for (field, value) in [
            ("manager", json!({"input":{"source_id":"101"}})),
            ("manager", json!({"handoff":{"source_id":"101"}})),
            ("worker_inputs", json!({"op":{"source_id":"101"}})),
            (
                "late_operations",
                json!({"op":{"anchor":{"approval":{"reply":"101"}}}}),
            ),
            ("reply_routes", json!({"101":{"slot":"codex"}})),
            (
                "outbox",
                json!({"notice":{"proof":{"source_id":"101"},"state":"sending"}}),
            ),
            (
                "outbox",
                json!({"notice":{"proof":{"source_id":"101"},"state":"uncertain"}}),
            ),
            (
                "outbox",
                json!({"notice":{"proof":{"source_id":"101"},"state":"sent","message_id":"105"}}),
            ),
        ] {
            let code = q.code();
            q.inbox.data[field] = value;
            assert!(
                q.view().items.iter().all(|item| item.code.is_none()),
                "{field}"
            );
            assert_eq!(
                q.cancel(&code, Some(source("101"))).unwrap(),
                Outcome::Stale
            );
            q.inbox.data = saved.clone();
        }
        q.inbox.data["team_discussion"] = json!({"guild_id":"11"});
        assert!(
            q.tickets
                .snapshot(&q.inbox, &q.cfg, "primary", "grant")
                .is_err()
        );
        q.inbox.data = saved;
        for id in 102..102 + MAX_RECORDS {
            q.inbox.data["messages"][id.to_string()] = json!({});
        }
        assert!(
            q.tickets
                .snapshot(&q.inbox, &q.cfg, "primary", "grant")
                .is_err()
        );
    }

    #[test]
    fn only_the_target_writer_can_cancel_a_reply_after_rechecking_both_messages() {
        let mut q = Queue::new();
        let dir = q.dir.join("codex");
        runtime::private_dir(&dir).unwrap();
        let mut cfg = q.cfg.clone();
        cfg.0["discussion_slot"] = json!("codex");
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.enable_replies("100").unwrap();
        inbox.admit(&source("101")).unwrap().unwrap();
        let mut reply = source("102");
        reply["type"] = json!(19);
        reply["message_reference"] = json!({"channel_id":"400","message_id":"101"});
        inbox
            .admit_personal(&reply, |id| Ok(Some(source(id))))
            .unwrap()
            .unwrap();
        let mut tickets = Tickets::default();
        let view = tickets.snapshot(&inbox, &cfg, "codex", "grant").unwrap();
        let code = view.items[1].code.as_ref().unwrap();
        assert_eq!(q.cancel(code, Some(reply.clone())).unwrap(), Outcome::Stale);
        let outcome = tickets
            .cancel(
                &mut inbox,
                &cfg,
                ("codex", "grant"),
                code,
                |id| Ok((id == "102").then(|| reply.clone())),
                || Ok(()),
            )
            .unwrap();
        assert_eq!(outcome, Outcome::Stale);
        assert_eq!(inbox.pending_count(), 2);
        let view = tickets.snapshot(&inbox, &cfg, "codex", "grant").unwrap();
        let code = view.items[1].code.as_ref().unwrap();
        let outcome = tickets
            .cancel(
                &mut inbox,
                &cfg,
                ("codex", "grant"),
                code,
                |id| {
                    Ok(Some(if id == "102" {
                        reply.clone()
                    } else {
                        source(id)
                    }))
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(outcome, Outcome::Cancelled);
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        assert!(
            inbox
                .admit_personal(&reply, |id| Ok(Some(source(id))))
                .unwrap()
                .is_none()
        );
        assert_eq!(inbox.pending_ids(), [101]);
    }

    #[test]
    fn failed_commit_requires_reopen_and_never_returns_a_success_receipt() {
        for after in [false, true] {
            let mut q = Queue::new();
            let code = q.code();
            q.inbox.fail_before_rename = !after;
            q.inbox.fail_after_commit = after;
            assert!(q.cancel(&code, Some(source("101"))).is_err());
            assert!(q.inbox.ensure_healthy().is_err());
            assert!(
                q.tickets
                    .snapshot(&q.inbox, &q.cfg, "primary", "grant")
                    .is_err()
            );
            q.reopen();
            assert_eq!(
                q.inbox.message("101")["state"],
                if after { "cancelled" } else { "prepared" }
            );
            assert_eq!(q.inbox.admit(&source("101")).unwrap().is_none(), after);
        }
    }
}
