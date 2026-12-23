//! Durable connector inbox for one enrolled personal installation.
use super::config::{Config, invalid, snowflake};
use super::controls::slots::labeled;
use crate::{ipc::field, supervisor::runtime};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[path = "receipt_queue.rs"]
pub(in crate::discord) mod queue;
#[path = "receipt_quiet.rs"]
mod quiet_reply;
pub(crate) use quiet_reply::reply_worker_anchor;
#[path = "receipt_manager_notice.rs"]
pub(super) mod manager_notice;
#[path = "receipt_replies.rs"]
mod replies;
#[path = "receipt_reply_notice.rs"]
mod reply_notice;
#[path = "receipt_retention.rs"]
mod retention;
pub(super) use replies::{PersonalTargets, reply_original, reply_reference, valid_reply_source};
pub(super) mod presentation;
pub(super) mod views;
pub(super) use reply_notice::{UNVERIFIED_REPLY, valid_missing_worker};

const VERSION: u64 = 2;
const VOICE_VERSION: u64 = 3;
const ROUTING_VERSION: u64 = 4;
const ACTIVATION_HOLD_NOTICE: &str = "manager_activation_hold";
const MAX_RECORDS: usize = 2048;
const MAX_STORE_BYTES: usize = 1 << 20;
const RETAIN_ABOVE_BYTES: usize = MAX_STORE_BYTES / 2;
const MAX_GAP_NOTICES: usize = 32;
pub(super) const MANAGER_UNAVAILABLE: &str = "The dispatcher is unavailable right now. Your message is saved and will be answered once it is back.";
pub(super) const MANAGER_INTERRUPTED: &str = "The dispatcher stopped while handling this message and was restarted. It may not have finished. Ask it for a status update before resending.";
pub(super) const TEAM_GAP_NOTICE: &str = "I may have missed requests while disconnected. Please restate anything you still want me to do.";

pub(super) fn activation_hold_notice_body(
    guild: bool,
    effect_uncertain: bool,
    conversation: &str,
) -> String {
    match (guild, effect_uncertain) {
        (false, false) => format!("Messages queued. The starting dispatcher for `{conversation}` is paused by direct terminal input. Open that starting dispatcher in Swarm and finish your input. Don’t exit it normally or run resume-manual yet. Your message is saved."),
        (false, true) => format!("Earlier message outcome unknown. The starting dispatcher for `{conversation}` is paused by direct terminal input. Check `{conversation}` in `swarm discord status` and open the starting dispatcher in Swarm to inspect it. Don’t resend or exit it normally."),
        (true, _) => "The starting dispatcher is paused by direct terminal input. Check its window in Swarm. Your message is saved.".to_owned(),
    }
}

pub(super) struct PendingGapNotice {
    pub(super) nonce: String,
    pub(super) parent: String,
}

#[derive(Clone, Copy)]
pub(super) enum Observation {
    Gateway,
    History,
    Rest,
}

pub(super) struct Inbox {
    file: PathBuf,
    view_worker: views::Worker,
    pub(super) retention_lease: Option<std::fs::File>,
    data: Value,
    commit_failed: bool,
    #[cfg(test)]
    fail_before_rename: bool,
    #[cfg(test)]
    pub(super) fail_after_commit: bool,
    checking_publication: bool,
    pending_roster: Option<PendingRoster>,
    exited_manager_binding: Option<Value>,
    exited_manager_startup: Option<StartupExit>,
}

struct StartupExit {
    generation: u64,
    operation: String,
    session: String,
    instance: Option<String>,
}

struct PendingRoster {
    seen: std::time::Instant,
    generation: u64,
    session: String,
    instance: String,
}

pub(super) enum PublicationClaimError {
    BeforeWrite(io::Error),
    Commit(io::Error),
}

