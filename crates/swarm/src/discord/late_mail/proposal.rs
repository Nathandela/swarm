//! Connector-owned proposals. Only a verified reply to the recorded publication can issue.
use super::*;
use crate::discord::rest::Post;

const WINDOW: u64 = 300_000;

fn rows(inbox: &Inbox) -> impl Iterator<Item = &Value> {
    inbox
        .late_operations()
        .as_object()
        .into_iter()
        .flat_map(|r| r.values())
        .filter(|r| r["request"].is_object())
}

impl Dispatcher {
    pub(in crate::discord) fn mailbox_request(
        &self,
        cfg: &Config,
        inbox: &mut Inbox,
        args: &Value,
    ) -> io::Result<Value> {
        let state = inbox.manager();
        let binding = &state["binding"];
        let input = &state["input"];
        let composer = &input["composer"];
        let source = inbox.late_source(field(input, "source_id"));
        let action = field(args, "action");
        let op = field(args, "operation");
        let session = field(args, "session");
        let scope = self.scope(cfg);
        if !configured(cfg, field(&scope["launch"], "agent"))
            || !capable(binding)
            || args.as_object().is_none_or(|a| a.len() != 3)
            || !matches!(action, "request" | "status")
            || op.is_empty()
            || op.len() > 100
            || !args["session"].is_string()
            || (action == "status") != session.is_empty()
            || !explicit(source, &composer["origin"], &scope)
            || !input["worker_wake"].is_null()
            || !input["draft_retry"].is_null()
            || !input["activation_hold"].is_null()
            || !input["turn_id"].is_string()
            || composer["manager_admission"]["binding"] != *binding
        {
            return Err(invalid(
                "mailbox CLI requires a bound ordinary personal input",
            ));
        }
        let parent = anchor(input, source);
        let mut caps = cfg.manager_capabilities();
        caps.push(CAP);
        let mut peer = late_mail_peer::connect_with(
            self.owner.late_route()?,
            &caps,
            Instant::now() + Duration::from_secs(3),
        )?;
        cfg.check_supervisor(&peer, &caps)?;
        let runtime = self.owner.runtime_on(
            &mut peer,
            field(binding, "session"),
            field(binding, "session_instance"),
            &scope["launch"],
        )?;
        let turn = &runtime["turn"];
        if !current(inbox, &parent)
            || runtime["native_cli"] != true
            || runtime["binding"] != *binding
            || turn["state"] != "running"
            || turn["externally_steered"] == true
            || turn["native_input_id"] != parent["nonce"]
            || turn["native_turn_id"] != input["turn_id"]
            || turn["external_input"] != composer["manager_admission"]["expected_external_input"]
        {
            return Err(invalid("mailbox CLI parent turn changed"));
        }
        let key = hash(&json!([
            "mailbox-request-v1",
            scope["installation_id"],
            binding["conversation_id"],
            op
        ]))?;
        let id = format!("proposal-v1-{key}");
        let prior = &inbox.late_operations()[&id];
        if !prior.is_null() {
            if action == "request"
                && (prior["arguments"]["session"] != session
                    || prior["request"]["parent_hash"] != hash(&parent)?)
            {
                return Err(invalid(
                    "mailbox operation already belongs to another request",
                ));
            }
            return status(&self.owner.mailbox_root()?, prior);
        }
        let now = now_ms();
        if action != "request"
            || !crate::ipc::spawn::replayable(op, now)
            || !fresh(field(&parent, "source"), now)
            || rows(inbox).any(|r| {
                r["deadline"].as_u64().unwrap_or(0) > now
                    && matches!(
                        field(r, "state"),
                        "prepared" | "sending" | "awaiting owner" | "checking approval"
                    )
            })
        {
            return Err(invalid("unknown, stale or competing mailbox request"));
        }
        command(&json!({"action":"inspect","session":session}))?;
        let target = target(
            cfg,
            self.owner.late_route()?,
            session,
            Instant::now() + Duration::from_secs(2),
        )?;
        let worker = &target["worker"];
        if !worker.is_object() {
            return Err(invalid("target is not an eligible standalone worker"));
        }
        late_mail_peer::verify(worker, None)?;
        let incarnation = field(worker, "incarnation");
        let display = |text: &str| text.escape_default().to_string().replace('`', "\\x60");
        let path = display(field(worker, "checkout"));
        let name = display(field(&target, "name"));
        let deadline = now + WINDOW;
        let discussion = field(binding, "conversation_id");
        let body = format!(
            "Offer a text mailbox to `{name}` (`{session}`) in `{path}`?\nIncarnation: `{incarnation}`\nDiscussion: `{discussion}`\nRights: text notes and answers. Reply to this message with Approve before <t:{}:T>. The worker has ten minutes to accept.",
            deadline / 1000
        );
        if body.encode_utf16().count() > 1900 {
            return Err(invalid("mailbox confirmation too long"));
        }
        let request = json!({"operation":op,"parent_hash":hash(&parent)?,"turn":turn["native_turn_id"],"worker":worker,"discussion":discussion,"deadline":deadline});
        let row = json!({"id":id,"request":request,"anchor":parent,"state":"prepared","deadline":deadline,"created_at":now,
            "nonce":runtime::random_id()?,"body":body,"attempt":format!("late-v1-{key}"),
            "arguments":{"action":"offer","session":session,"incarnation":incarnation}});
        inbox.late_operation(&row, MAX_OPERATIONS)?;
        status(&self.owner.mailbox_root()?, &row)
    }
}

