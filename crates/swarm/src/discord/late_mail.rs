//! Personal connector ownership of late grants and the native handoff boundary.
pub(super) mod proposal;
use super::{
    config::{Config, invalid, snowflake},
    dispatcher::{Audience, Dispatcher},
    receipt::{Inbox, hash},
};
use crate::{
    ipc::{field, spawn::now_ms},
    supervisor::{
        late_mail_peer::{self, CAP},
        mail,
        mail_store::late,
        runtime,
    },
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

const MAX_OPERATIONS: usize = 96;
const CHECK_TIME: Duration = Duration::from_secs(8);
const BACKOFF: Duration = Duration::from_secs(2);

pub(super) fn configured(cfg: &Config, agent: &str) -> bool {
    cfg.text("mode") == "personal" && cfg.text("project_access") == "vm" && agent == "codex"
}

fn capable(binding: &Value) -> bool {
    binding["provider"] == "codex" && binding["late_mail"] == CAP
}

fn explicit(source: &Value, origin: &Value, scope: &Value) -> bool {
    source["authority"] == "owner_direct"
        && source["route"]
            == json!({"guild_id":"","channel_id":scope["channel_id"],"message_id":origin["message_id"]})
        && source["author"]["id"] == scope["owner_id"]
        && source["supervisor_socket"] == scope["supervisor_socket"]
        && source["received_files"].is_null()
        && source["reply_target"].is_null()
        && source["voice_origin"].is_null()
        && origin["kind"] == "owner_direct"
        && origin["installation_id"] == scope["installation_id"]
        && origin["channel_id"] == scope["channel_id"]
        && origin["actor_id"] == scope["owner_id"]
        && origin["requester_id"] == scope["owner_id"]
        && origin["voice"].is_null()
        && field(origin, "guild_id").is_empty()
        && source["revision"] == origin["revision"]
        && source["operation_id"] == origin["request_id"]
        && hash(&json!([
            scope["owner_id"],
            source["text"],
            scope["channel_id"],
            "",
            origin["message_id"],
            source["edited_at"],
            "",
            null
        ]))
        .is_ok_and(|revision| source["revision"] == revision)
}

fn command(args: &Value) -> io::Result<Option<String>> {
    let refused = || invalid("invalid exact late mailbox arguments");
    let action = field(args, "action");
    let (target, keys) = match action {
        "inspect" => ("session", &["action", "session"][..]),
        "status" => ("operation", &["action", "operation"][..]),
        "offer" => ("incarnation", &["action", "session", "incarnation"][..]),
        "revoke" => ("attempt", &["action", "session", "attempt"][..]),
        _ => return Err(refused()),
    };
    if args.as_object().is_none_or(|object| {
        object.len() != keys.len()
            || keys.iter().any(|key| {
                let value = field(args, key);
                value.is_empty()
                    || value.len() > 256
                    || value.chars().any(|c| c.is_control() || c.is_whitespace())
            })
    }) {
        return Err(refused());
    }
    if action != "status"
        && !field(args, "session")
            .split_once('/')
            .is_some_and(|(ep, id)| {
                ep.strip_prefix("ep-").is_some_and(|hash| {
                    hash.len() == 8 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                }) && runtime::valid_id(id)
            })
    {
        return Err(refused());
    }
    let value = field(args, target);
    if matches!(action, "inspect" | "status") {
        return Ok(None);
    }
    if action == "offer" && (value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()))
        || action == "revoke" && !late::is_attempt(value)
    {
        return Err(refused());
    }
    Ok(Some(format!(
        "mailbox {action} {} {value}",
        field(args, "session")
    )))
}

fn anchor(input: &Value, source: &Value) -> Value {
    let composer = &input["composer"];
    json!({"source":input["source_id"],"revision":source["revision"],"command":source["text"],
        "edited_at":source["edited_at"],"binding":composer["manager_admission"]["binding"],
        "nonce":composer["manager_admission"]["nonce"]})
}