#[cfg(test)]
thread_local! {
    static BEFORE_CLAIM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn fixture_before_claim(probe: impl FnOnce() + 'static) {
    BEFORE_CLAIM.with(|slot| {
        assert!(slot.borrow_mut().replace(Box::new(probe)).is_none());
    });
}

fn source_revision(fields: Value, webhook: &Value, reply: &Value) -> io::Result<String> {
    let original = hash(&fields)?;
    if !reply.is_null() {
        hash(&json!([original, "personal_reply", reply]))
    } else if webhook.is_null() {
        Ok(original)
    } else {
        hash(&json!([original, "trusted_webhook", webhook]))
    }
}

fn certify_attachment_source(cfg: &Config, saved: &Value, fresh: &Value) -> io::Result<()> {
    use super::received_files::{LEGACY_PROMPT_HEADER, PROMPT_HEADER, prompt_files, visible};

    let route = &saved["route"];
    let guild = route["guild_id"].as_str().unwrap_or_default();
    let channel = route["channel_id"].as_str().unwrap_or_default();
    let edited = &fresh["edited_timestamp"];
    let changed = || invalid("Discord attachment source revision changed");
    let text = fresh["content"].as_str().ok_or_else(changed)?;
    let eligible = if saved["webhook_id"].is_null() {
        super::team_thread::human(cfg, fresh, saved["authority"] == "team_participant")
    } else {
        saved["authority"] == "team_participant"
            && saved["webhook_id"] == fresh["webhook_id"]
            && super::team_thread::trusted_webhook(cfg, fresh)
    };
    if fresh["id"] != route["message_id"]
        || fresh["channel_id"] != channel
        || (if guild.is_empty() {
            !fresh["guild_id"].is_null()
        } else {
            fresh["guild_id"] != guild
        })
        || fresh["author"]["id"] != saved["author"]["id"]
        || !eligible
        || !fresh["attachments"].is_array()
        || *edited != saved["edited_at"]
    {
        return Err(changed());
    }
    let visible = visible(fresh)?;
    let files = &saved["received_files"];
    let source_channel = fresh["source_channel_id"]
        .as_str()
        .filter(|_| !guild.is_empty())
        .unwrap_or(channel);
    if !visible.has_files() || !visible.matches(files) || !visible.same_cdn_scope(source_channel) {
        return Err(changed());
    }
    let body = format!("{text}{}", visible.context());
    let prompt = format!("{body}{PROMPT_HEADER}{}", prompt_files(files));
    let legacy = format!("{body}{LEGACY_PROMPT_HEADER}{files}");
    let admitted = saved["text"].as_str().ok_or_else(changed)?;
    if (admitted != prompt && admitted != legacy)
        || saved["revision"]
            != source_revision(
                json!([
                    fresh["author"]["id"],
                    admitted,
                    channel,
                    guild,
                    fresh["id"],
                    edited,
                    visible.revision()?,
                    files
                ]),
                &saved["webhook_id"],
                &saved["reply_target"],
            )?
    {
        return Err(changed());
    }
    Ok(())
}

impl Inbox {
    pub(super) fn open(dir: &Path, cfg: &Config) -> io::Result<Self> {
        let file = dir.join("rust-text-v1.json");
        let installation = cfg.text("installation_id");
        let owner = cfg.text("owner_id");
        let app = cfg.text("application_id");
        let channel = cfg.text("dm_channel_id");
        let mut identity = json!([installation, app, owner, channel, cfg.text("daemon_socket")]);
        let version = match cfg.0.get("discussion_slot").and_then(Value::as_str) {
            None if cfg.0.get("discussion_slot").is_none() => VERSION,
            Some("primary") => VERSION,
            Some(slot @ ("codex" | "claude"))
                if cfg.text("mode") == "personal" && snowflake(channel) =>
            {
                identity
                    .as_array_mut()
                    .unwrap()
                    .extend([json!("personal-command"), json!(slot)]);
                ROUTING_VERSION
            }
            _ => return Err(invalid("invalid personal discussion slot")),
        };
        let mut data = match runtime::read_json(&file) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let data =
                    json!({"version": version, "identity": identity, "messages": {}, "outbox": {}});
                runtime::write_json(&file, &data)?;
                data
            }
            Err(e) => return Err(e),
        };
        if !matches!(
            data["version"].as_u64(),
            Some(VERSION | VOICE_VERSION | ROUTING_VERSION)
        ) || data["version"].as_u64().unwrap() < version
            || data["identity"] != identity
            || !data["messages"].is_object()
            || !data["outbox"].is_object()
            || !valid_boundary(&data["consent_floor"])
            || !valid_boundary(&data["history_cursor"])
            || !valid_boundary(&data["team_history_cursor"])
            || !valid_boundary(&data["team_consent_floor"])
            || data["team_history_cursor"].is_null() != data["team_consent_floor"].is_null()
            || boundary(&data["team_consent_floor"]) > boundary(&data["team_history_cursor"])
            || data["consent_floor"].is_null() != data["history_cursor"].is_null()
            || boundary(&data["consent_floor"]) > boundary(&data["history_cursor"])
            || !replies::valid_routing(&data)
        {
            return Err(invalid(
                "Discord inbox cannot prove its schema, enrolled identity and original consent boundary",
            ));
        }
        if data["outbox"]
            .as_object()
            .unwrap()
            .iter()
            .any(|(nonce, entry)| {
                entry["proof"]["discussion_slot"] != data["identity"][6]
                    || verify_publication(nonce, entry).is_err()
            })
        {
            return Err(invalid(
                "Discord outbox publication evidence failed integrity checks",
            ));
        }
        views::validate(&data)?;
        presentation::validate(&data)?;
        let team = super::team_thread::Route::configured(cfg)?.map(|route| route.identity());
        if let Some(team) = team {
            if data["team_discussion"].is_null() && data["manager"].is_null() {
                data["team_discussion"] = team.clone();
                runtime::write_json(&file, &data)?;
            }
            if data["team_discussion"] != team {
                return Err(invalid("linked team discussion changed"));
            }
        } else if !data["team_discussion"].is_null() {
            return Err(invalid("linked team discussion is no longer configured"));
        }
        let inbox = Self {
            file,
            view_worker: views::Worker::default(),
            retention_lease: None,
            data,
            commit_failed: false,
            #[cfg(test)]
            fail_before_rename: false,
            #[cfg(test)]
            fail_after_commit: false,
            checking_publication: false,
            pending_roster: None,
            exited_manager_binding: None,
            exited_manager_startup: None,
        };
        inbox.verify_team_gap_notices()?;
        queue::verify_cancellations(&inbox)?;
        if inbox.manager()["input"].get("publication_nonces").is_some()
            || inbox.manager()["input"]["aggregated_nonce"].is_string()
        {
            inbox.turn_publications(inbox.manager())?;
        }
        Ok(inbox)
    }

    pub(super) fn ensure_healthy(&self) -> io::Result<()> {
        if self.commit_failed {
            return Err(io::Error::other(
                "Discord inbox needs reconciliation after a failed commit",
            ));
        }
        Ok(())
    }

    fn lock_writer(&self) -> io::Result<std::fs::File> {
        self.ensure_healthy()?;
        super::worker_input::lock_ledger_writer(
            self.file
                .parent()
                .ok_or_else(|| invalid("missing connector ledger directory"))?,
        )
    }

    fn save(&mut self, next: Value) -> io::Result<()> {
        if self.checking_publication {
            return Err(invalid(
                "publication source recheck cannot alter the admission",
            ));
        }
        let _writer = self.lock_writer()?;
        self.write_locked(next)
    }

    fn write_locked(&mut self, mut next: Value) -> io::Result<()> {
        self.ensure_healthy()?;
        if next["version"].as_u64() < self.data["version"].as_u64() {
            return Err(invalid("cannot downgrade a Discord inbox"));
        }
        let mut bytes = serde_json::to_vec(&next)?;
        if bytes.len() >= RETAIN_ABOVE_BYTES {
            let now = crate::ipc::spawn::now_ms();
            presentation::compact(&mut next, now);
            retention::retire_settled_publications(&mut next, now);
            bytes = serde_json::to_vec(&next)?;
        }
        if bytes.len() + views::reserve(&next["views"]) >= MAX_STORE_BYTES {
            let bytes = |key: &str| serde_json::to_vec(&next[key]).map_or(0, |raw| raw.len());
            return Err(io::Error::other(format!(
                "Discord inbox reached its storage limit (messages {} B, outbox {} B, manager {} B, decisions {} B, watches {} B, views {} B)",
                bytes("messages"),
                bytes("outbox"),
                bytes("manager"),
                bytes("decisions"),
                bytes("watches"),
                bytes("views")
            )));
        }
        bytes.push(b'\n');
        // A directory sync failure can follow a successful rename. Only a new owner may reconcile.
        self.commit_failed = true;
        if runtime::read_json(&self.file)? != self.data {
            return Err(invalid("Discord inbox changed before commit"));
        }
        runtime::write_atomic(&self.file, |file| {
            #[cfg(test)]
            if std::mem::take(&mut self.fail_before_rename) {
                return Err(io::Error::other("injected failure before receipt rename"));
            }
            file.write_all(&bytes)
        })
        .map_err(|err| {
            io::Error::other(format!("Discord inbox could not commit receipt: {err}"))
        })?;
        #[cfg(test)]
        if std::mem::take(&mut self.fail_after_commit) {
            return Err(io::Error::other("injected failure after receipt rename"));
        }
        self.data = next;
        self.commit_failed = false;
        Ok(())
    }

    pub(super) fn admit(&mut self, source: &Value) -> io::Result<Option<Value>> {
        self.ensure_healthy()?;
        let channel = self.identity()[3].to_owned();
        if source["type"] == 19 {
            let owner = self.identity()[2].to_owned();
            super::late_mail::proposal::approve(self, source, &owner, &channel)?;
            return Ok(None);
        }
        self.admit_scoped(source, ("", &channel, ""), None, None, &Value::Null)
    }

    pub(super) fn admit_guild(
        &mut self,
        cfg: &Config,
        source: &Value,
    ) -> io::Result<Option<Value>> {
        let field = |key| source[key].as_str().unwrap_or_default();
        let (guild, channel, parent) = (
            field("guild_id"),
            field("channel_id"),
            field("verified_parent_id"),
        );
        if !super::guild::enabled(cfg)
            || !snowflake(guild)
            || !snowflake(channel)
            || (!parent.is_empty() && (!snowflake(parent) || parent == channel))
        {
            return Ok(None);
        }
        let Some(address) = super::guild::address(cfg, source) else {
            return Ok(None);
        };
        self.admit_scoped(
            source,
            (guild, channel, parent),
            Some(&address),
            None,
            &Value::Null,
        )
    }

    pub(super) fn admit_team(
        &mut self,
        cfg: &Config,
        route: &super::team_thread::Route,
        source: &Value,
    ) -> io::Result<Option<Value>> {
        if !source["source_channel_id"].is_null()
            && !route.starter.as_ref().is_some_and(|(parent, _)| {
                source["id"] == route.thread && source["source_channel_id"] == *parent
            })
        {
            return Ok(None);
        }
        if !route.matches(source)
            || self.data["team_discussion"] != route.identity()
            || source["id"].as_str().is_some_and(|id| {
                !self.has_team_source(id)
                    && !(route.starter.is_some() && id == route.thread)
                    && id
                        .parse::<u64>()
                        .is_ok_and(|id| id <= boundary(&self.data["team_consent_floor"]))
            })
        {
            return Ok(None);
        }
        self.admit_scoped(
            source,
            (&route.guild, &route.thread, ""),
            None,
            Some(cfg),
            &Value::Null,
        )
    }

    pub(super) fn has_team_source(&self, id: &str) -> bool {
        self.data["messages"][id]["authority"] == "team_participant"
    }

    pub(super) fn has_guild_source(&self, guild: &str, channel: &str, id: &str) -> bool {
        let route = &self.data["messages"][id]["route"];
        route["guild_id"] == guild && route["channel_id"] == channel
    }

    fn admit_scoped(
        &mut self,
        source: &Value,
        (guild, channel, parent): (&str, &str, &str),
        address: Option<&str>,
        team: Option<&Config>,
        reply: &Value,
    ) -> io::Result<Option<Value>> {
        self.ensure_healthy()?;
        let [_, application, owner, _, supervisor] = self.identity();
        let Some(id) = source["id"].as_str().filter(|id| snowflake(id)) else {
            return Ok(None);
        };
        if !self.within_consent(id) {
            return Ok(None);
        }
        let Some(body) = source["content"]
            .as_str()
            .filter(|body| body.len() <= 16384)
        else {
            return Ok(None);
        };
        let webhook = team.is_some_and(|cfg| super::team_thread::trusted_webhook(cfg, source));
        let team = team.is_some();
        let actor = if team {
            let Some(actor) = source["author"]["id"]
                .as_str()
                .filter(|actor| snowflake(actor) && *actor != application)
            else {
                return Ok(None);
            };
            actor
        } else {
            owner
        };
        if source["channel_id"] != channel
            || source["author"]["id"] != actor
            || if guild.is_empty() {
                !source["guild_id"].is_null()
            } else {
                source["guild_id"] != guild
            }
            || !webhook
                && (!source["webhook_id"].is_null()
                    || source["author"]
                        .get("bot")
                        .is_some_and(|value| value != false)
                    || source["author"]
                        .get("system")
                        .is_some_and(|value| value != false)
                    || (source["type"] != 0
                        && !((team || reply.is_object()) && source["type"] == 19)))
            || !source["attachments"].is_array()
        {
            return Ok(None);
        }
        let edited = &source["edited_timestamp"];
        if !edited.is_null() && !edited.as_str().is_some_and(|stamp| stamp.len() <= 64) {
            return Ok(None);
        }
        let prior = &self.data["messages"][id];
        if !prior.is_null() && prior["reply_target"] != *reply
            || prior["state"] == "withdrawn"
            || (self.data["messages"][id]["state"] == "rejected"
                && self.data["messages"][id]["edited_at"] == *edited)
        {
            return Ok(None);
        }
        if queue::cancelled_revision(&self.data["messages"][id], edited)? {
            return Ok(None);
        }
        let visible = match super::received_files::visible(source) {
            Ok(visible) => visible,
            Err(err) if err.kind() == io::ErrorKind::InvalidInput => return Ok(None),
            Err(err) => return Err(err),
        };
        let forwarding = visible.revision()?;
        if visible.is_forwarded()
            && (address.is_some()
                || super::worker::target_text(body).is_some()
                || !guild.is_empty() && !team)
        {
            return Ok(None);
        }
        let context = visible.context();
        let body = format!("{body}{context}");
        if visible.is_forwarded() && body.len() > 4096 {
            return Ok(None);
        }
        let empty = !visible.has_files();
        let (body, files) = if empty {
            if body.trim().is_empty() {
                return Ok(None);
            }
            (body.to_owned(), Value::Null)
        } else {
            if address.is_some()
                || reply.is_null() && super::worker::target_text(&body).is_some()
                || !guild.is_empty() && !team
            {
                return Ok(None);
            }
            let place = self
                .file
                .parent()
                .ok_or_else(|| invalid("missing attachment custody directory"))?;
            let source_channel = source["source_channel_id"]
                .as_str()
                .filter(|_| team)
                .unwrap_or(channel);
            let old = &self.data["messages"][id];
            let saved = &old["received_files"];
            let legacy_header = super::received_files::LEGACY_PROMPT_HEADER;
            let legacy = saved.is_array() && old["text"] == format!("{body}{legacy_header}{saved}");
            let header = if legacy {
                legacy_header
            } else {
                super::received_files::PROMPT_HEADER
            };
            let Some(budget) = 4096_usize.checked_sub(body.len() + header.len()) else {
                return Ok(None);
            };
            let display = |files: &Value| {
                if legacy {
                    files.clone()
                } else {
                    super::received_files::prompt_files(files)
                }
            };
            let existing_revision = matches!(old["state"].as_str(), Some("accepted" | "sending"))
                || !old.is_null() && old["edited_at"] == *edited;
            let captured = if existing_revision {
                if !saved.is_array()
                    || old["text"] != format!("{body}{header}{}", display(saved))
                    || !visible.matches(saved)
                    || !visible.same_cdn_scope(source_channel)
                {
                    return Ok(None);
                }
                super::received_files::verify_receipt(&place.canonicalize()?, saved)?;
                saved.clone()
            } else {
                if self.retention_lease.is_some() && !self.checking_publication && guild.is_empty()
                {
                    // A held bundle must not block a different admission with free capacity.
                    let _ = super::received_files::retirement::collect(
                        self,
                        place,
                        crate::ipc::spawn::now_ms(),
                    );
                }
                match super::received_files::capture(place, source, source_channel, budget) {
                    Ok(files) => json!(files),
                    Err(err) if err.kind() == io::ErrorKind::InvalidInput => return Ok(None),
                    Err(err) => return Err(err),
                }
            };
            let body = format!("{body}{header}{}", display(&captured));
            if body.len() > 4096 {
                return Ok(None);
            }
            (body, captured)
        };
        let revision = source_revision(
            json!([actor, body, channel, guild, id, edited, forwarding, files]),
            &source["webhook_id"],
            reply,
        )?;
        let operation = self.admission_operation(id)?;
        let mut receipt = json!({
            "operation_id": operation, "revision": revision, "text": body,
            "route": {"guild_id": guild, "channel_id": channel, "message_id": id},
            "author": {"id": actor}, "authority": if team {"team_participant"} else {"owner_direct"},
            "supervisor_socket": supervisor, "state": "prepared", "edited_at": edited
        });
        if webhook {
            receipt["webhook_id"] = source["webhook_id"].clone();
        }
        if !reply.is_null() {
            receipt["reply_target"] = reply.clone();
        }
        if !files.is_null() {
            receipt["received_files"] = files;
        }
        if let Some(address) = address {
            let verified = source["audience_verified_at_ms"].as_u64().ok_or_else(|| {
                invalid("guild worker source lacks its scoped permission observation")
            })?;
            receipt["addressed_text"] = json!(address);
            receipt["audience_verified_at_ms"] = json!(verified);
            if source["audience_roles"].is_array() {
                receipt["audience_roles"] = source["audience_roles"].clone();
            }
        }
        if !parent.is_empty() {
            receipt["route"]["parent_id"] = json!(parent);
        }
        if !guild.is_empty() && !team {
            receipt["guild_audience_digest"] =
                json!(super::guild::audience_digest(application, &receipt)?);
        }
        let old = &self.data["messages"][id];
        if old["state"] == "cancelled" {
            receipt["last_cancelled"] =
                json!({"revision":old["revision"],"edited_at":old["edited_at"]});
        } else if !old["last_cancelled"].is_null() {
            receipt["last_cancelled"] = old["last_cancelled"].clone();
        }
        if !old["replayed_from"].is_null() && old["revision"] == receipt["revision"] {
            receipt["replayed_from"] = old["replayed_from"].clone();
        }
        if old["state"] == "withdrawn" || old == &receipt {
            return Ok((old == &receipt).then(|| old.clone()));
        }
        if !guild.is_empty() && !team && old["state"] == "prepared" {
            let mut comparable = receipt.clone();
            comparable["audience_verified_at_ms"] = old["audience_verified_at_ms"].clone();
            comparable["guild_audience_digest"] = old["guild_audience_digest"].clone();
            if old["audience_roles"].is_null() {
                comparable
                    .as_object_mut()
                    .unwrap()
                    .shift_remove("audience_roles");
            } else {
                comparable["audience_roles"] = old["audience_roles"].clone();
            }
            if &comparable == old {
                let mut next = self.data.clone();
                next["messages"][id] = receipt.clone();
                self.save(next)?;
                return Ok(Some(receipt));
            }
        }
        if !old["worker_operation"].is_null() && old["revision"] != receipt["revision"] {
            self.withdraw(id)?;
            return Ok(None);
        }
        if matches!(old["state"].as_str(), Some("sending" | "accepted"))
            && old["revision"] == receipt["revision"]
            && old["route"] == receipt["route"]
        {
            return Ok(Some(old.clone()));
        }
        if !old.is_null()
            && (old["edited_at"] == *edited
                || edited.is_null()
                || !matches!(
                    old["state"].as_str(),
                    Some("prepared" | "rejected" | "cancelled")
                ))
        {
            return Err(invalid(
                "Discord admission conflicts with the persisted source",
            ));
        }
        if old.is_null() && self.data["messages"].as_object().unwrap().len() >= MAX_RECORDS {
            return Err(io::Error::other(
                "Discord inbox reached its admission limit",
            ));
        }
        let mut next = self.data.clone();
        if next["reply_routes"][id]["state"] == "locating" {
            next["reply_routes"]
                .as_object_mut()
                .unwrap()
                .shift_remove(id);
        }
        next["messages"][id] = receipt.clone();
        self.save(next)?;
        Ok(Some(receipt))
    }

    pub(super) fn admit_voice(
        &mut self,
        scope: &Value,
        origin: Value,
        text: &str,
    ) -> io::Result<Value> {
        self.ensure_healthy()?;
        super::call_origin::validate(scope, &origin, text)?;
        let [installation, app, owner, channel, supervisor] = self.identity();
        if scope["installation_id"] != installation
            || scope["application_id"] != app
            || scope["owner_id"] != owner
            || if let Some(guild) = scope["guild_id"].as_str().filter(|id| snowflake(id)) {
                !channel.is_empty()
                    || self.data["team_discussion"]["guild_id"] != guild
                    || self.data["team_discussion"]["thread_id"] != scope["channel_id"]
            } else {
                scope["channel_id"] != channel
            }
            || scope["supervisor_socket"] != supervisor
            || self.cursor().is_none()
        {
            return Err(invalid(
                "voice admission is outside the repaired discussion",
            ));
        }
        let id = origin["request_id"].as_str().unwrap();
        let old = &self.data["messages"][id];
        if !old.is_null() {
            if old["voice_origin"] != origin || old["state"] != "withdrawn" && old["text"] != text {
                return Err(invalid("voice admission conflicts with the original turn"));
            }
            return Ok(old.clone());
        }
        if self.data["messages"].as_object().unwrap().len() >= MAX_RECORDS {
            return Err(invalid("Discord inbox reached its admission limit"));
        }
        let receipt = json!({
            "operation_id":id, "revision":origin["revision"], "text":text,
            "route":{"guild_id":scope["guild_id"].as_str().unwrap_or_default(),"channel_id":scope["channel_id"]},
            "author":{"id":origin["actor_id"]}, "authority":origin["kind"], "supervisor_socket":supervisor,
            "state":"prepared", "voice_origin":origin,
        });
        let mut next = self.data.clone();
        if next["version"] == VERSION {
            next["version"] = json!(VOICE_VERSION);
        }
        next["messages"][id] = receipt.clone();
        self.save(next)?;
        Ok(receipt)
    }

    pub(super) fn abort_voice(&mut self, id: &str) -> io::Result<()> {
        if !super::call_origin::key(id)
            || self.data["manager"]["input"]["source_id"] != id
            || self.data["messages"][id]["state"] != "sending"
        {
            return Err(invalid("no matching voice cutover to withdraw"));
        }
        let mut next = self.data.clone();
        next["messages"][id]
            .as_object_mut()
            .unwrap()
            .shift_remove("text");
        next["messages"][id]["state"] = json!("withdrawn");
        next["manager"]["input"] = Value::Null;
        self.save(next)
    }

    pub(super) fn begin_draft_retry(&mut self, expected: &Value) -> io::Result<Value> {
        use crate::providers::codex_receipt;

        let input = &expected["input"];
        if self.manager() != expected
            || input["draft_retry"] != "prepared"
            || !input["turn_id"].is_null()
            || !input["composer"].is_object()
            || !input["operation"].is_string()
        {
            return Err(invalid("dispatcher retry is no longer prepared"));
        }
        let _writer = if presentation::answer_id(field(input, "source_id")) {
            self.late_writer()?
        } else {
            self.lock_writer()?
        };
        if runtime::read_json(&self.file)? != self.data {
            return Err(invalid("dispatcher retry changed before commit"));
        }
        let mut manager = expected.clone();
        if !codex_receipt::timely(crate::ipc::field(input, "operation")) {
            manager["input"]["operation"] = json!(codex_receipt::operation()?);
        }
        manager["input"]["draft_retry"] = json!("executing");
        let mut next = self.data.clone();
        next["manager"] = manager.clone();
        self.write_locked(next)?;
        Ok(manager)
    }

    /// Return the current input, which never reached the model, to the queue it came from.
    pub(super) fn requeue_refused(&mut self) -> io::Result<()> {
        let mut next = self.data.clone();
        let input = next["manager"]["input"].take();
        if input["worker_wake"].is_object() {
            if let Some(wakes) = next["manager"]["worker_wakes"].as_object_mut() {
                wakes.shift_remove(field(&input["worker_wake"], "key"));
            }
            return self.save(next);
        }
        let row = &mut next["messages"][field(&input, "source_id")];
        if row["state"] != "sending"
            || row["native_input_id"] != input["composer"]["manager_admission"]["nonce"]
        {
            return Err(invalid("refused input no longer matches its message"));
        }
        row["state"] = json!("prepared");
        if let Some(fields) = row.as_object_mut() {
            fields.shift_remove("native_input_id");
            fields.shift_remove("native_binding");
        }
        if input["successor_note"].is_string() {
            next["manager"]["successor_note"] = input["successor_note"].clone();
        }
        self.save(next)
    }

    pub(super) fn withdraw_draft_retry(&mut self, id: &str) -> io::Result<()> {
        let input = &self.data["manager"]["input"];
        if input["draft_retry"] != "prepared"
            || input["source_id"] != id
            || !input["turn_id"].is_null()
            || !input["worker_wake"].is_null()
        {
            return Err(invalid("no matching prepared dispatcher retry to withdraw"));
        }
        let mut next = self.data.clone();
        if let Some(source) = next["messages"][id].as_object_mut() {
            source.shift_remove("text");
            source.shift_remove("addressed_text");
            source.insert("state".into(), json!("withdrawn"));
        }
        next["manager"]["input"] = Value::Null;
        self.save(next)
    }

    pub(super) fn read_active_attachment(
        &self,
        cfg: &Config,
        input: &Value,
        id: &str,
        digest: &str,
        offset: u64,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<Value> {
        self.ensure_healthy()?;
        let source_id = input["source_id"]
            .as_str()
            .filter(|id| snowflake(id))
            .ok_or_else(|| invalid("no original Discord attachment source"))?;
        let source = &self.data["messages"][source_id];
        let composer = &input["composer"];
        if input != &self.data["manager"]["input"]
            || !input["worker_wake"].is_null()
            || source["state"] != "accepted"
            || !input["turn_id"].is_string()
            || source["native_turn_id"] != input["turn_id"]
            || source["native_input_id"] != composer["manager_admission"]["nonce"]
            || source["revision"] != composer["origin"]["revision"]
        {
            return Err(invalid(
                "attachment grant does not match the active admitted turn",
            ));
        }
        let fresh = current(source_id)
            .map_err(|_| invalid("Discord attachment source could not be verified"))?
            .ok_or_else(|| invalid("Discord attachment source is no longer visible"))?;
        if source["reply_target"].is_object() {
            if !self.current_personal(source, &fresh, current)? {
                return Err(invalid("Discord reply attachment source changed"));
            }
        } else {
            certify_attachment_source(cfg, source, &fresh)?;
        }
        let place = self
            .file
            .parent()
            .ok_or_else(|| invalid("missing attachment custody directory"))?
            .canonicalize()?;
        super::received_files::read_granted(&place, &source["received_files"], id, digest, offset)
    }

    pub(super) fn accepted_voice(&self, id: &str, origin: &Value) -> bool {
        let row = &self.data["messages"][id];
        super::call_origin::key(id) && row["state"] == "accepted" && row["voice_origin"] == *origin
    }

    pub(super) fn prepared_voice(&self) -> Option<Value> {
        self.data["messages"]
            .as_object()
            .unwrap()
            .values()
            .find(|row| row["state"] == "prepared" && row["voice_origin"].is_object())
            .cloned()
    }

    pub(super) fn reject_manager_input(
        &mut self,
        id: &str,
        revision: &Value,
        reason: &str,
    ) -> io::Result<()> {
        let source = &self.data["messages"][id];
        if source["state"] != "prepared" || source["revision"] != *revision {
            return Err(invalid("manager input changed before refusal"));
        }
        let mut next = self.data.clone();
        next["messages"][id]["state"] = json!("rejected");
        next["messages"][id]["error"] = json!(reason);
        self.save(next)
    }

    pub(super) fn withdraw(&mut self, id: &str) -> io::Result<()> {
        if !self.data["messages"][id].is_null()
            && !matches!(
                self.data["messages"][id]["state"].as_str(),
                Some("withdrawn" | "cancelled")
            )
        {
            let mut next = self.data.clone();
            let record = &mut next["messages"][id];
            let candidate = (record["state"] == "prepared"
                && record["received_files"].is_array()
                && record["route"]["guild_id"] == "")
                .then(|| record.clone());
            if let Some(fields) = record.as_object_mut() {
                fields.shift_remove("text");
                fields.shift_remove("addressed_text");
            }
            record["state"] = json!("withdrawn");
            self.save(next)?;
            if let Some(old) = candidate {
                self.retire_attachments(id, &old)?;
            }
        }
        Ok(())
    }

    // The terminal receipt must survive a full ledger or an unverifiable file inventory.
    fn retire_attachments(&mut self, id: &str, old: &Value) -> io::Result<()> {
        if let Ok(_writer) = self.late_writer()
            && let Some(place) = self.file.parent()
            && let Ok(terminal) = super::received_files::retirement::certify(place, self, id, old)
        {
            let mut next = self.data.clone();
            next["messages"][id] = terminal;
            if serde_json::to_vec(&next)?.len() < MAX_STORE_BYTES {
                self.write_locked(next)?;
            }
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, message: &Value, via: Observation) -> io::Result<bool> {
        if self.observe_view(message)? {
            return Ok(true);
        }
        if message["nonce"].is_string() && self.late_operations().is_object() {
            let [_, app, _, dm, _] = self.identity();
            let (app, dm) = (app.to_owned(), dm.to_owned());
            if super::late_mail::proposal::observe(self, message, &app, &dm)? {
                return Ok(true);
            }
        }
        let [_, app, _, channel, _] = self.identity();
        let Some(nonce) = message["nonce"].as_str() else {
            return Ok(false);
        };
        let Some(id) = message["id"].as_str().filter(|id| snowflake(id)) else {
            return Ok(false);
        };
        let entry = &self.data["outbox"][nonce];
        let proof = &entry["proof"];
        let audience = if manager_notice::about_turn(proof) {
            if !self.permission_notice_target(proof) {
                return Ok(false);
            }
            &self.data["team_discussion"]
        } else {
            &proof["audience"]
        };
        if !self.within_consent(id)
            || entry.is_null()
            || entry["state"] != "sending" && entry["state"] != "uncertain"
            || message["author"]["id"] != app
            || message["author"]["bot"] != true
            || if audience.is_null() {
                message["channel_id"] != channel || !message["guild_id"].is_null()
            } else {
                audience != &self.data["team_discussion"]
                    || message["channel_id"] != audience["thread_id"]
                    || !message["guild_id"].is_null() && message["guild_id"] != audience["guild_id"]
            }
            || !message["webhook_id"].is_null()
            || message["content"] != entry["body"]
            || proof["control"].is_object()
                && (!views::matches(message, &presentation::payload(entry)?)
                    || message.get("application_id").is_some_and(|id| id != app))
            || !matches_attachments(&entry["proof"]["file_source"], &message["attachments"])
        {
            return Ok(false);
        }
        let mut next = self.data.clone();
        next["outbox"][nonce]["state"] = json!("sent");
        next["outbox"][nonce]["message_id"] = json!(id);
        let evidence = match via {
            Observation::Gateway => "gateway_seen",
            Observation::History => "history_seen",
            Observation::Rest => "rest_acknowledged",
        };
        next["outbox"][nonce][evidence] = json!(true);
        replies::record_delivery(&mut next, nonce, message)?;
        presentation::observed(&mut next, nonce, id)?;
        self.save(next)?;
        Ok(true)
    }

    fn identity(&self) -> [&str; 5] {
        std::array::from_fn(|n| self.data["identity"][n].as_str().unwrap())
    }

    pub(super) fn cursor(&self) -> Option<&str> {
        self.data["history_cursor"].as_str()
    }

    pub(super) fn within_consent(&self, id: &str) -> bool {
        self.data["consent_floor"].is_string()
            && id
                .parse::<u64>()
                .is_ok_and(|id| id > boundary(&self.data["consent_floor"]))
    }

    pub(super) fn checkpoint(&mut self, id: &str) -> io::Result<()> {
        if !id.is_empty() && !snowflake(id) {
            return Err(invalid("invalid personal history checkpoint"));
        }
        let id_value = json!(id);
        if self.cursor().is_none() || boundary(&id_value) > boundary(&self.data["history_cursor"]) {
            let mut next = self.data.clone();
            if self.cursor().is_none() {
                next["consent_floor"] = id_value.clone();
            }
            next["history_cursor"] = id_value;
            self.save(next)?;
        }
        Ok(())
    }

    pub(super) fn thread_creation(&self) -> Option<&Value> {
        self.data["thread_creation"]
            .is_object()
            .then(|| &self.data["thread_creation"])
    }

    pub(super) fn reserve_thread(&mut self, plan: Value) -> io::Result<()> {
        if self.thread_creation().is_some() {
            return Err(invalid(
                "connector already has its thread creation boundary",
            ));
        }
        let mut next = self.data.clone();
        next["thread_creation"] = plan;
        next["thread_create_fallback"] = Value::Null;
        next["thread_create_attempts"] = json!(1);
        self.save(next)
    }

    pub(super) fn thread_uses_fallback(&self, default_name: &str) -> io::Result<bool> {
        match &self.data["thread_create_fallback"] {
            Value::Null => Ok(false),
            Value::String(name) if name == default_name => Ok(true),
            _ => Err(invalid("invalid persisted thread creation fallback")),
        }
    }

    pub(super) fn choose_thread_fallback(&mut self, plan: &Value, name: &str) -> io::Result<()> {
        if self.thread_creation() != Some(plan)
            || !self.data["thread_create_fallback"].is_null()
            || !self.data["thread_create_retry_at"].is_null()
        {
            return Err(invalid("thread creation has no unconsumed name fallback"));
        }
        let mut next = self.data.clone();
        next["thread_create_fallback"] = json!(name);
        self.save(next)
    }

    pub(super) fn thread_creation_linked(&self, cfg: &Config) -> bool {
        self.thread_creation().is_some_and(|plan| {
            super::team_thread::linked_values(cfg).any(|route| {
                route["guild_id"] == plan["guild_id"]
                    && route["thread_id"] == plan["message_id"]
                    && route["starter_channel_id"] == plan["parent_id"]
                    && route["starter_revision"] == plan["revision"]
            })
        })
    }

    pub(super) fn finish_thread_creation(&mut self, cfg: &Config) -> io::Result<()> {
        if !self.thread_creation_linked(cfg) {
            return Err(invalid(
                "thread create remains unresolved for its original opener",
            ));
        }
        let mut next = self.data.clone();
        for key in [
            "thread_creation",
            "thread_create_attempts",
            "thread_create_fallback",
            "thread_create_retry_at",
            "thread_create_retry_allowed",
        ] {
            next[key] = Value::Null;
        }
        self.save(next)
    }

    pub(super) fn thread_throttle_due(&self, now: u64) -> bool {
        self.thread_creation().is_some()
            && self.data["thread_create_retry_at"]
                .as_u64()
                .is_some_and(|due| due <= now)
    }

    pub(super) fn thread_retry_due(&self, now: u64) -> bool {
        self.thread_throttle_due(now)
            && self.data["thread_create_retry_allowed"] != false
            && self.data["thread_create_attempts"]
                .as_u64()
                .is_some_and(|attempts| (1..3).contains(&attempts))
    }

    pub(super) fn start_thread_retry(&mut self, now: u64) -> io::Result<()> {
        if !self.thread_retry_due(now) {
            return Err(invalid("thread creation retry has no definitive refusal"));
        }
        let mut next = self.data.clone();
        next["thread_create_attempts"] =
            json!(self.data["thread_create_attempts"].as_u64().unwrap() + 1);
        next["thread_create_retry_at"] = Value::Null;
        next["thread_create_retry_allowed"] = Value::Null;
        self.save(next)
    }

    pub(super) fn retire_throttled_thread(&mut self, plan: &Value, now: u64) -> io::Result<()> {
        if self.thread_creation() != Some(plan) || !self.thread_throttle_due(now) {
            return Err(invalid(
                "cannot retire a thread creation with an unresolved effect",
            ));
        }
        let mut next = self.data.clone();
        next["thread_creation"] = Value::Null;
        next["thread_create_fallback"] = Value::Null;
        next["thread_create_attempts"] = Value::Null;
        next["thread_create_retry_at"] = Value::Null;
        next["thread_create_retry_allowed"] = Value::Null;
        self.save(next)
    }

    pub(super) fn record_thread_throttle(
        &mut self,
        at: u64,
        retry_allowed: bool,
    ) -> io::Result<()> {
        let mut next = self.data.clone();
        next["thread_create_retry_at"] = json!(at);
        next["thread_create_retry_allowed"] = json!(retry_allowed);
        self.save(next)
    }

    pub(super) fn thread_retry_at(&mut self, at: Option<u64>) -> io::Result<()> {
        let mut next = self.data.clone();
        next["thread_create_retry_at"] = json!(at);
        self.save(next)
    }

    pub(super) fn team_gap_epoch(&self) -> u64 {
        self.data["team_gap_epoch"].as_u64().unwrap_or_default()
    }

    pub(super) fn team_gap_pending(&self) -> bool {
        self.team_gap_epoch()
            > self.data["team_repaired_gap_epoch"]
                .as_u64()
                .unwrap_or_default()
    }

    fn team_gap_nonce(&self, epoch: u64, parent: &str) -> io::Result<String> {
        let [installation, app, _, _, _] = self.identity();
        Ok(hash(&json!([
            "team_gap_notice",
            installation,
            app,
            self.data["team_discussion"],
            parent,
            epoch
        ]))?[..24]
            .to_owned())
    }

    fn verify_team_gap_notices(&self) -> io::Result<()> {
        let valid = |value: &Value| value.is_null() || value.as_u64().is_some();
        let notices = &self.data["team_gap_notices"];
        if !valid(&self.data["team_gap_epoch"])
            || !valid(&self.data["team_repaired_gap_epoch"])
            || self.data["team_repaired_gap_epoch"]
                .as_u64()
                .unwrap_or_default()
                > self.team_gap_epoch()
            || !notices.is_null() && !notices.is_object()
        {
            return Err(invalid("invalid linked discussion gap state"));
        }
        let Some(notices) = notices.as_object() else {
            return Ok(());
        };
        if notices.len() > MAX_GAP_NOTICES || self.data["team_discussion"].is_null() {
            return Err(invalid("invalid linked discussion gap custody"));
        }
        let mut epochs = std::collections::BTreeSet::new();
        for (nonce, row) in notices {
            let epoch = row["epoch"].as_u64().unwrap_or_default();
            let parent = row["parent"].as_str().unwrap_or_default();
            let valid_state = match row["state"].as_str() {
                Some("prepared") => {
                    valid(&row["retry_at"])
                        && row["message_id"].is_null()
                        && row["evidence"].is_null()
                }
                Some("sending") => {
                    row["retry_at"].is_null()
                        && row["message_id"].is_null()
                        && row["evidence"].is_null()
                }
                Some("sent") => {
                    row["retry_at"].is_null()
                        && row["message_id"].as_str().is_some_and(snowflake)
                        && matches!(
                            row["evidence"].as_str(),
                            Some("rest_acknowledged" | "gateway_seen" | "history_seen")
                        )
                }
                _ => false,
            };
            if epoch == 0
                || epoch > self.team_gap_epoch()
                || !epochs.insert(epoch)
                || !snowflake(parent)
                || self.data["team_discussion"]["thread_id"] == parent
                || *nonce != self.team_gap_nonce(epoch, parent)?
                || !valid_state
            {
                return Err(invalid("invalid linked discussion gap receipt"));
            }
        }
        Ok(())
    }

    pub(super) fn stage_team_gap(&mut self, parent: &str) -> io::Result<()> {
        if !self.team_gap_pending() || self.team_cursor().is_none() {
            return Ok(());
        }
        if !snowflake(parent)
            || self.data["team_discussion"].is_null()
            || self.data["team_discussion"]["thread_id"] == parent
        {
            return Err(invalid("invalid linked discussion gap audience"));
        }
        let epoch = self.team_gap_epoch();
        let mut next = self.data.clone();
        if next["team_gap_notices"].is_null() {
            next["team_gap_notices"] = json!({});
        }
        let notices = next["team_gap_notices"].as_object_mut().unwrap();
        if notices.values().any(|row| row["epoch"] == epoch) {
            return Ok(());
        }
        if notices.len() >= MAX_GAP_NOTICES {
            let settled = notices
                .iter()
                .filter(|(_, row)| row["state"] == "sent")
                .min_by_key(|(_, row)| row["epoch"].as_u64())
                .map(|(nonce, _)| nonce.clone())
                .ok_or_else(|| {
                    invalid("unconfirmed discussion gap notices reached their capacity")
                })?;
            notices.shift_remove(&settled);
        }
        notices.insert(
            self.team_gap_nonce(epoch, parent)?,
            json!({"epoch":epoch,"parent":parent,"state":"prepared"}),
        );
        self.save(next)
    }

    pub(super) fn pending_team_gap(&self, now: u64) -> Option<PendingGapNotice> {
        let (nonce, row) = self.data["team_gap_notices"]
            .as_object()?
            .iter()
            .filter(|(_, row)| {
                row["state"] == "prepared" && row["retry_at"].as_u64().unwrap_or_default() <= now
            })
            .min_by_key(|(_, row)| row["epoch"].as_u64())?;
        Some(PendingGapNotice {
            nonce: nonce.clone(),
            parent: row["parent"].as_str()?.to_owned(),
        })
    }

    pub(super) fn team_gap_attempt(
        &mut self,
        nonce: &str,
        retry_at: Option<u64>,
    ) -> io::Result<()> {
        let current = &self.data["team_gap_notices"][nonce]["state"];
        let (expected, next_state) = if retry_at.is_some() {
            ("sending", "prepared")
        } else {
            ("prepared", "sending")
        };
        if current != expected {
            return Err(invalid("invalid linked discussion gap attempt"));
        }
        let mut next = self.data.clone();
        next["team_gap_notices"][nonce]["state"] = json!(next_state);
        next["team_gap_notices"][nonce]["retry_at"] = json!(retry_at);
        self.save(next)
    }

    pub(super) fn team_gap_message_parent(&self, message: &Value) -> Option<&str> {
        let [_, app, _, _, _] = self.identity();
        let row = &self.data["team_gap_notices"][message["nonce"].as_str()?];
        let team = &self.data["team_discussion"];
        (row["state"] == "sending"
            && message["id"].as_str().is_some_and(snowflake)
            && boundary(&message["id"]) > boundary(&self.data["team_consent_floor"])
            && message["channel_id"] == team["thread_id"]
            && (message["guild_id"].is_null() || message["guild_id"] == team["guild_id"])
            && message["author"]["id"] == app
            && message["author"]["bot"] == true
            && message["author"]["system"] != true
            && message["webhook_id"].is_null()
            && message["type"] == 0
            && message["content"] == TEAM_GAP_NOTICE
            && message["attachments"].as_array().is_some_and(Vec::is_empty))
        .then(|| row["parent"].as_str())
        .flatten()
    }

    pub(super) fn observe_team_gap(
        &mut self,
        message: &Value,
        parent: &str,
        via: Observation,
    ) -> io::Result<()> {
        let evidence = match via {
            Observation::Rest => "rest_acknowledged",
            Observation::Gateway => "gateway_seen",
            Observation::History => "history_seen",
        };
        if self.team_gap_message_parent(message) == Some(parent) {
            let nonce = message["nonce"].as_str().unwrap();
            let mut next = self.data.clone();
            let row = &mut next["team_gap_notices"][nonce];
            row["state"] = json!("sent");
            row["message_id"] = message["id"].clone();
            row["evidence"] = json!(evidence);
            self.save(next)?;
        }
        Ok(())
    }

    pub(super) fn mark_team_gap(&mut self) -> io::Result<()> {
        let epoch = self
            .team_gap_epoch()
            .checked_add(1)
            .ok_or_else(|| invalid("guild gap epoch exhausted"))?;
        let mut next = self.data.clone();
        next["team_gap_epoch"] = json!(epoch);
        self.save(next)
    }

    pub(super) fn team_cursor(&self) -> Option<&str> {
        self.data["team_history_cursor"].as_str()
    }

    pub(super) fn checkpoint_team(&mut self, id: &str) -> io::Result<()> {
        self.save_team_checkpoint(id, false)
    }

    pub(super) fn complete_team_repair(&mut self, id: &str) -> io::Result<()> {
        self.save_team_checkpoint(id, self.team_gap_pending())
    }

    fn save_team_checkpoint(&mut self, id: &str, complete_gap: bool) -> io::Result<()> {
        if !id.is_empty() && !snowflake(id) || self.data["team_discussion"].is_null() {
            return Err(invalid("invalid linked team checkpoint"));
        }
        let advanced = self.team_cursor().is_none()
            || boundary(&json!(id)) > boundary(&self.data["team_history_cursor"]);
        if advanced || complete_gap {
            let mut next = self.data.clone();
            if self.team_cursor().is_none() {
                next["team_consent_floor"] = json!(id);
            }
            if advanced {
                next["team_history_cursor"] = json!(id);
            }
            if complete_gap {
                next["team_repaired_gap_epoch"] = json!(self.team_gap_epoch());
            }
            self.save(next)?;
        }
        Ok(())
    }

    pub(super) fn pending_team(&self) -> std::collections::BTreeSet<u64> {
        self.pending_ids()
            .into_iter()
            .filter(|id| self.has_team_source(&id.to_string()))
            .collect()
    }

    pub(super) fn pending_ids(&self) -> Vec<u64> {
        self.data["messages"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, row)| row["state"] == "prepared")
            .filter_map(|(id, _)| id.parse().ok())
            .collect()
    }

    pub(super) fn pending_count(&self) -> usize {
        let (prepared, sending) = self.pending_counts();
        prepared + sending
    }

    pub(super) fn pending_counts(&self) -> (usize, usize) {
        self.data["messages"].as_object().unwrap().values().fold(
            (0, 0),
            |(prepared, sending), row| match row["state"].as_str() {
                Some("prepared") => (prepared + 1, sending),
                Some("sending") => (prepared, sending + 1),
                _ => (prepared, sending),
            },
        )
    }
}