fn status(root: &Path, row: &Value) -> io::Result<Value> {
    let grant = late::grant(root, field(row, "attempt"))?;
    Ok(
        json!({"operation":row["request"]["operation"],"request":{"session":row["arguments"]["session"],"incarnation":row["arguments"]["incarnation"],
        "discussion":row["request"]["discussion"],"expires":row["request"]["deadline"]},"confirmation_message":row["card"],"state":row["state"],"issuance":row["result"],
        "current_attempt":if grant.is_null(){Value::Null}else{late::receipt(&grant)}}),
    )
}

fn save(inbox: &mut Inbox, row: Value) -> io::Result<()> {
    let _writer = inbox.late_writer()?;
    inbox.write_late_operation(row)
}

enum Transfer {
    Read(SourceRead),
    Post(Receiver<Post>),
    Received(Post),
}

pub(super) struct Publication {
    row: Value,
    transfer: Transfer,
    deadline: Instant,
}

impl Publication {
    // Only the connector polls and commits. A dropped POST receiver leaves its original sending claim.
    pub(super) fn poll(
        &mut self,
        cfg: &Config,
        inbox: &mut Inbox,
        api: &impl Audience,
        dispatcher: &Dispatcher,
        scope: &Value,
        root: &Path,
    ) -> io::Result<bool> {
        let row = &self.row;
        if inbox.late_operations()[field(row, "id")] != *row {
            return Ok(true);
        }
        let now = Instant::now();
        let expires = row["deadline"].as_u64().unwrap_or(0);
        match &self.transfer {
            Transfer::Read(rx) => {
                let valid = match rx.try_recv() {
                    Ok(Ok(source)) if now < self.deadline => match source
                        .as_ref()
                        .map(|s| exact_live_source(cfg, &row["anchor"], s))
                        .transpose()
                    {
                        Ok(valid) => valid.unwrap_or(false),
                        Err(_) => return Ok(true),
                    },
                    Err(TryRecvError::Empty) if now < self.deadline => return Ok(false),
                    _ => return Ok(true),
                };
                if now_ms() >= expires
                    || crate::discord::verify_manager_vm_scope(scope, Some(root)).is_err()
                {
                    return Ok(true);
                }
                let mut next = row.clone();
                if !valid || !current(inbox, &row["anchor"]) {
                    next["state"] = json!("withdrawn");
                } else {
                    let Ok(live) = dispatcher.owner.late_route().and_then(|route| {
                        target(
                            cfg,
                            route,
                            field(&row["arguments"], "session"),
                            Instant::now() + Duration::from_millis(400),
                        )
                    }) else {
                        return Ok(true);
                    };
                    next["state"] = json!(if live["worker"].is_object()
                        && live["worker"] == row["request"]["worker"]
                    {
                        "sending"
                    } else {
                        "withdrawn"
                    });
                }
                if Instant::now() >= self.deadline {
                    return Ok(true);
                }
                if now_ms() >= expires {
                    next["state"] = json!("expired");
                }
                if next["state"] != "sending" {
                    next["terminal_at"] = json!(now_ms());
                    save(inbox, next)?;
                    return Ok(true);
                }
                save(inbox, next.clone())?;
                self.transfer = Transfer::Post(api.proposal_post(
                    cfg,
                    field(&next, "nonce"),
                    field(&next, "body"),
                    expires,
                ));
                self.row = next;
                self.deadline = Instant::now() + CHECK_TIME;
                return Ok(false);
            }
            Transfer::Post(rx) => match rx.try_recv() {
                Ok(post) => self.transfer = Transfer::Received(post),
                Err(TryRecvError::Empty) if now < self.deadline => return Ok(false),
                _ => return Ok(true),
            },
            Transfer::Received(_) => {}
        }
        if let Transfer::Received(post) = &self.transfer {
            match post {
                Post::Acknowledged(receipt) if receipt["nonce"] == row["nonce"] => {
                    inbox.observe(receipt, super::super::receipt::Observation::Rest)?;
                }
                Post::RateLimited(after) if now_ms() < expires => {
                    let mut next = row.clone();
                    next["state"] = json!("prepared");
                    next["retry_at"] = json!(now_ms().saturating_add(*after));
                    save(inbox, next)?;
                }
                _ => {}
            }
        }
        Ok(true)
    }
}