fn fresh(id: &str, now: u64) -> bool {
    id.parse::<u64>()
        .ok()
        .and_then(|id| (id >> 22).checked_add(1_420_070_400_000))
        .is_some_and(|issued| issued <= now + 30_000 && now.saturating_sub(issued) <= 3_600_000)
}

fn public_operation(operation: &Value) -> Value {
    let mut result = json!({"operation":operation["id"],"state":operation["state"]});
    if operation["result"].is_object() {
        result["result"] = operation["result"].clone();
    }
    result
}

fn anchor_text(anchor: &Value) -> &Value {
    if anchor["approval"].is_object() {
        &anchor["approval"]["parent_text"]
    } else {
        &anchor["command"]
    }
}

fn exact_live_source(cfg: &Config, anchor: &Value, source: &Value) -> io::Result<bool> {
    if source["id"] != anchor["source"]
        || source["channel_id"] != cfg.text("dm_channel_id")
        || !source["type"].is_u64()
        || !source["content"].is_string()
        || !source["author"]["id"].is_string()
        || !source["attachments"].is_array()
        || !(source["edited_timestamp"].is_null() || source["edited_timestamp"].is_string())
    {
        return Err(invalid("Discord returned incomplete exact-source evidence"));
    }
    Ok(source["author"]["id"] == cfg.text("owner_id")
        && source["author"]["bot"].as_bool() != Some(true)
        && source["author"]["system"].as_bool() != Some(true)
        && source["type"] == 0
        && source["guild_id"].is_null()
        && source["webhook_id"].is_null()
        && source["message_reference"].is_null()
        && source["referenced_message"].is_null()
        && source["message_snapshots"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && source["attachments"].as_array().is_some_and(Vec::is_empty)
        && source["content"] == *anchor_text(anchor)
        && source["edited_timestamp"] == anchor["edited_at"]
        && hash(&json!([
            source["author"]["id"],
            source["content"],
            source["channel_id"],
            "",
            source["id"],
            source["edited_timestamp"],
            "",
            null
        ]))? == anchor["revision"])
}

impl Dispatcher {
    pub(super) fn mailbox_tool(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        call: &Value,
    ) -> io::Result<Value> {
        let scope = self.scope(cfg);
        let state = inbox.manager();
        let input = &state["input"];
        let composer = &input["composer"];
        let origin = &composer["origin"];
        let id = field(input, "source_id");
        let source = inbox.late_source(id);
        let args = &call["arguments"];
        let exact = command(args)?;
        if !configured(cfg, field(&scope["launch"], "agent"))
            || !capable(&state["binding"])
            || !input["worker_wake"].is_null()
            || !input["draft_retry"].is_null()
            || !input["activation_hold"].is_null()
            || !snowflake(id)
            || origin["message_id"] != id
            || composer["manager_admission"]["binding"] != state["binding"]
            || !explicit(source, origin, &scope)
            || inbox.late_invalidated(id, &source["revision"])
            || exact
                .as_ref()
                .is_some_and(|command| source["text"] != *command)
        {
            return Err(invalid(
                "late mailbox tool is outside the exact ordinary owner input",
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut sorted = args.clone();
        sorted.sort_all_objects();
        let proof = self
            .owner
            .prove_mailbox(composer, &hash(&sorted)?, &call["meta"], deadline)?;
        if source["state"] == "sending" && input["turn_id"].is_null() {
            return Ok(
                json!({"state":"retryable","effect":false,"reason":"owner admission is still sending"}),
            );
        }
        if source["state"] != "accepted"
            || source["native_binding"] != state["binding"]
            || source["native_input_id"] != proof["native_input_id"]
            || proof["native_turn_id"] != input["turn_id"]
        {
            return Err(invalid(
                "late mailbox tool belongs to a different native turn",
            ));
        }
        let action = field(args, "action");
        if action == "inspect" {
            let session = field(args, "session");
            let worker = target(cfg, self.owner.late_route()?, session, deadline)?;
            return Ok(
                json!({"session":session,"incarnation":worker["incarnation"],"eligible":worker["worker"].is_object()}),
            );
        }
        if action == "status" {
            let prior = &inbox.late_operations()[field(args, "operation")];
            if prior.is_null()
                || prior["anchor"]["binding"]["conversation_id"]
                    != state["binding"]["conversation_id"]
            {
                return Err(invalid("unknown late mailbox operation"));
            }
            return Ok(public_operation(prior));
        }
        let anchor = anchor(input, source);
        let digest = hash(&json!([
            cfg.text("installation_id"),
            anchor["source"],
            anchor["revision"],
            exact
        ]))?;
        let operation = format!("late-op-v1-{digest}");
        let prior = &inbox.late_operations()[&operation];
        if !prior.is_null() {
            return Ok(public_operation(prior));
        }
        if !fresh(id, now_ms()) {
            return Err(invalid("owner mailbox command is older than one hour"));
        }
        let proposed = json!({"id":operation,"state":"pending verification","anchor":anchor,"arguments":args,
            "proof":proof,"created_at":now_ms(),"attempt":if action == "offer" {format!("late-v1-{digest}")} else {field(args,"attempt").to_owned()}});
        inbox.late_operation(&proposed, MAX_OPERATIONS)?;
        Ok(public_operation(&proposed))
    }
}

fn target(cfg: &Config, route: &Value, session: &str, deadline: Instant) -> io::Result<Value> {
    let mut client = late_mail_peer::connect(route, deadline)?;
    cfg.check_supervisor(&client, &[CAP])?;
    let timeout = deadline.saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let result = client.exchange(
        json!({"op":"late_mail_target","session_id":session}),
        "late_mail_target",
        timeout,
    )?;
    if result["session_id"] != session
        || result["endpoint_id"] != client.endpoint()
        || result["worker"].is_object() && result["worker"]["session"] != session
    {
        return Err(invalid("late mailbox target receipt did not correlate"));
    }
    Ok(result)
}

fn current(inbox: &Inbox, anchor: &Value) -> bool {
    let id = field(anchor, "source");
    let row = inbox.late_source(id);
    row["state"] == "accepted"
        && row["revision"] == anchor["revision"]
        && row["native_binding"] == anchor["binding"]
        && row["native_input_id"] == anchor["nonce"]
        && row["text"] == *anchor_text(anchor)
        && !inbox.late_invalidated(id, &anchor["revision"])
        && !proposal::invalidated(inbox.late_data(), anchor)
}

enum Check {
    Owner(Value),
    Grant(Value),
}

impl Check {
    fn anchor(&self) -> &Value {
        match self {
            Self::Owner(row) | Self::Grant(row) => &row["anchor"],
        }
    }
    fn id(&self) -> &str {
        match self {
            Self::Owner(row) => field(row, "id"),
            Self::Grant(row) => field(row, "attempt"),
        }
    }
}

type SourceRead = Receiver<io::Result<Option<Value>>>;

struct InFlight {
    check: Check,
    result: SourceRead,
    deadline: Instant,
}

#[derive(Default)]
pub(super) struct Maintenance {
    in_flight: Option<InFlight>,
    publication: Option<proposal::Publication>,
    retry: BTreeMap<String, Instant>,
    next_sweep: Option<Instant>,
    verified: BTreeMap<String, Instant>,
    last_grant: String,
}

impl Maintenance {
    pub(super) fn tick(
        &mut self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        dispatcher: &Dispatcher,
    ) -> io::Result<()> {
        if !configured(cfg, field(&dispatcher.launch(), "agent")) {
            return Ok(());
        }
        let now = Instant::now();
        let root = dispatcher.owner.mailbox_root()?;
        let scope = dispatcher.scope(cfg);
        if let Some(task) = self.publication.as_mut()
            && task.poll(cfg, inbox, api, dispatcher, &scope, &root)?
        {
            self.publication = None;
        }
        self.retry.retain(|_, due| *due > now);
        self.verified
            .retain(|_, passed| now.duration_since(*passed) <= CHECK_TIME);
        if let Some(task) = self.in_flight.take() {
            let result = match task.result.try_recv() {
                Ok(Ok(source)) if now <= task.deadline => source
                    .as_ref()
                    .map(|source| {
                        let anchor = task.check.anchor();
                        if anchor["approval"].is_object() {
                            Ok(exact_live_source(cfg, anchor, &source["parent"])?
                                && proposal::evidence(
                                    cfg,
                                    &anchor["approval"],
                                    &source["card"],
                                    &source["reply"],
                                ))
                        } else {
                            exact_live_source(cfg, anchor, source)
                        }
                    })
                    .transpose()
                    .ok()
                    .map(|present| present.unwrap_or(false)),
                Err(TryRecvError::Empty) if now < task.deadline => {
                    self.in_flight = Some(task);
                    return Ok(());
                }
                _ => None,
            };
            if let Some(verified) = result {
                if task.check.anchor()["approval"].is_object()
                    && crate::discord::verify_manager_vm_scope(&scope, Some(&root)).is_err()
                {
                    self.retry.insert(task.check.id().to_owned(), now + BACKOFF);
                    return Ok(());
                }
                let anchor = task.check.anchor();
                let source_id = field(anchor, "source");
                if !verified
                    && inbox.late_source(source_id)["revision"] == task.check.anchor()["revision"]
                    && let Err(error) = inbox.invalidate_late(if anchor["approval"].is_object() {
                        field(&anchor["approval"], "reply")
                    } else {
                        source_id
                    })
                {
                    self.retry.insert(task.check.id().to_owned(), now + BACKOFF);
                    return Err(error);
                }
                let worker = match &task.check {
                    Check::Owner(row) if verified && row["arguments"]["action"] == "offer" => {
                        match target(
                            cfg,
                            dispatcher.owner.late_route()?,
                            field(&row["arguments"], "session"),
                            now + Duration::from_millis(400),
                        ) {
                            Ok(worker) => worker["worker"].clone(),
                            Err(_) => {
                                self.retry.insert(task.check.id().to_owned(), now + BACKOFF);
                                return Ok(());
                            }
                        }
                    }
                    _ => Value::Null,
                };
                if let Ok(_effect) = super::lock_manager_mail_effect(&scope) {
                    let valid = verified && current(inbox, task.check.anchor());
                    match &task.check {
                        Check::Owner(row) => {
                            self.commit_owner(inbox, &root, &scope, row, valid, &worker)?
                        }
                        Check::Grant(grant) => {
                            let _writer = inbox.late_writer()?;
                            let attempt = field(grant, "attempt");
                            if valid && late_mail_peer::verify(&grant["worker"], None).is_ok() {
                                let observed = late::transition(&root, grant, "accepted")?;
                                if observed["state"] == "accepted" {
                                    self.verified.insert(attempt.to_owned(), now);
                                }
                            } else {
                                self.verified.remove(attempt);
                                late::transition(&root, grant, "withdrawn")?;
                            }
                        }
                    }
                }
            }
            self.retry.insert(task.check.id().to_owned(), now + BACKOFF);
            return Ok(());
        }
        let grants = late::grants(&root)?;
        if self.next_sweep.is_none_or(|at| now >= at) {
            self.next_sweep = Some(now + BACKOFF);
            proposal::maintain(
                cfg,
                inbox,
                api,
                &grants,
                &scope,
                &root,
                &mut self.publication,
            )?;
            if let Some((grant, next)) = grants
                .iter()
                .filter(|grant| grant["installation"] == cfg.text("installation_id"))
                .find_map(|grant| {
                    let state = field(grant, "state");
                    if matches!(state, "offered" | "pending confirmation")
                        && grant["expires"]
                            .as_u64()
                            .is_some_and(|expires| expires <= now_ms())
                    {
                        Some((grant, "expired"))
                    } else if matches!(state, "offered" | "pending confirmation" | "accepted")
                        && (!current(inbox, &grant["anchor"])
                            || late_mail_peer::verify(&grant["worker"], None).is_err())
                    {
                        Some((grant, "withdrawn"))
                    } else {
                        None
                    }
                })
                && let Ok(_effect) = super::lock_manager_mail_effect(&scope)
            {
                let _writer = inbox.late_writer()?;
                late::transition(&root, grant, next)?;
            }
        }
        let pending = inbox
            .late_operations()
            .as_object()
            .into_iter()
            .flat_map(|ops| ops.values())
            .find(|row| {
                matches!(
                    field(row, "state"),
                    "pending verification" | "checking approval"
                ) && !self.retry.contains_key(field(row, "id"))
            })
            .map(|row| Check::Owner(row.clone()));
        let check = pending.or_else(|| {
            let retry = &self.retry;
            let eligible = |state| {
                grants.iter().filter(move |grant| {
                    grant["installation"] == cfg.text("installation_id")
                        && grant["state"] == state
                        && !retry.contains_key(field(grant, "attempt"))
                })
            };
            eligible("pending confirmation")
                .next()
                .or_else(|| {
                    eligible("accepted")
                        .find(|grant| field(grant, "attempt") > self.last_grant.as_str())
                        .or_else(|| eligible("accepted").next())
                })
                .map(|grant| Check::Grant(grant.clone()))
        });
        if let Some(check) = check {
            if let Check::Grant(ref grant) = check {
                self.last_grant = field(grant, "attempt").to_owned();
            }
            let result = api.late_read(cfg, field(check.anchor(), "source"), false);
            let approval = &check.anchor()["approval"];
            let result = if approval.is_object() {
                let card = api.late_read(cfg, field(approval, "card"), false);
                let reply = api.late_read(cfg, field(approval, "reply"), false);
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                std::thread::spawn(move || {
                    let deadline = Instant::now() + CHECK_TIME;
                    let read = |rx: SourceRead| {
                        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
                    };
                    let evidence = (|| {
                        Ok(match (read(result)?, read(card)?, read(reply)?) {
                            (Some(parent), Some(card), Some(reply)) => {
                                Some(json!({"parent":parent,"card":card,"reply":reply}))
                            }
                            _ => None,
                        })
                    })();
                    let _ = tx.send(evidence);
                });
                rx
            } else {
                result
            };
            self.in_flight = Some(InFlight {
                check,
                result,
                deadline: now + CHECK_TIME,
            });
        }
        Ok(())
    }

    pub(super) fn pending(
        &self,
        cfg: &Config,
        scope: &Value,
        inbox: &Inbox,
        root: &Path,
        binding: &Value,
    ) -> io::Result<std::vec::IntoIter<Value>> {
        let mut notes = if configured(cfg, field(&scope["launch"], "agent")) && capable(binding) {
            late::pending(root, field(binding, "conversation_id"))?
        } else {
            Vec::new()
        };
        notes.retain(|note| {
            self.verified
                .get(field(note, "Attempt"))
                .is_some_and(|at| at.elapsed() <= CHECK_TIME)
                && exact_note(inbox.late_data(), scope, root, note).is_ok()
        });
        Ok(notes.into_iter())
    }

    fn commit_owner(
        &self,
        inbox: &mut Inbox,
        root: &Path,
        scope: &Value,
        row: &Value,
        valid: bool,
        worker: &Value,
    ) -> io::Result<()> {
        let operation = field(row, "id");
        if inbox.late_operations()[operation] != *row {
            return Ok(());
        }
        let _writer = inbox.late_writer()?;
        let args = &row["arguments"];
        let anchor = &row["anchor"];
        let attempt = field(row, "attempt");
        let mut updated = row.clone();
        let mut result = Value::Null;
        let prior = late::grant(root, attempt)?;
        let revocation = json!({"operation":row["id"],"anchor":row["anchor"]});
        let offered = args["action"] == "offer"
            && prior["anchor"] == *anchor
            && prior["worker"]["session"] == args["session"]
            && prior["worker"]["incarnation"] == args["incarnation"]
            && prior["installation"] == scope["installation_id"];
        let revoked = args["action"] == "revoke" && prior["revocation"] == revocation;
        let state = if offered || revoked {
            result = late::receipt(&prior);
            if offered {
                result["state"] = json!("offered");
            }
            "verified"
        } else if row["request"].is_object() && row["deadline"].as_u64().unwrap_or(0) <= now_ms() {
            "expired"
        } else if !valid {
            "withdrawn"
        } else if args["action"] == "offer" {
            if row["request"].is_object() && row["request"]["worker"] != *worker
                || worker["incarnation"] != args["incarnation"]
                || late_mail_peer::verify(worker, None).is_err()
            {
                "ineligible"
            } else {
                let binding = json!({"Discussion":anchor["binding"]["conversation_id"],
                    "Parent":field(&anchor["binding"],"session").rsplit('/').next(),
                    "Session":worker["session"],"Instance":worker["incarnation"],"Attempt":attempt,
                    "Agent":"agy","Project":worker["checkout"],"ParentInputHash":mail::parent_hash(field(anchor,"nonce"))});
                let grant = json!({"attempt":attempt,"worker":worker,"installation":scope["installation_id"],
                    "anchor":anchor,"binding":binding});
                match late::offer(root, &grant) {
                    Ok(grant) => {
                        result = late::receipt(&grant);
                        "verified"
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::AlreadyExists | io::ErrorKind::StorageFull
                        ) =>
                    {
                        "unavailable"
                    }
                    Err(err) => return Err(err),
                }
            }
        } else {
            if prior["worker"]["session"] != args["session"]
                || prior["binding"]["Discussion"] != anchor["binding"]["conversation_id"]
                || prior["installation"] != scope["installation_id"]
            {
                "ineligible"
            } else {
                let mut settled = late::revoke(root, &prior, &revocation)?;
                if settled["state"] == "pending confirmation" && settled != prior {
                    settled = late::revoke(root, &settled, &revocation)?;
                }
                result = late::receipt(&settled);
                "verified"
            }
        };
        updated["state"] = json!(state);
        updated["result"] = result;
        if !row["request"].is_object() || state != "verified" {
            updated["terminal_at"] = json!(now_ms());
        }
        inbox.write_late_operation(updated)
    }
}

pub(crate) fn late_note(wake: &Value) -> bool {
    late::is_attempt(field(&wake["binding"], "Attempt"))
}

pub(super) fn exact_note(data: &Value, scope: &Value, root: &Path, note: &Value) -> io::Result<()> {
    let grant = late::grant(root, field(note, "Attempt"))?;
    let manager = &data["manager"];
    let anchor = &grant["anchor"];
    let id = field(anchor, "source");
    if !capable(&manager["binding"])
        || scope["late_mail"] != CAP
        || grant["state"] != "accepted"
        || grant["installation"] != scope["installation_id"]
        || proposal::invalidated(data, anchor)
        || data["late_invalidations"][id] == anchor["revision"]
        || data["messages"][id]["revision"] != anchor["revision"]
        || data["messages"][id]["native_input_id"] != anchor["nonce"]
        || data["messages"][id]["native_binding"] != anchor["binding"]
        || data["messages"][id]["text"] != *anchor_text(anchor)
        || super::mail_wake::anchor(data, &manager["binding"], note)
            .as_ref()
            .map(|(id, _)| id.as_str())
            != Some(id)
        || late_mail_peer::verify(&grant["worker"], None).is_err()
    {
        return Err(invalid("late wake is outside its current accepted grant"));
    }
    Ok(())
}

pub(crate) fn native_intent(operation: &str, composer: &Value, wake: &Value) -> Value {
    let admission = &composer["manager_admission"];
    json!({"operation":operation,"binding":admission["binding"],"nonce":admission["nonce"],
        "external":admission["expected_external_input"],"wake":wake,
        "digest":crate::providers::codex_receipt::hash(field(composer, "text")),"effect":false})
}

impl Dispatcher {
    pub(super) fn reconcile_late(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        manager: &mut Value,
    ) -> io::Result<bool> {
        let input = &manager["input"];
        let composer = &input["composer"];
        let operation = field(input, "operation");
        let wake = &input["worker_wake"];
        let root = self.owner.mailbox_root()?;
        let binding = &manager["binding"];
        let local = field(binding, "session")
            .split_once('/')
            .map(|(_, id)| id)
            .filter(|id| runtime::valid_id(id))
            .ok_or_else(|| invalid("invalid late wake manager session"))?;
        let dir = root.join("rust-v1").join(local);
        let expected = native_intent(operation, composer, wake);
        // Query the running shim before taking its effect lock. An absent shim holds custody.
        let observed = self.owner.input_status(composer)?;
        let outcome = self
            .owner
            .semantic_receipt(operation, field(composer, "session"))
            .ok();
        let scope = self.scope(cfg);
        let _effect = match super::lock_manager_mail_effect(&scope) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
            Err(error) => return Err(error),
        };
        let _writer = match inbox.late_writer() {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(true),
            Err(error) => return Err(error),
        };
        let possible = if let Some(mut record) = read_native_intent(&dir, operation)? {
            let effect = record["effect"]
                .as_bool()
                .ok_or_else(|| invalid("invalid late wake effect marker"))?;
            record["effect"] = json!(false);
            if record != expected {
                return Err(invalid("late native operation evidence conflicts"));
            }
            effect
        } else {
            false
        };
        let turn = field(&observed, "native_turn_id");
        let accepted = possible
            && !turn.is_empty()
            && matches!(field(&observed, "state"), "running" | "completed")
            && observed["native_input_id"] == expected["nonce"]
            && observed["external_input"] == expected["external"];
        let rejected = possible
            && outcome.as_ref().is_some_and(|receipt| {
                receipt["state"] == "rejected"
                    && receipt["operation_id"] == operation
                    && receipt["session"] == binding["session"]
                    && receipt["session_instance"] == binding["session_instance"]
                    && receipt["native_session_id"] == binding["native_session_id"]
            });
        if possible && !accepted && !rejected {
            return Ok(true);
        }
        let mut receipt = json!({"session":binding["session"],"session_instance":binding["session_instance"],
            "operation_id":operation,"native_session_id":binding["native_session_id"],"agent":"codex",
            "state":if accepted {"native_accepted"} else {"rejected"}});
        if accepted {
            receipt["native_turn_id"] = json!(turn);
        }
        let pending = dir.join("semantic/pending.json");
        let fence = match runtime::read_json(&pending) {
            Ok(fence) => fence,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
            Err(error) => return Err(error),
        };
        if possible && fence != operation && !fence.is_null() {
            return Err(invalid("late wake lost its original pending fence"));
        }
        crate::providers::codex_receipt::save(
            &dir,
            operation,
            field(&expected, "digest"),
            &receipt,
        )?;
        if fence == operation {
            std::fs::remove_file(&pending)?;
            std::fs::File::open(pending.parent().unwrap())?.sync_all()?;
        }
        if accepted {
            late::admitted(
                &root,
                &wake["binding"],
                field(wake, "id"),
                &json!({
                    "operation":operation,"nonce":expected["nonce"],"turn":turn,"thread":binding["native_session_id"]
                }),
            )?;
            manager["input"]["turn_id"] = json!(turn);
        } else {
            late::reject(&root, &wake["binding"], field(wake, "id"), operation)?;
            manager["input"] = Value::Null;
        }
        inbox.set_manager_locked(manager.clone())?;
        Ok(!accepted)
    }
}

pub(crate) fn handoff_lock(scope: &Value) -> io::Result<std::fs::File> {
    let path = PathBuf::from(field(&scope["launch"]["manager"], "auth_file"));
    super::worker_input::lock_ledger(
        path.parent()
            .and_then(Path::parent)
            .ok_or_else(|| invalid("missing late mailbox ledger"))?,
    )
}

pub(crate) fn wake_intent(
    scope: &Value,
    operation: &str,
    composer: &Value,
) -> io::Result<Option<Value>> {
    if scope["late_mail"] != CAP {
        return Ok(None);
    }
    let data = super::connector_intent(scope)?;
    let input = &data["manager"]["input"];
    let wake = &input["worker_wake"];
    if !late_note(wake) {
        return Ok(None);
    }
    if input["operation"] != operation || input["composer"] != *composer {
        return Err(invalid("late mailbox native intent changed"));
    }
    Ok(Some(wake.clone()))
}

pub(crate) fn invalidation_pending(scope: &Value, root: &Path, wake: &Value) -> io::Result<bool> {
    let data = super::connector_intent(scope)?;
    let grant = late::grant(root, field(&wake["binding"], "Attempt"))?;
    let id = field(&grant["anchor"], "source");
    Ok(proposal::invalidated(&data, &grant["anchor"])
        || grant["state"] != "accepted"
        || data["late_invalidations"][id] == grant["anchor"]["revision"])
}

pub(crate) fn read_native_intent(dir: &Path, operation: &str) -> io::Result<Option<Value>> {
    match runtime::read_json(&native_path(dir, operation)) {
        Ok(saved) => Ok(Some(saved)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn native_path(dir: &Path, operation: &str) -> PathBuf {
    dir.join("semantic").join(format!(
        "late-{}.json",
        crate::providers::codex_receipt::hash(operation)
    ))
}

pub(crate) fn save_native_intent(dir: &Path, operation: &str, intent: &Value) -> io::Result<()> {
    runtime::private_dir(&dir.join("semantic"))?;
    std::fs::File::open(dir)?.sync_all()?;
    runtime::write_json(&native_path(dir, operation), intent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_command_and_fresh_source_do_not_broaden_consent() {
        let cfg = Config(json!({"owner_id":"300","dm_channel_id":"400"}));
        let session = format!("ep-01234567/{}", "a".repeat(24));
        let incarnation = "b".repeat(64);
        let args = json!({"action":"offer","session":session,"incarnation":incarnation});
        let text = command(&args).unwrap().unwrap();
        let mut source = json!({"id":"401","type":0,"channel_id":"400","author":{"id":"300"},
            "content":text,"attachments":[]});
        let revision = hash(&json!(["300", text, "400", "", "401", null, "", null])).unwrap();
        let anchor = json!({"source":"401","command":text,"revision":revision});
        assert!(exact_live_source(&cfg, &anchor, &source).unwrap());
        for (key, value) in [
            ("content", json!(format!("> {text}"))),
            ("content", json!(format!("{text} "))),
            ("content", json!(text.replace("ep-01234567", "ep-12345678"))),
            ("attachments", json!([{"filename":"proof.txt"}])),
            ("message_reference", json!({"message_id":"402"})),
            ("edited_timestamp", json!("2026-12-01T00:00:00Z")),
            ("author", json!({"id":"301"})),
            ("type", json!(19)),
        ] {
            let mut wrong = source.clone();
            wrong[key] = value;
            assert!(
                !exact_live_source(&cfg, &anchor, &wrong).unwrap(),
                "{wrong}"
            );
        }
        source["id"] = json!("403");
        assert!(exact_live_source(&cfg, &anchor, &source).is_err());
        let now = now_ms();
        let snowflake = |millis: u64| (((millis - 1_420_070_400_000) << 22) | 1).to_string();
        assert!(fresh(&snowflake(now), now));
        assert!(!fresh(&snowflake(now - 3_600_001), now));
    }
}