pub(super) fn valid_boundary(value: &Value) -> bool {
    value.is_null()
        || value
            .as_str()
            .is_some_and(|id| id.is_empty() || snowflake(id))
}

pub(super) fn boundary(value: &Value) -> u64 {
    value
        .as_str()
        .and_then(|id| id.parse().ok())
        .unwrap_or_default()
}

fn matches_attachments(source: &Value, attachments: &Value) -> bool {
    if source.is_null() {
        return attachments.is_null() || attachments.as_array().is_some_and(Vec::is_empty);
    }
    let (Some(files), Some(attachments)) = (source["files"].as_array(), attachments.as_array())
    else {
        return false;
    };
    files.len() == attachments.len()
        && files.iter().all(|file| {
            attachments
                .iter()
                .filter(|attachment| {
                    attachment["filename"] == file["name"]
                        && attachment["size"] == file["size"]
                        && attachment["id"].as_str().is_some_and(snowflake)
                })
                .count()
                == 1
        })
}

pub(super) fn publication_nonce(proof: &Value) -> io::Result<String> {
    Ok(hash(&json!([
        proof["binding"],
        proof["turn_id"],
        proof["output_id"]
    ]))?[..24]
        .to_owned())
}

pub(super) fn publication_args(args: &Value) -> bool {
    args.as_object().is_some_and(|object| {
        object.keys().all(|key| {
            matches!(
                key.as_str(),
                "output_id"
                    | "sequence"
                    | "text"
                    | "final"
                    | "file_ids"
                    | "recipient_id"
                    | "recipient_message_id"
                    | "presentation"
            )
        })
    }) && args["output_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control))
        && args["sequence"].as_u64().is_some_and(|n| n > 0)
        && args["final"].is_boolean()
        && args.get("presentation").is_none_or(|p| {
            presentation::valid(p)
                && args.get("recipient_id").is_none()
                && args.get("file_ids").is_none()
                && (p["kind"] != "watch" || args["final"] == true)
        })
        && args["text"].as_str().is_some_and(|body| {
            (!body.trim().is_empty() || args.get("file_ids").is_some())
                && publication_body(args).encode_utf16().count() <= 1900
        })
        && args
            .get("recipient_id")
            .is_none_or(|id| id.as_str().is_some_and(snowflake))
        && args.get("recipient_message_id").is_none_or(|id| {
            args.get("recipient_id").is_some() && id.as_str().is_some_and(snowflake)
        })
        && args.get("file_ids").is_none_or(|files| {
            files
                .as_array()
                .is_some_and(|ids| !ids.is_empty() && ids.len() <= 10)
        })
}

fn publication_body(args: &Value) -> String {
    let body = field(args, "text");
    let Some(recipient) = args["recipient_id"].as_str() else {
        return body.to_owned();
    };
    let space = if body.is_empty() { "" } else { " " };
    format!("<@{recipient}>{space}{body}")
}

pub(super) fn verify_publication(nonce: &str, entry: &Value) -> io::Result<()> {
    let proof = &entry["proof"];
    if proof["kind"] == "unverified_reply" {
        return reply_notice::verify_notice(nonce, entry);
    }
    if proof["kind"] == ACTIVATION_HOLD_NOTICE {
        return verify_activation_hold_notice(nonce, entry);
    }
    if proof["kind"] == manager_notice::KIND {
        return manager_notice::verify(nonce, entry);
    }
    let args = &proof["arguments"];
    let native = &proof["call_receipt"];
    let host = super::provenance::coordinates(&proof["binding"], &proof["host_meta"])?;
    let mut canonical = args.clone();
    canonical.sort_all_objects();
    let staged_files = &proof["file_source"];
    let valid_files = if staged_files.is_null() {
        args.get("file_ids").is_none()
    } else {
        let manifest = staged_files["files"].as_array();
        let ids = args["file_ids"].as_array();
        matches!((manifest, ids), (Some(manifest), Some(ids))
            if !manifest.is_empty() && manifest.len() <= 10 && manifest.len()==ids.len()
                && manifest.iter().zip(ids).all(|(file,id)| file["id"] == *id && id.as_str().is_some_and(|id|
                    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))))
            && staged_files["id"].as_str().is_some_and(|id| !id.is_empty())
            && staged_files["binding"].is_object()
    };
    if entry["proof_digest"] != hash(proof)?
        || publication_nonce(proof)? != nonce
        || entry["body"] != labeled(&proof["discussion_slot"], presentation::body(proof))?
        || !proof["discussion_slot"].is_null()
            && (proof["binding"]["provider"] != proof["discussion_slot"]
                || !proof["audience"].is_null())
        || !presentation::verify_entry(entry)
        || !valid_files
        || !publication_args(args)
        || (!args["recipient_id"].is_null()
            && ["guild_id", "thread_id"]
                .iter()
                .any(|key| !proof["audience"][*key].as_str().is_some_and(snowflake)))
        || args["output_id"] != proof["output_id"]
        || args["text"] != proof["body"]
        || proof["arguments_hash"] != hash(&canonical)?
        || !proof["source_id"].as_str().is_some_and(|id| {
            snowflake(id) || super::call_origin::key(id) || presentation::answer_id(id)
        })
        || native["main"] != true
        || native["native_turn_id"] != proof["turn_id"]
        || native["native_call_id"] != proof["native_call_id"]
        || native["native_call_id"] != host.call
        || host
            .turn
            .is_some_and(|turn| native["native_turn_id"] != turn)
        || !native["native_input_id"]
            .as_str()
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(invalid(
            "publication differs from its authenticated native tool receipt",
        ));
    }
    Ok(())
}