pub(super) fn maintain(
    cfg: &Config,
    inbox: &mut Inbox,
    api: &impl Audience,
    grants: &[Value],
    scope: &Value,
    root: &Path,
    publication: &mut Option<Publication>,
) -> io::Result<()> {
    let now = now_ms();
    let candidate = rows(inbox)
        .find(|r| {
            let state = field(r, "state");
            let grant = grants.iter().find(|g| g["attempt"] == r["attempt"]);
            let pending = matches!(state, "prepared" | "sending" | "awaiting owner")
                || state == "checking approval" && grant.is_none();
            pending && (now >= r["deadline"].as_u64().unwrap_or(0) || !current(inbox, &r["anchor"]))
                || publication.is_none()
                    && state == "prepared"
                    && now >= r["retry_at"].as_u64().unwrap_or(0)
                || state == "verified"
                    && r["terminal_at"].is_null()
                    && grant.is_none_or(|g| {
                        matches!(
                            field(&late::receipt(g), "state"),
                            "expired" | "withdrawn" | "revoked"
                        )
                    })
        })
        .cloned();
    let Some(mut row) = candidate else {
        return Ok(());
    };
    if row["state"] == "verified" {
        row["terminal_at"] = json!(now);
        return save(inbox, row);
    }
    if row["deadline"].as_u64().unwrap_or(0) <= now || !current(inbox, &row["anchor"]) {
        row["state"] = json!(if now >= row["deadline"].as_u64().unwrap_or(0) {
            "expired"
        } else {
            "withdrawn"
        });
        row["terminal_at"] = json!(now);
        return save(inbox, row);
    }
    let id = field(&row["anchor"], "source");
    if crate::discord::verify_manager_vm_scope(scope, Some(root)).is_err() {
        return Ok(());
    }
    let result = api.late_read(cfg, id, true);
    *publication = Some(Publication {
        row,
        transfer: Transfer::Read(result),
        deadline: Instant::now() + CHECK_TIME,
    });

    Ok(())
}

fn plain(message: &Value) -> bool {
    message["guild_id"].is_null()
        && message["webhook_id"].is_null()
        && message["edited_timestamp"].is_null()
        && message["attachments"].as_array().is_some_and(Vec::is_empty)
        && (message["message_snapshots"].is_null()
            || message["message_snapshots"]
                .as_array()
                .is_some_and(Vec::is_empty))
}

fn card_valid(message: &Value, app: &str, dm: &str, body: &Value) -> bool {
    plain(message)
        && message["type"] == 0
        && message["channel_id"] == dm
        && message["content"] == *body
        && message["author"]["id"] == app
        && message["author"]["bot"] == true
        && message["message_reference"].is_null()
}

pub(in crate::discord) fn observe(
    inbox: &mut Inbox,
    message: &Value,
    app: &str,
    dm: &str,
) -> io::Result<bool> {
    let Some(mut row) = rows(inbox)
        .find(|r| r["state"] == "sending" && r["nonce"] == message["nonce"])
        .cloned()
    else {
        return Ok(false);
    };
    if !inbox.within_consent(field(message, "id")) || !card_valid(message, app, dm, &row["body"]) {
        return Ok(false);
    }
    row["card"] = message["id"].clone();
    row["state"] = json!("awaiting owner");
    save(inbox, row)?;
    Ok(true)
}