fn activation_hold_notice_nonce(proof: &Value) -> io::Result<String> {
    Ok(hash(&json!([
        ACTIVATION_HOLD_NOTICE,
        proof["installation_id"],
        proof["conversation_id"],
        proof["source_id"],
        proof["revision"],
        proof["activation_id"],
        proof["generation"],
        proof["session"],
        proof["session_instance"],
        proof["guild"],
        proof["body"],
    ]))?[..24]
        .to_owned())
}

fn verify_activation_hold_notice(nonce: &str, entry: &Value) -> io::Result<()> {
    let proof = &entry["proof"];
    let state = field(entry, "state");
    let observed = ["gateway_seen", "history_seen", "rest_acknowledged"]
        .into_iter()
        .any(|kind| entry[kind] == true);
    let valid_state = match state {
        "prepared" => {
            entry["message_id"].is_null()
                && !observed
                && (entry["retry_at"].is_null() || entry["retry_at"].is_u64())
        }
        "sending" | "uncertain" => {
            entry["message_id"].is_null() && !observed && entry["retry_at"].is_null()
        }
        "sent" => snowflake(field(entry, "message_id")) && observed && entry["retry_at"].is_null(),
        _ => false,
    };
    let authority = field(proof, "authority");
    let effect_uncertain = proof["effect_uncertain"].as_bool().unwrap_or(false);
    let guild = proof["guild"].as_bool().unwrap_or(false);
    if proof
        .as_object()
        .is_none_or(|fields| fields.len() != 15 + usize::from(proof["discussion_slot"].is_string()))
        || proof["kind"] != ACTIVATION_HOLD_NOTICE
        || !valid_state
        || proof["installation_id"].as_str().is_none_or(str::is_empty)
        || proof["conversation_id"].as_str().is_none_or(str::is_empty)
        || !snowflake(field(proof, "source_id"))
        || proof["revision"].as_str().is_none_or(str::is_empty)
        || proof["activation_id"].as_str().is_none_or(str::is_empty)
        || proof["generation"]
            .as_u64()
            .is_none_or(|generation| generation == 0)
        || !field(proof, "session").contains('/')
        || field(proof, "session_instance").is_empty()
        || !matches!(authority, "owner_direct" | "team_participant")
        || !snowflake(field(proof, "channel_id"))
        || !(proof["audience"].is_null() || proof["audience"].is_object())
        || proof["effect_uncertain"].as_bool().is_none()
        || proof["guild"].as_bool().is_none()
        || proof["body"]
            != activation_hold_notice_body(guild, effect_uncertain, field(proof, "conversation_id"))
        || entry["body"] != labeled(&proof["discussion_slot"], field(proof, "body").to_owned())?
        || entry["proof_digest"] != hash(proof)?
        || activation_hold_notice_nonce(proof)? != nonce
    {
        return Err(invalid(
            "activation hold notice differs from its exact source and child",
        ));
    }
    Ok(())
}

pub(super) fn hash(value: &Value) -> io::Result<String> {
    // Go's encoding/json escapes HTML-sensitive characters before hashing.
    let text = serde_json::to_string(value)?
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    Ok(format!("{:x}", Sha256::digest(text.as_bytes())))
}

impl Inbox {
    pub(super) fn late_source(&self, id: &str) -> &Value {
        &self.data["messages"][id]
    }

    pub(super) fn late_operations(&self) -> &Value {
        &self.data["late_operations"]
    }

    pub(super) fn late_invalidated(&self, id: &str, revision: &Value) -> bool {
        revision.is_string() && self.data["late_invalidations"][id] == *revision
    }

    pub(super) fn late_writer(&self) -> io::Result<std::fs::File> {
        self.ensure_healthy()?;
        let file = super::worker_input::lock_ledger(
            self.file
                .parent()
                .ok_or_else(|| invalid("missing ledger directory"))?,
        )?;
        if runtime::read_json(&self.file)? != self.data {
            return Err(invalid("late mailbox ledger changed"));
        }
        Ok(file)
    }

    pub(super) fn late_operation(&mut self, row: &Value, max: usize) -> io::Result<()> {
        let _writer = self.late_writer()?;
        let mut next = self.data.clone();
        if next["late_operations"].is_null() {
            next["late_operations"] = json!({});
        }
        let rows = next["late_operations"]
            .as_object_mut()
            .ok_or_else(|| invalid("damaged late operations"))?;
        let now = crate::ipc::spawn::now_ms();
        let mut retired = Vec::new();
        rows.retain(|_, row| {
            let keep = row["terminal_at"].as_u64().is_none_or(|at| {
                now.saturating_sub(at) < crate::supervisor::mail_store::late::RETENTION
            });
            if !keep && let Some(id) = row["card"].as_str() {
                retired.push(id.to_owned());
            }
            keep
        });
        if rows.len() >= max {
            return Err(invalid("late mailbox operation capacity reached"));
        }
        rows.insert(field(row, "id").to_owned(), row.clone());
        for id in retired {
            replies::remember(&mut next, &id, json!("reserved"));
        }
        self.write_locked(next)
    }