fn reply_valid(msg: &Value, owner: &str, dm: &str, card: &Value) -> bool {
    let reference = &msg["message_reference"];
    plain(msg)
        && msg["type"] == 19
        && msg["content"] == "Approve"
        && msg["channel_id"] == dm
        && msg["author"]["id"] == owner
        && msg["author"].get("bot").is_none_or(|v| v == false)
        && msg["author"].get("system").is_none_or(|v| v == false)
        && reference["message_id"] == *card
        && reference["channel_id"] == dm
        && reference["guild_id"].is_null()
        && (reference["type"].is_null() || reference["type"] == 0)
}

pub(in crate::discord) fn approve(
    inbox: &mut Inbox,
    msg: &Value,
    owner: &str,
    dm: &str,
) -> io::Result<()> {
    let id = field(msg, "id");
    let now = now_ms();
    if !inbox.within_consent(id) || !fresh(id, now) {
        return Ok(());
    }
    let Some(mut row) = rows(inbox)
        .find(|r| r["state"] == "awaiting owner" && reply_valid(msg, owner, dm, &r["card"]))
        .cloned()
    else {
        return Ok(());
    };
    if row["deadline"].as_u64().unwrap_or(0) <= now
        || !current(inbox, &row["anchor"])
        || id.parse::<u64>().ok() <= field(&row, "card").parse::<u64>().ok()
    {
        return Ok(());
    }
    row["anchor"]["approval"] =
        json!({"card":row["card"],"reply":id,"body":row["body"],"proposal":row["id"]});
    // Older verifiers must fail closed when they see this compound grant anchor.
    row["anchor"]["approval"]["parent_text"] = row["anchor"]["command"].take();
    row["state"] = json!("checking approval");
    save(inbox, row)
}

pub(super) fn evidence(cfg: &Config, scope: &Value, card: &Value, reply: &Value) -> bool {
    card["id"] == scope["card"]
        && reply["id"] == scope["reply"]
        && card_valid(
            card,
            cfg.text("application_id"),
            cfg.text("dm_channel_id"),
            &scope["body"],
        )
        && reply_valid(
            reply,
            cfg.text("owner_id"),
            cfg.text("dm_channel_id"),
            &scope["card"],
        )
}

pub(in crate::discord) fn dependent(inbox: &Inbox, id: &str) -> bool {
    rows(inbox).any(|r| r["card"] == id || r["anchor"]["approval"]["reply"] == id)
}

// Gateway updates can omit unchanged fields, including the edit timestamp.
pub(in crate::discord) fn source_changed(inbox: &Inbox, id: &str, update: &Value) -> bool {
    let source = inbox.late_source(id);
    let proposal = rows(inbox).find(|r| r["card"] == id || r["anchor"]["approval"]["reply"] == id);
    let expected = match proposal {
        Some(row) if row["card"] == id => field(row, "body"),
        Some(_) => "Approve",
        None => field(source, "text"),
    };
    update["edited_timestamp"].is_string() && update["edited_timestamp"] != source["edited_at"]
        || update.get("content").is_some_and(|text| text != expected)
        || update["attachments"]
            .as_array()
            .is_some_and(|files| !files.is_empty())
        || update["message_snapshots"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
        || update
            .get("message_reference")
            .is_some_and(|reference| match proposal {
                Some(row) if row["card"] != id => {
                    reference["message_id"] != row["card"]
                        || reference["channel_id"] != update["channel_id"]
                        || !reference["guild_id"].is_null()
                        || !reference["type"].is_null() && reference["type"] != 0
                }
                _ => !reference.is_null(),
            })
}

pub(in crate::discord) fn parent(inbox: &Inbox, id: &str) -> bool {
    rows(inbox).any(|r| r["anchor"]["source"] == id)
}

pub(super) fn invalidated(data: &Value, anchor: &Value) -> bool {
    let approval = &anchor["approval"];
    approval.is_object()
        && ["reply", "card"]
            .iter()
            .any(|key| data["late_invalidations"][field(approval, key)] == true)
}