    pub(super) fn write_late_operation(&mut self, row: Value) -> io::Result<()> {
        let mut next = self.data.clone();
        let id = field(&row, "id").to_owned();
        next["late_operations"][id] = row;
        self.write_locked(next)
    }

    pub(super) fn late_data(&self) -> &Value {
        &self.data
    }

    pub(super) fn late_source_known(&self, id: &str) -> bool {
        let source = self.late_source(id);
        super::late_mail::proposal::dependent(self, id)
            || super::late_mail::proposal::parent(self, id)
            || source["native_binding"]["late_mail"] == crate::supervisor::late_mail_peer::CAP
                && ["mailbox offer ", "mailbox revoke "]
                    .into_iter()
                    .any(|verb| field(source, "text").starts_with(verb))
                && matches!(field(source, "state"), "accepted" | "sending")
    }

    pub(super) fn invalidate_late(&mut self, id: &str) -> io::Result<()> {
        let revision = if super::late_mail::proposal::dependent(self, id) {
            &Value::Bool(true)
        } else {
            &self.late_source(id)["revision"]
        };
        if revision.is_null() || self.data["late_invalidations"][id] == *revision {
            return Ok(());
        }
        let _writer = self.late_writer()?;
        let mut next = self.data.clone();
        if next["late_invalidations"].is_null() {
            next["late_invalidations"] = json!({});
        }
        next["late_invalidations"][id] = revision.clone();
        for entry in next["outbox"]
            .as_object_mut()
            .into_iter()
            .flat_map(|outbox| outbox.values_mut())
        {
            let proof = &entry["proof"];
            if entry["state"] == "prepared"
                && (proof["source_id"] == id || proof["message_id"] == id)
                && proof["revision"] == *revision
            {
                entry["state"] = json!("withdrawn");
            }
        }
        self.write_locked(next)
    }

    pub(super) fn matches_owner_admission(
        &self,
        source: &str,
        revision: &Value,
        state: &str,
    ) -> bool {
        let current = &self.data["messages"][source];
        current["state"] == state
            && current["revision"] == *revision
            && !self.late_invalidated(source, revision)
    }

    pub(super) fn worker_mail_anchor(
        &self,
        binding: &Value,
        note: &Value,
    ) -> Option<(String, Value)> {
        super::mail_wake::anchor(&self.data, binding, note)
    }

    pub(super) fn manager(&self) -> &Value {
        &self.data["manager"]
    }

    pub(super) fn manager_exit_held(&self) -> bool {
        self.manager_startup_exit_held()
            || self
                .exited_manager_binding
                .as_ref()
                .is_some_and(|binding| self.manager()["binding"] == *binding)
    }

    fn current_startup_exit(&self) -> Option<&StartupExit> {
        let manager = self.manager();
        self.exited_manager_startup.as_ref().filter(|exit| {
            manager["binding"].is_null()
                && manager["input"].is_null()
                && manager["generation"] == exit.generation
                && manager["launch_operation"] == exit.operation
                && manager["session"] == exit.session
        })
    }

    pub(super) fn pending_startup_matches(&self, instance: &str) -> bool {
        let manager = self.manager();
        let session = &manager["pending_manager_session"];
        let pending_instance = &manager["pending_manager_instance"];
        session.is_null() && pending_instance.is_null()
            || session == &manager["session"] && pending_instance == instance
    }

    pub(super) fn manager_startup_exit_held(&self) -> bool {
        self.current_startup_exit()
            .and_then(|exit| exit.instance.as_deref())
            .is_some_and(|instance| self.pending_startup_matches(instance))
    }

    pub(super) fn recheck_exited_manager_startup(&mut self, instance: Option<&str>) -> bool {
        let Some(exit) = self.current_startup_exit() else {
            return false;
        };
        if exit.instance.as_deref() != instance
            && let Some(exit) = self.exited_manager_startup.as_mut()
        {
            // A conflicting incarnation cannot requalify this launch.
            exit.instance = None;
        }
        true
    }

    pub(super) fn hold_exited_manager_startup(&mut self, instance: String) {
        let manager = self.manager();
        if let (Some(generation), Some(operation), Some(session)) = (
            manager["generation"].as_u64(),
            manager["launch_operation"].as_str(),
            manager["session"].as_str(),
        ) {
            eprintln!("discord: native manager exited during startup. Queued messages are saved.");
            self.exited_manager_startup = Some(StartupExit {
                generation,
                operation: operation.into(),
                session: session.into(),
                instance: Some(instance),
            });
            self.pending_roster = None;
        }
    }

    pub(super) fn hold_exited_manager(&mut self) {
        if !self.manager_exit_held() {
            eprintln!(
                "discord: bound native manager exited; admissions await owner reconciliation"
            );
            self.exited_manager_binding = Some(self.manager()["binding"].clone());
        }
    }

    pub(super) fn clear_exited_manager_hold(&mut self) {
        self.exited_manager_binding = None;
        self.exited_manager_startup = None;
    }

    pub(super) fn note_pending_roster(&mut self, generation: u64, session: &str, instance: &str) {
        self.pending_roster = Some(PendingRoster {
            seen: std::time::Instant::now(),
            generation,
            session: session.to_owned(),
            instance: instance.to_owned(),
        });
    }

    pub(super) fn pending_manager_instance(&self) -> Option<&str> {
        let roster = self.pending_roster.as_ref()?;
        let manager = self.manager();
        (roster.seen.elapsed() <= std::time::Duration::from_millis(500)
            && manager["binding"].is_null()
            && manager["generation"] == roster.generation
            && manager["session"] == roster.session
            && manager["pending_manager_session"] == roster.session
            && manager["pending_manager_instance"] == roster.instance)
            .then_some(roster.instance.as_str())
    }

    pub(super) fn set_manager(&mut self, state: Value) -> io::Result<()> {
        let mut next = self.data.clone();
        next["manager"] = state;
        self.save(next)
    }

    pub(super) fn set_manager_locked(&mut self, state: Value) -> io::Result<()> {
        let mut next = self.data.clone();
        next["manager"] = state;
        self.write_locked(next)
    }

    fn next_source(&self, worker: bool) -> Option<Value> {
        self.data["messages"]
            .as_object()?
            .iter()
            .filter(|(_, row)| row["state"] == "prepared")
            .filter_map(|(id, row)| {
                if presentation::answer_id(id) && !worker {
                    field(&row["decision_origin"], "id")
                        .parse::<u64>()
                        .ok()
                        .map(|n| (n, row))
                } else {
                    id.parse::<u64>().ok().map(|n| (n, row))
                }
            })
            .filter(|(_, row)| {
                if row["authority"] == "team_participant"
                    || row["reply_target"].is_object()
                    || self.data["identity"][6].is_string()
                {
                    return !worker;
                }
                super::worker::target_text(super::worker::source_text(row)).is_some() == worker
            })
            .min_by_key(|(id, _)| *id)
            .map(|(_, row)| row.clone())
    }

    pub(super) fn next_prepared(&self) -> Option<Value> {
        self.next_source(false)
    }

    pub(super) fn next_worker(&self) -> Option<Value> {
        self.next_source(true)
    }

    pub(super) fn has_worker_work(&self) -> bool {
        self.next_worker().is_some() || self.unsettled_worker(None).is_some()
    }

    pub(super) fn worker_source(&self, operation: &str) -> &Value {
        let id = self.data["worker_inputs"][operation]["source_id"]
            .as_str()
            .unwrap_or_default();
        &self.data["messages"][id]
    }

    pub(super) fn worker_status(&self) -> Value {
        let delivered = &self.data["worker_delivery"];
        let states: Vec<_> = self.data["worker_inputs"].as_object().into_iter().flatten().map(|(key,request)| {
            let outcome = &delivered[key];
            json!({"operation_id":key,"source_id":request["source_id"],"session_id":request["composer"]["session"],
                "state":outcome["state"].as_str().unwrap_or("unconfirmed")})
        }).collect();
        json!(states)
    }

    pub(super) fn worker_excluded(&self, target: &str) -> bool {
        self.data["worker_excluded"][target] == true
    }

    pub(super) fn set_worker_excluded(&mut self, target: &str, excluded: bool) -> io::Result<()> {
        if !super::worker::target_id(target) {
            return Err(invalid("worker exclusion requires a stable session ID"));
        }
        let mut next = self.data.clone();
        if excluded {
            next["worker_excluded"][target] = json!(true);
        } else if let Some(rows) = next["worker_excluded"].as_object_mut() {
            rows.shift_remove(target);
        }
        self.save(next)
    }

    pub(super) fn cutover_worker(
        &mut self,
        operation: &str,
        source: &str,
        provider: &str,
        composer: &Value,
    ) -> io::Result<()> {
        let row = &self.data["messages"][source];
        let origin = &composer["origin"];
        let target = composer["session"].as_str().unwrap_or_default();
        if row["state"] != "prepared"
            || !row["native_binding"].is_null()
            || !self.data["worker_inputs"][operation].is_null()
            || self.worker_excluded(target)
            || origin["revision"] != row["revision"]
            || origin["request_id"] != row["operation_id"]
            || origin["actor_id"] != row["author"]["id"]
            || origin["message_id"] != source
            || origin["channel_id"] != row["route"]["channel_id"]
            || origin["guild_id"].as_str().unwrap_or_default()
                != row["route"]["guild_id"].as_str().unwrap_or_default()
            || super::worker::target_text(super::worker::source_text(row))
                .is_none_or(|(id, text)| id != target || composer["text"] != text)
        {
            return Err(invalid(
                "worker input differs from the current Discord source and target",
            ));
        }
        let mut next = self.data.clone();
        next["messages"][source]["worker_operation"] = json!(operation);
        next["messages"][source]["state"] = json!("sending");
        next["worker_inputs"][operation] =
            json!({"source_id":source,"provider":provider,"composer":composer});
        self.save(next)
    }

    pub(super) fn unsettled_worker(&self, after: Option<&str>) -> Option<(String, String, Value)> {
        let rows = self.data["worker_inputs"].as_object()?;
        let entries = || {
            rows.iter()
                .filter(|(op, _)| self.data["worker_delivery"][*op].is_null())
        };
        let (op, entry) = entries()
            .filter(|(op, _)| after.is_none_or(|after| op.as_str() > after))
            .min_by_key(|(op, _)| op.as_str())
            .or_else(|| entries().min_by_key(|(op, _)| op.as_str()))?;
        Some((
            op.clone(),
            entry["provider"].as_str()?.to_owned(),
            entry["composer"].clone(),
        ))
    }

    pub(super) fn settle_worker(&mut self, operation: &str, receipt: &Value) -> io::Result<()> {
        let source = self.data["worker_inputs"][operation]["source_id"]
            .as_str()
            .ok_or_else(|| invalid("worker receipt has no source"))?;
        let mut next = self.data.clone();
        next["worker_delivery"][operation] = json!({"state":receipt["state"],
            "native_session_id":receipt["native_session_id"],"native_turn_id":receipt["native_turn_id"]});
        if next["messages"][source]["worker_operation"] == operation
            && next["messages"][source]["state"] == "sending"
        {
            next["messages"][source]["state"] = json!(if receipt["state"] == "rejected" {
                "withdrawn"
            } else {
                "accepted"
            });
        }
        self.save(next)
    }

    pub(super) fn pending_publications(&self) -> Vec<String> {
        self.data["outbox"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, entry)| {
                entry["state"] == "prepared"
                    && !matches!(
                        field(&entry["proof"], "kind"),
                        "unverified_reply" | ACTIVATION_HOLD_NOTICE | manager_notice::KIND
                    )
            })
            .map(|(nonce, _)| nonce.clone())
            .collect()
    }

    pub(super) fn publication(&self, nonce: &str) -> Value {
        self.data["outbox"][nonce].clone()
    }

    pub(super) fn turn_publications(&self, manager: &Value) -> io::Result<Vec<String>> {
        self.ordered_publications(manager, &manager["input"], false)
    }

    /// Called only after the supervisor confirms retirement of this exact manager.
    pub(super) fn withdraw_retired_publications(
        &mut self,
        manager: &Value,
    ) -> io::Result<Vec<String>> {
        let retirement = &manager["retirement"];
        if manager != self.manager()
            || !manager["input"].is_null()
            || retirement["request"]["replacement"]
                != crate::supervisor::manager::EXITED_REPLACEMENT
        {
            return Err(invalid(
                "publication withdrawal requires the exited dispatcher",
            ));
        }
        let order = self.ordered_publications(manager, &retirement["exhausted_input"], true)?;
        let mut next = None;
        for nonce in &order {
            match field(&self.data["outbox"][nonce], "state") {
                "sent" | "withdrawn" | "aggregated" => {}
                "prepared" => {
                    let entry = &mut next.get_or_insert_with(|| self.data.clone())["outbox"][nonce];
                    entry["state"] = json!("withdrawn");
                    entry["retry_at"] = Value::Null;
                }
                _ => return Err(invalid("retired dispatcher awaits publication readback")),
            }
        }
        if let Some(next) = next {
            self.save(next)?;
        }
        Ok(order)
    }

    fn ordered_publications(
        &self,
        manager: &Value,
        input: &Value,
        retired: bool,
    ) -> io::Result<Vec<String>> {
        self.ensure_healthy()?;
        let invalid_order = || invalid("Discord publication order does not match its bound turn");
        let aggregate = input.get("aggregated_nonce");
        if aggregate.is_some()
            && (input.get("final_nonce").is_some() || input.get("publication_nonces").is_some())
        {
            return Err(invalid_order());
        }
        let final_nonce = match input.get("final_nonce").or(aggregate) {
            Some(Value::String(nonce)) => Some(nonce.as_str()),
            Some(_) => return Err(invalid_order()),
            None => None,
        };
        let order: Vec<String> = match input.get("publication_nonces") {
            Some(Value::Array(list)) if !list.is_empty() => list
                .iter()
                .map(|nonce| nonce.as_str().map(str::to_owned).ok_or_else(invalid_order))
                .collect::<io::Result<_>>()?,
            Some(_) => return Err(invalid_order()),
            None => final_nonce.into_iter().map(str::to_owned).collect(),
        };
        let exact = |proof: &Value| {
            input["turn_id"].is_string()
                && input["composer"]["manager_admission"]["binding"] == manager["binding"]
                && proof["binding"] == manager["binding"]
                && proof["turn_id"] == input["turn_id"]
                && proof["source_id"] == input["source_id"]
                && proof["call_receipt"]["native_input_id"]
                    == input["composer"]["manager_admission"]["nonce"]
        };
        let worker = super::mail_wake::link(&input["worker_wake"]);
        let mut prior_sequence = 0;
        let mut seen_final = None;
        let mut awaiting = false;
        for nonce in &order {
            let entry = &self.data["outbox"][nonce];
            let proof = &entry["proof"];
            let args = &proof["arguments"];
            let sequence = args["sequence"].as_u64().ok_or_else(invalid_order)?;
            let state = entry["state"].as_str().ok_or_else(invalid_order)?;
            let observed = ["gateway_seen", "history_seen", "rest_acknowledged"]
                .iter()
                .any(|kind| entry[*kind] == true);
            let local = state == "aggregated";
            if local != aggregate.is_some()
                || local
                    && (!presentation::watches::settled_locally(&self.data, entry)
                        || entry["settlement"]["wake_key"] != input["worker_wake"]["key"]
                        || entry["settlement"]["note_digest"]
                            != input["worker_wake"]["note_digest"]
                        || proof["control"]["worker"]["binding"] != input["worker_wake"]["binding"]
                        || verify_publication(nonce, entry).is_err())
            {
                return Err(invalid_order());
            }
            let stale = state == "withdrawn"
                && args["presentation"]["kind"] == "decision"
                && matches!(
                    field(&self.data["decisions"][nonce], "state"),
                    "superseded" | "expired" | "invalidated"
                );
            let unsent = local || stale || state == "prepared" || retired && state == "withdrawn";
            if !exact(proof)
                || proof["voice_worker"] != worker
                || proof["audience"] != self.data["team_discussion"]
                || !unsent && !matches!(state, "sending" | "uncertain" | "sent")
                || awaiting && !unsent
                || unsent && (observed || !entry["message_id"].is_null())
                || (state == "sent")
                    != (observed && entry["message_id"].as_str().is_some_and(snowflake))
                || sequence <= prior_sequence
                || seen_final.is_some()
            {
                return Err(invalid_order());
            }
            prior_sequence = sequence;
            awaiting |= state != "sent" && !stale;
            if args["final"] == true {
                seen_final = Some(nonce.as_str());
            }
        }
        if seen_final != final_nonce
            || self.data["outbox"]
                .as_object()
                .unwrap()
                .iter()
                .any(|(nonce, entry)| exact(&entry["proof"]) && !order.contains(nonce))
        {
            return Err(invalid_order());
        }
        Ok(order)
    }

    pub(super) fn prepare_publication(
        &mut self,
        nonce: &str,
        mut proof: Value,
        manager: Value,
    ) -> io::Result<()> {
        self.ensure_healthy()?;
        self.bind_slot(&mut proof);
        let entry_new = json!({
            "proof":proof, "proof_digest":hash(&proof)?,
            "body":labeled(&proof["discussion_slot"], presentation::body(&proof))?, "state":"prepared"
        });
        verify_publication(nonce, &entry_new)?;
        if self.data["outbox"]
            .as_object()
            .unwrap()
            .iter()
            .any(|(id, prior)| {
                id != nonce
                    && prior["proof"]["native_call_id"] == proof["native_call_id"]
                    && prior["proof"]["binding"]["native_session_id"]
                        == proof["binding"]["native_session_id"]
            })
        {
            return Err(invalid(
                "native manager publication call already belongs to another effect",
            ));
        }
        let entry = &self.data["outbox"][nonce];
        if !entry.is_null() {
            let original = &entry["proof"];
            if [
                "binding",
                "turn_id",
                "source_id",
                "arguments",
                "voice_worker",
                "audience",
                "file_source",
            ]
            .iter()
            .all(|key| original[*key] == proof[*key])
                && original["call_receipt"]["native_input_id"]
                    == proof["call_receipt"]["native_input_id"]
            {
                return Ok(());
            }
            return Err(invalid(
                "publication key conflicts with the original native publication",
            ));
        }
        if self.data["outbox"].as_object().unwrap().len() >= MAX_RECORDS {
            return Err(invalid("publication ledger reached its capacity"));
        }
        let mut next = self.data.clone();
        next["outbox"][nonce] = entry_new;
        next["manager"] = manager;
        if proof["arguments"]["presentation"]["kind"] == "watch" {
            next["version"] = json!(ROUTING_VERSION);
            if !proof["control"].is_null() {
                let mut candidate = next.clone();
                if presentation::stage(&mut candidate, nonce).is_ok()
                    && serde_json::to_vec(&candidate)?.len() + views::reserve(&candidate["views"])
                        < MAX_STORE_BYTES
                {
                    next = candidate;
                } else {
                    // The local plan never committed. Preserve the authenticated ordinary delivery gate.
                    let entry = &mut next["outbox"][nonce];
                    entry["proof"]
                        .as_object_mut()
                        .unwrap()
                        .shift_remove("control");
                    entry["proof"]["watch_fallback"] = json!(true);
                    entry["proof_digest"] = json!(hash(&entry["proof"])?);
                    entry["body"] = json!(labeled(
                        &entry["proof"]["discussion_slot"],
                        presentation::body(&entry["proof"])
                    )?);
                    verify_publication(nonce, entry)?;
                }
            }
        } else {
            presentation::stage(&mut next, nonce)?;
        }
        if proof["control"].is_object() {
            let _writer = self.late_writer()?;
            self.write_locked(next)
        } else {
            self.save(next)
        }
    }

    fn check_source_without_writing(
        &mut self,
        check: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        self.checking_publication = true;
        let result = check(self);
        self.checking_publication = false;
        result
    }

    fn bind_slot(&self, proof: &mut Value) {
        if let Some(agent) = self.data["identity"][6].as_str() {
            proof["discussion_slot"] = json!(agent);
        }
    }

    pub(super) fn stage_activation_notice(
        &mut self,
        mut manager: Value,
        source_id: &str,
        session: &str,
        instance: &str,
    ) -> io::Result<Option<String>> {
        let source = &self.data["messages"][source_id];
        if !snowflake(source_id)
            || !matches!(
                source["state"].as_str(),
                Some("prepared" | "sending" | "accepted")
            )
            || !manager["activation_hold"].is_object()
        {
            if let Some(hold) = manager["activation_hold"].as_object_mut() {
                hold.remove("notice_nonce");
            }
            let mut next = self.data.clone();
            next["manager"] = manager;
            if next != self.data {
                self.save(next)?;
            }
            return Ok(None);
        }
        let [installation, _, _, _, _] = self.identity();
        let conversation = field(&manager["launch"]["manager"], "conversation_id");
        let activation_id = field(&manager, "launch_operation");
        let generation = manager["generation"].as_u64().unwrap_or_default();
        let authority = field(source, "authority");
        let guild = !field(&source["route"], "guild_id").is_empty()
            || authority == "team_participant"
            || !self.data["team_discussion"].is_null();
        let effect_uncertain = !guild && manager["activation_hold"]["effect_uncertain"] == true;
        if !matches!(authority, "owner_direct" | "team_participant") {
            let mut next = self.data.clone();
            next["manager"] = manager;
            self.save(next)?;
            return Ok(None);
        }
        let body = activation_hold_notice_body(guild, effect_uncertain, conversation);
        let channel_id = field(&source["route"], "channel_id");
        let mut proof = json!({
            "kind":ACTIVATION_HOLD_NOTICE,"installation_id":installation,
            "conversation_id":conversation,"source_id":source_id,"revision":source["revision"],
            "activation_id":activation_id,"generation":generation,
            "session":session,"session_instance":instance,"authority":authority,"channel_id":channel_id,
            "audience":self.data["team_discussion"],"guild":guild,"effect_uncertain":effect_uncertain,"body":body,
        });
        self.bind_slot(&mut proof);
        let body = labeled(&proof["discussion_slot"], body)?;
        let nonce = activation_hold_notice_nonce(&proof)?;
        let entry =
            json!({"proof":proof,"proof_digest":hash(&proof)?,"state":"prepared","body":body});
        verify_publication(&nonce, &entry)?;
        let mut next = self.data.clone();
        let saved = &next["outbox"][&nonce];
        if !saved.is_null() {
            if saved["proof"] != proof {
                return Err(invalid(
                    "activation notice conflicts with its original source",
                ));
            }
            verify_publication(&nonce, saved)?;
        } else {
            if next["outbox"].as_object().unwrap().len() >= MAX_RECORDS {
                return Err(invalid("publication ledger reached its capacity"));
            }
            next["outbox"][&nonce] = entry;
        }
        manager["activation_hold"]["notice_nonce"] = json!(nonce);
        next["manager"] = manager;
        if next != self.data {
            self.save(next)?;
        }
        Ok(Some(nonce))
    }

    pub(super) fn claim_publication(
        &mut self,
        nonce: &str,
        manager: &Value,
        expected: &Value,
        check_source: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> Result<(), PublicationClaimError> {
        use PublicationClaimError::BeforeWrite;
        #[cfg(test)]
        BEFORE_CLAIM.with(|slot| {
            if let Some(probe) = slot.borrow_mut().take() {
                probe();
            }
        });
        let writer = self.lock_writer().map_err(BeforeWrite)?;
        let disk = runtime::read_json(&self.file).map_err(BeforeWrite)?;
        let entry = &disk["outbox"][nonce];
        // The lock can be held by another effect. Refuse a stale selected turn or outbox snapshot.
        if disk != self.data
            || disk["manager"] != *manager
            || *entry != *expected
            || entry["state"] != "prepared"
        {
            return Err(BeforeWrite(invalid(
                "queued publication changed before the send claim",
            )));
        }
        verify_publication(nonce, entry).map_err(BeforeWrite)?;
        drop(writer);
        self.check_source_without_writing(check_source)
            .map_err(BeforeWrite)?;

        // A competing writer makes the live checks stale. Retry them without waiting here.
        let _writer = self.late_writer().map_err(BeforeWrite)?;
        let mut next = disk;
        next["outbox"][nonce]["state"] = json!("sending");
        next["outbox"][nonce]["retry_at"] = Value::Null;
        self.write_locked(next)
            .map_err(PublicationClaimError::Commit)
    }

    pub(super) fn publication_state(
        &mut self,
        nonce: &str,
        state: &str,
        retry_at: Option<u64>,
    ) -> io::Result<()> {
        let old = &self.data["outbox"][nonce]["state"];
        if !(old == "prepared" && state == "sending"
            || old == "sending" && matches!(state, "prepared" | "uncertain"))
        {
            return Err(invalid("invalid publication state transition"));
        }
        let mut next = self.data.clone();
        next["outbox"][nonce]["state"] = json!(state);
        next["outbox"][nonce]["retry_at"] = json!(retry_at);
        self.save(next)
    }

    pub(super) fn message(&self, id: &str) -> &Value {
        &self.data["messages"][id]
    }

    pub(super) fn cutover(
        &mut self,
        source_id: &str,
        revision: &str,
        manager: Value,
    ) -> io::Result<()> {
        if self.data["messages"][source_id]["state"] != "prepared"
            || self.data["messages"][source_id]["revision"] != revision
        {
            return Err(invalid(
                "manager source is no longer prepared at the verified revision",
            ));
        }
        self.fresh_admission(&manager)?;
        let mut next = self.data.clone();
        next["messages"][source_id]["state"] = json!("sending");
        next["messages"][source_id]["native_input_id"] =
            manager["input"]["composer"]["manager_admission"]["nonce"].clone();
        next["messages"][source_id]["native_binding"] = manager["binding"].clone();
        next["manager"] = manager;
        if presentation::answer_id(source_id) {
            let _writer = self.late_writer()?;
            self.write_locked(next)
        } else {
            self.save(next)
        }
    }

    fn fresh_admission(&self, manager: &Value) -> io::Result<()> {
        let nonce = manager["input"]["composer"]["manager_admission"]["nonce"]
            .as_str()
            .filter(|id| {
                id.len() == 64
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
            .ok_or_else(|| invalid("manager input lacks a valid native admission nonce"))?;
        if self.data["messages"]
            .as_object()
            .unwrap()
            .values()
            .any(|prior| {
                prior["native_input_id"] == nonce
                    || prior["replayed_from"]["native_input_id"] == nonce
            })
        {
            return Err(invalid(
                "native manager admission nonce already belongs to a source",
            ));
        }
        Ok(())
    }

    /// Hand an input accepted by an exhausted predecessor to a fresh successor, once.
    pub(super) fn replay_cutover(
        &mut self,
        source_id: &str,
        revision: &str,
        manager: Value,
    ) -> io::Result<()> {
        let row = &self.data["messages"][source_id];
        let handoff = &self.data["manager"]["handoff"];
        if row["state"] != "accepted"
            || row["revision"] != revision
            || handoff["source_id"] != source_id
            || row["native_input_id"] != handoff["native_input_id"]
            || !row["replayed_from"].is_null()
            || !manager["handoff"].is_null()
        {
            return Err(invalid(
                "manager replay source is no longer the exhausted input",
            ));
        }
        self.fresh_admission(&manager)?;
        let mut next = self.data.clone();
        let entry = &mut next["messages"][source_id];
        entry["replayed_from"] = json!({"native_input_id":row["native_input_id"],
            "native_binding":row["native_binding"],"native_turn_id":row["native_turn_id"]});
        entry["state"] = json!("sending");
        entry["native_input_id"] =
            manager["input"]["composer"]["manager_admission"]["nonce"].clone();
        entry["native_binding"] = manager["binding"].clone();
        if let Some(fields) = entry.as_object_mut() {
            fields.shift_remove("native_turn_id");
        }
        next["manager"] = manager;
        self.save(next)
    }

    pub(super) fn settled_input(&mut self, source_id: &str, manager: Value) -> io::Result<()> {
        if self.data["messages"][source_id]["state"] != "sending" {
            return Err(invalid("manager input has no recorded cutover"));
        }
        let turn = manager["input"]["turn_id"]
            .as_str()
            .filter(|turn| !turn.is_empty())
            .ok_or_else(|| invalid("manager input lacks a native turn receipt"))?;
        let input = &self.data["messages"][source_id];
        if input["native_input_id"] != manager["input"]["composer"]["manager_admission"]["nonce"]
            || input["native_binding"] != manager["binding"]
            || self.data["messages"]
                .as_object()
                .unwrap()
                .iter()
                .any(|(id, previous)| {
                    id != source_id
                        && previous["native_turn_id"] == turn
                        && previous["native_binding"]["native_session_id"]
                            == input["native_binding"]["native_session_id"]
                })
        {
            return Err(invalid(
                "native turn evidence conflicts with another dispatcher input",
            ));
        }
        let mut next = self.data.clone();
        next["messages"][source_id]["state"] = json!("accepted");
        next["messages"][source_id]["native_turn_id"] = json!(turn);
        next["manager"] = manager;
        self.save(next)
    }
}

#[cfg(test)]
pub(super) fn fixture_publication(body: &str) -> (String, Value) {
    let mut args = json!({"output_id":"fixture-output","sequence":1,"text":body,"final":true});
    args.sort_all_objects();
    let proof = json!({
        "body":body, "source_id":"101", "output_id":"fixture-output", "turn_id":"fixture-turn",
        "binding":{"provider":"codex","native_session_id":"fixture-thread"},
        "native_call_id":"fixture-call", "arguments":args, "arguments_hash":hash(&args).unwrap(),
        "host_meta":{"callId":"fixture-call", "threadId":"fixture-thread", "sessionId":"fixture-thread",
            "x-codex-turn-metadata":{"turn_id":"fixture-turn","thread_id":"fixture-thread","session_id":"fixture-thread"}},
        "call_receipt":{"main":true,"native_call_id":"fixture-call","native_turn_id":"fixture-turn","native_input_id":"a".repeat(64)}
    });
    (publication_nonce(&proof).unwrap(), proof)
}

#[cfg(test)]
mod commit_tests {
    use super::*;
    use std::fs;

    fn fixture() -> (PathBuf, Config, Inbox) {
        let dir = crate::test_temp::root().join(format!("inbox-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let cfg = Config(json!({"installation_id":"fixture", "application_id":"200",
            "owner_id":"300", "dm_channel_id":"400", "daemon_socket":"/fixture/supervisor"}));
        let mut inbox = Inbox::open(&dir, &cfg).unwrap();
        inbox.checkpoint("100").unwrap();
        (dir, cfg, inbox)
    }

    #[test]
    fn uncertain_cutover_blocks_unrelated_writes_and_preserves_the_native_nonce() {
        let (dir, cfg, mut inbox) = fixture();
        let source = json!({"id":"101", "channel_id":"400", "author":{"id":"300"},
            "type":0, "attachments":[], "content":"fixture"});
        let row = inbox.admit(&source).unwrap().unwrap();
        let mut stale = Inbox::open(&dir, &cfg).unwrap();
        let nonce = "a".repeat(64);
        let manager = json!({"input":{"composer":{"manager_admission":{"nonce":nonce}}}});
        inbox.fail_after_commit = true;
        assert!(
            inbox
                .cutover("101", field(&row, "revision"), manager)
                .is_err()
        );
        assert!(inbox.ensure_healthy().is_err());
        assert!(inbox.checkpoint("102").is_err());
        assert!(inbox.admit(&source).is_err());
        assert!(inbox.late_writer().is_err());
        assert!(inbox.set_manager_locked(Value::Null).is_err());
        assert!(stale.checkpoint("102").is_err());
        let recovered = Inbox::open(&dir, &cfg).unwrap();
        assert_eq!(recovered.pending_counts(), (0, 1));
        assert_eq!(recovered.message("101")["native_input_id"], nonce);
        assert_eq!(recovered.cursor(), Some("100"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn uncertain_publication_claim_requires_readback_even_after_restart() {
        let (dir, cfg, mut inbox) = fixture();
        let (nonce, proof) = fixture_publication("response");
        inbox
            .prepare_publication(&nonce, proof, Value::Null)
            .unwrap();
        let expected = inbox.publication(&nonce);
        inbox.fail_after_commit = true;
        assert!(matches!(
            inbox.claim_publication(&nonce, &Value::Null, &expected, |_| Ok(())),
            Err(PublicationClaimError::Commit(_))
        ));
        let mut recovered = Inbox::open(&dir, &cfg).unwrap();
        for handle in [&mut inbox, &mut recovered] {
            assert!(matches!(
                handle
                    .claim_publication(&nonce, &Value::Null, &expected, |_| panic!("stale retry")),
                Err(PublicationClaimError::BeforeWrite(_))
            ));
        }
        assert!(inbox.checkpoint("102").is_err());
        assert_eq!(recovered.publication(&nonce)["state"], "sending");
        assert!(recovered.pending_publications().is_empty());
        recovered.checkpoint("102").unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_write_before_rename_requires_reopening_and_validating_the_disk() {
        let (dir, cfg, mut inbox) = fixture();
        let saved = fs::read(&inbox.file).unwrap();
        inbox.fail_before_rename = true;
        assert!(inbox.checkpoint("102").is_err());
        assert_eq!(fs::read(&inbox.file).unwrap(), saved);
        assert!(inbox.checkpoint("103").is_err());
        fs::write(&inbox.file, b"{").unwrap();
        assert!(Inbox::open(&dir, &cfg).is_err());
        fs::write(&inbox.file, saved).unwrap();
        assert!(inbox.checkpoint("102").is_err());
        let mut recovered = Inbox::open(&dir, &cfg).unwrap();
        recovered.checkpoint("102").unwrap();
        assert_eq!(recovered.cursor(), Some("102"));
        fs::remove_dir_all(dir).unwrap();
    }
}
