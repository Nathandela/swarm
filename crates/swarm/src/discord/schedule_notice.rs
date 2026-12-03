use super::{
    config::{Config, invalid, snowflake},
    legacy_state,
    rest::{Discord, NoticeResponse},
};
use crate::{schedule, supervisor::runtime};
use bbolt_rs::{BucketApi, BucketRwApi, DbApi, DbRwAPI, TxApi, TxRwApi, TxRwRefApi};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub(super) const BUCKET: &str = "schedule_notices";
const INTERVAL: Duration = Duration::from_secs(30);
const WINDOW: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(10);
const EXPIRY: Duration = Duration::from_secs(24 * 60 * 60);
const CUSTODY: &str = ".rust-schedule-notice-custody.json";
const STAGING: &str = ".schedule-notices-";
const HELD: &str =
    "Discord did not confirm the post. Check the channel before posting it yourself.";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Pending,
    Sending,
    Sent,
    Held,
    Failed,
    Expired,
}

impl Phase {
    fn unsettled(self) -> bool {
        matches!(self, Self::Pending | Self::Sending)
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Notice {
    run: String,
    state: String,
    channel: String,
    body: String,
    nonce: String,
    outcome_at: Timestamp,
    status: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_start: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_attempt: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    message_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
}

impl Notice {
    fn from_run(
        run: schedule::Occurrence,
        install: &str,
        since: Timestamp,
    ) -> Option<(String, Self)> {
        let spec = run.discord_notice_spec()?;
        let outcome_at = run.outcome_at().ok().filter(|at| *at >= since)?;
        if spec.discord_installation != install {
            return None;
        }
        let channel = spec.discord_channel.clone();
        let body = body(&run, &spec.name)?;
        let key = format!("{install}\0{}\0{}", run.id, run.state);
        let nonce = nonce(&key);
        Some((
            key,
            Self {
                run: run.id,
                state: run.state,
                channel,
                body,
                nonce,
                outcome_at,
                status: Phase::Pending,
                window_start: None,
                next_attempt: None,
                message_id: String::new(),
                reason: String::new(),
            },
        ))
    }

    fn issue(&self) -> Value {
        json!({
            "run": self.run, "state": self.state, "channel": self.channel,
            "status": self.status, "reason": self.reason, "outcome_at": self.outcome_at
        })
    }
}

fn nonce(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))[..25].to_owned()
}

fn read_notice(key: &str, value: &[u8]) -> io::Result<Notice> {
    let notice: Notice = serde_json::from_slice(value)?;
    let Some((installation, identity)) = key.split_once('\0') else {
        return Err(invalid("missing schedule notice installation"));
    };
    if installation.is_empty()
        || identity != format!("{}\0{}", notice.run, notice.state)
        || notice.nonce != nonce(key)
        || (matches!(notice.status, Phase::Sending | Phase::Held | Phase::Sent)
            && notice.window_start.is_none())
        || if notice.status == Phase::Sent {
            !snowflake(&notice.message_id)
        } else {
            !notice.message_id.is_empty()
        }
    {
        return Err(invalid("invalid schedule notice identity or reservation"));
    }
    Ok(notice)
}

pub(super) fn retained_notice_settled(key: &[u8], value: &[u8]) -> io::Result<bool> {
    let row = read_notice(std::str::from_utf8(key).map_err(io::Error::other)?, value)?;
    Ok(!row.status.unsettled())
}

fn cutoff(now: Timestamp) -> Timestamp {
    now.saturating_sub(EXPIRY).unwrap_or(Timestamp::MIN)
}

fn remaining(start: Option<Timestamp>, now: Timestamp) -> Duration {
    let elapsed = start
        .and_then(|start| Duration::try_from(now.duration_since(start)).ok())
        .unwrap_or(WINDOW);
    WINDOW.saturating_sub(elapsed)
}

fn body(run: &schedule::Occurrence, name: &str) -> Option<String> {
    let text = match run.state.as_str() {
        "ready" => "finished.",
        "incomplete" => "did not finish: the worker stopped without recording a result.",
        "exhausted" => "did not run: none of its agents could start.",
        "blocked" => "did not run: its workspace was in use by another run or session.",
        "missed" => "did not run: its scheduled time passed while Swarm was not running.",
        _ => return None,
    };
    let mut head = format!("Scheduled job **{}** {text}", clip(name, 100));
    let id_end = run.id.floor_char_boundary(12);
    let due = run.due_at.parse::<Timestamp>().ok()?.in_tz("UTC").ok()?;
    let due = due.strftime("%Y-%m-%d %H:%M");
    let footer = format!(
        "\nRun {}, due {due} UTC. Details: swarm schedule history {}",
        &run.id[..id_end],
        clip(&run.job_id, 64)
    );
    let mut links = String::new();
    if run.state == "ready"
        && let Some(completion) = &run.completion
    {
        for link in completion
            .links
            .iter()
            .filter(|link| web_link(link))
            .take(5)
        {
            links.push('\n');
            links.push_str(link);
        }
        let room = 2000_usize.saturating_sub(
            head.encode_utf16().count()
                + links.encode_utf16().count()
                + footer.encode_utf16().count()
                + 1,
        );
        let summary = completion.summary.trim();
        if !summary.is_empty() && room > 3 {
            head.push('\n');
            if clip(summary, room) == summary {
                head.push_str(summary);
            } else {
                head.push_str(clip(summary, room - 3));
                head.push_str("...");
            }
        }
    }
    Some(head + &links + &footer)
}

fn clip(text: &str, limit: usize) -> &str {
    let mut units = 0;
    let end = text.char_indices().find_map(|(end, ch)| {
        units += ch.len_utf16();
        (units > limit).then_some(end)
    });
    &text[..end.unwrap_or(text.len())]
}

fn web_link(link: &str) -> bool {
    if link.len() > 200 || link.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return false;
    }
    let Some((scheme, rest)) = link.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (userinfo, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    if !userinfo
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._:~!$&'()*+,;=%@".contains(&b))
        || host.is_empty()
    {
        return false;
    }
    let ascii_host: String = host
        .chars()
        .map(|c| if c.is_ascii() { c } else { 'x' })
        .collect();
    let Ok(authority) = ascii_host.parse::<ureq::http::uri::Authority>() else {
        return false;
    };
    let hostname = authority.host();
    let port = &ascii_host[hostname.len()..];
    if !port.is_empty()
        && !port
            .strip_prefix(':')
            .is_some_and(|port| port.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    if let Some(address) = hostname
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
    {
        let ip = address.split_once("%25").map_or(address, |(ip, _)| ip);
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
    }
    let (path_query, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    [path_query.split('?').next().unwrap_or_default(), fragment]
        .into_iter()
        .all(|part| {
            let bytes = part.as_bytes();
            bytes.iter().enumerate().all(|(index, byte)| {
                *byte != b'%'
                    || bytes
                        .get(index + 1..index + 3)
                        .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
            })
        })
}

// Only a native connector with no Go effects other than schedule notices can reuse this ledger.
fn notice_only<'tx>(tx: &impl TxApi<'tx>) -> bool {
    tx.bucket(BUCKET).is_some()
        && tx.iter_buckets().all(|(key, bucket)| {
            if key == BUCKET.as_bytes() {
                return bucket.iter_buckets().next().is_none();
            }
            legacy_state::KNOWN
                .iter()
                .any(|name| name.as_bytes() == key)
                && bucket.iter_entries().next().is_none()
                && bucket.iter_buckets().next().is_none()
        })
}

pub(super) fn native_database(path: &Path) -> io::Result<bool> {
    let deadline = Instant::now() + Duration::from_millis(75);
    let (pin, db) = loop {
        match crate::checkout::state::receipts::open_bolt(path, 64 << 20) {
            Ok(db) => break db,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return match custody(path)? {
                    Some(intent) => intent.staged_exists(path),
                    None => Ok(true),
                };
            }
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(2));
            }
            Err(error) => return Err(error),
        }
    };
    let tx = db.begin().map_err(io::Error::other)?;
    let actual = file_id(&pin.metadata()?);
    Ok(
        custody(path)?.is_some_and(|intent| intent.database == actual)
            && file_id(&fs::symlink_metadata(path)?) == actual
            && notice_only(&tx),
    )
}

fn file_id(metadata: &fs::Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn lease_matches(path: &Path, lock_id: (u64, u64)) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| file_id(&metadata) == lock_id)
}

#[derive(Deserialize, Serialize)]
struct Custody {
    database: (u64, u64),
    staging: String,
}

impl Custody {
    fn staged_path(&self, path: &Path) -> io::Result<PathBuf> {
        let valid = self
            .staging
            .strip_prefix(STAGING)
            .is_some_and(runtime::valid_id);
        if !valid {
            return Err(invalid("invalid schedule notice database staging identity"));
        }
        Ok(path.with_file_name(&self.staging))
    }

    fn staged_exists(&self, path: &Path) -> io::Result<bool> {
        match legacy_state::writable_pin(&self.staged_path(path)?) {
            Ok(pin) => Ok(file_id(&pin.metadata()?) == self.database),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn publish(&self, path: &Path) -> io::Result<()> {
        if !self.staged_exists(path)? {
            return Err(invalid("the original schedule notice database is missing"));
        }
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(
            CWD,
            self.staged_path(path)?,
            CWD,
            path,
            RenameFlags::NOREPLACE,
        )?;
        fs::File::open(
            path.parent()
                .ok_or_else(|| invalid("missing connector directory"))?,
        )?
        .sync_all()
    }
}

fn custody(path: &Path) -> io::Result<Option<Custody>> {
    match runtime::read_json(&path.with_file_name(CUSTODY)) {
        Ok(value) => Ok(Some(serde_json::from_value(value)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

struct Ledger(PathBuf);

impl Ledger {
    fn open(path: &Path, create: bool) -> io::Result<Option<Self>> {
        match legacy_state::writable_pin(path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => match custody(path)? {
                Some(intent) => intent.publish(path)?,
                None if create => Self::initialize(path)?,
                None => return Ok(None),
            },
            Err(error) => return Err(error),
        }
        let ledger = Self(path.to_owned());
        ledger.verify()?;
        Ok(Some(ledger))
    }

    fn verify(&self) -> io::Result<(u64, u64)> {
        let actual = file_id(&fs::symlink_metadata(&self.0)?);
        if !custody(&self.0)?.is_some_and(|intent| intent.database == actual) {
            return Err(invalid(
                "schedule notice database lost native connector custody",
            ));
        }
        Ok(actual)
    }

    fn write(
        &self,
        edit: impl FnOnce(&mut bbolt_rs::BucketRwImpl<'_, '_>) -> io::Result<bool>,
    ) -> io::Result<()> {
        let pin = legacy_state::writable_pin(&self.0)?;
        let (pin, mut db) = legacy_state::bounded_writer(pin)?;
        let mut tx = db.begin_rw().map_err(io::Error::other)?;
        let pinned = file_id(&pin.metadata()?);
        if pinned != self.verify()? || !notice_only(&tx) {
            return Err(invalid(
                "schedule notice database lost native connector custody",
            ));
        }
        let changed = {
            let mut bucket = tx
                .bucket_mut(BUCKET)
                .ok_or_else(|| invalid("missing schedule notice bucket"))?;
            edit(&mut bucket)?
        };
        if changed {
            tx.commit().map_err(io::Error::other)?;
        }
        if pinned != self.verify()? {
            return Err(invalid("schedule notice database changed during commit"));
        }
        Ok(())
    }

    fn initialize(path: &Path) -> io::Result<()> {
        let staging = format!("{STAGING}{}", runtime::random_id()?);
        let temp = path.with_file_name(&staging);
        let pin = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let mut guard = TempDb(Some(temp));
        let mut db = bbolt_rs::Bolt::open(guard.0.as_ref().expect("staging path"))
            .map_err(io::Error::other)?;
        let mut tx = db.begin_rw().map_err(io::Error::other)?;
        tx.create_bucket(BUCKET).map_err(io::Error::other)?;
        tx.commit().map_err(io::Error::other)?;
        drop(db);
        pin.sync_all()?;
        let intent = Custody {
            database: file_id(&pin.metadata()?),
            staging,
        };
        let value = serde_json::to_value(&intent)?;
        let saved = runtime::write_json(&path.with_file_name(CUSTODY), &value);
        // The intent may have been renamed into place before a directory sync failed.
        guard.0.take();
        saved?;
        intent.publish(path)
    }

    fn prepare(&self, fresh: Vec<(String, Notice)>) -> io::Result<()> {
        if fresh.is_empty() {
            return Ok(());
        }
        self.write(|bucket| {
            let mut changed = false;
            for (key, notice) in fresh {
                if bucket.get(&key).is_none() {
                    bucket
                        .put(&key, serde_json::to_vec(&notice)?)
                        .map_err(io::Error::other)?;
                    changed = true;
                }
            }
            Ok(changed)
        })
    }

    fn replace(
        &self,
        key: &str,
        expected: &Notice,
        notice: &Notice,
        lease_current: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        self.write(|bucket| {
            let Some(saved) = bucket.get(key) else {
                return Err(invalid("scheduled notice reservation disappeared"));
            };
            if read_notice(key, saved)? != *expected || !lease_current() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "scheduled notice reservation or connector lease changed",
                ));
            }
            bucket
                .put(key, serde_json::to_vec(notice)?)
                .map_err(io::Error::other)?;
            Ok(true)
        })
    }

    fn rows<T>(
        &self,
        install: &str,
        select: impl Fn(String, Notice) -> Option<T>,
    ) -> io::Result<Vec<T>> {
        let (pin, db) = crate::checkout::state::receipts::open_bolt(&self.0, 64 << 20)?;
        let tx = db.begin().map_err(io::Error::other)?;
        if self.verify()? != file_id(&pin.metadata()?) || !notice_only(&tx) {
            return Err(invalid(
                "schedule notice database lost native connector custody",
            ));
        }
        let bucket = tx
            .bucket(BUCKET)
            .ok_or_else(|| invalid("missing schedule notice bucket"))?;
        let prefix = format!("{install}\0");
        let mut rows = Vec::new();
        let mut cursor = bucket.cursor();
        use bbolt_rs::CursorApi;
        let mut next = cursor.seek(prefix.as_bytes());
        while let Some((key, value)) = next {
            if !key.starts_with(prefix.as_bytes()) {
                break;
            }
            let key = std::str::from_utf8(key).map_err(io::Error::other)?;
            let notice = read_notice(
                key,
                value.ok_or_else(|| invalid("invalid schedule notice value"))?,
            )?;
            if let Some(row) = select(key.to_owned(), notice) {
                rows.push(row);
            }
            next = cursor.next();
        }
        Ok(rows)
    }

    fn issues(&self, install: &str) -> io::Result<Vec<Value>> {
        self.rows(install, |_, row| {
            matches!(row.status, Phase::Held | Phase::Failed | Phase::Expired).then(|| row.issue())
        })
    }
}

struct TempDb(Option<PathBuf>);
impl Drop for TempDb {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

struct Poll<'a> {
    cfg: &'a Config,
    api: &'a Discord,
    now: &'a dyn Fn() -> Timestamp,
    stopped: &'a dyn Fn(Duration) -> bool,
}

#[derive(Deserialize)]
struct Channel {
    id: Option<String>,
    guild_id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<i64>,
}

impl Channel {
    fn accepts(&self, cfg: &Config, id: &str) -> bool {
        self.id.as_deref() == Some(id)
            && self.guild_id.as_deref().is_some_and(|guild| {
                cfg.0["guild_ids"]
                    .as_array()
                    .is_some_and(|ids| ids.iter().any(|id| id == guild))
            })
            && matches!(self.kind, Some(0 | 5))
    }
}

impl Poll<'_> {
    fn advance(&self, ledger: &Ledger, key: &str, mut notice: Notice) -> io::Result<()> {
        use Phase::{Expired, Failed, Held, Pending, Sending, Sent};
        let mut expected = notice.clone();
        let mut save = |notice: &Notice| -> io::Result<()> {
            ledger.replace(key, &expected, notice, || !(self.stopped)(Duration::ZERO))?;
            expected = notice.clone();
            Ok(())
        };
        let now = (self.now)();
        let first = notice.status == Pending;
        if !first && remaining(notice.window_start, now).is_zero() {
            notice.status = Held;
            notice.reason = HELD.into();
            return save(&notice);
        }
        if first && notice.outcome_at < cutoff(now) {
            notice.status = Expired;
            notice.reason = "Not delivered within a day of the run's outcome.".into();
            return save(&notice);
        }
        if !snowflake(&notice.channel) {
            notice.status = if first { Failed } else { Held };
            notice.reason = if first {
                "The target channel ID is invalid.".into()
            } else {
                "The target channel ID is invalid. An earlier post was not confirmed; check the channel.".into()
            };
            return save(&notice);
        }
        if notice.next_attempt.is_some_and(|at| now < at) {
            return Ok(());
        }
        let target = self.api.notice_request(
            &format!("/channels/{}", notice.channel),
            None,
            Instant::now() + Duration::from_secs(8),
            self.stopped,
        );
        let rejected = match target {
            NoticeResponse::Refused(status) => Some(format!(
                "Discord refused the target channel (status {status})."
            )),
            NoticeResponse::Accepted(channel) => {
                let Ok(channel) = serde_json::from_value::<Channel>(channel) else {
                    notice.next_attempt = (self.now)().saturating_add(RETRY).ok();
                    return save(&notice);
                };
                (!channel.accepts(self.cfg, &notice.channel))
                    .then(|| "The target is not a text channel in this connector's guilds.".into())
            }
            _ => {
                notice.next_attempt = (self.now)().saturating_add(RETRY).ok();
                return save(&notice);
            }
        };
        if let Some(reason) = rejected {
            if first {
                notice.status = Failed;
                notice.reason = reason;
            } else {
                notice.status = Held;
                notice.reason = reason + " An earlier post was not confirmed; check the channel.";
            }
            return save(&notice);
        }
        if (self.stopped)(Duration::ZERO) {
            return Ok(());
        }
        if first {
            notice.status = Sending;
            notice.window_start = Some((self.now)());
        }
        save(&notice)?;
        let now = (self.now)();
        let remaining_window = remaining(notice.window_start, now);
        if remaining_window.is_zero() {
            if first {
                notice.status = Pending;
                notice.window_start = None;
                notice.next_attempt = Some(now);
            } else {
                notice.status = Held;
                notice.reason = HELD.into();
            }
            return save(&notice);
        }

        let deadline = Instant::now() + remaining_window;
        let payload = json!({
            "content": notice.body, "nonce": notice.nonce, "enforce_nonce": true,
            "allowed_mentions": {"parse":[]}
        });
        let response = self.api.notice_request(
            &format!("/channels/{}/messages", notice.channel),
            Some(&payload),
            deadline,
            &|wait| {
                (self.stopped)(wait)
                    || ledger.verify().is_err()
                    || remaining(notice.window_start, (self.now)()).is_zero()
            },
        );
        match response {
            NoticeResponse::Accepted(message)
                if message["channel_id"] == notice.channel
                    && message["author"]["id"] == self.cfg.text("application_id")
                    && message["id"].as_str().is_some_and(snowflake)
                    && ["nonce", "content"]
                        .into_iter()
                        .zip([&notice.nonce, &notice.body])
                        .all(|(field, expected)| {
                            message
                                .get(field)
                                .is_none_or(|value| value.is_null() || value == expected)
                        }) =>
            {
                notice.status = Sent;
                notice.message_id = message["id"].as_str().unwrap_or_default().into();
                notice.reason.clear();
            }
            NoticeResponse::RateLimited if first => {
                notice.status = Pending;
                notice.window_start = None;
                notice.next_attempt = (self.now)().saturating_add(WINDOW).ok();
                notice.reason = "Discord rate limited the post.".into();
            }
            NoticeResponse::Refused(status) if first => {
                notice.status = Failed;
                notice.reason = format!("Discord rejected the post (status {status}).");
            }
            _ => {
                notice.next_attempt = (self.now)().saturating_add(RETRY).ok();
                notice.reason = "Discord has not confirmed the post.".into();
            }
        }
        save(&notice)
    }

    fn pass(&self, ledger: &Ledger, fresh: Vec<(String, Notice)>) -> io::Result<Vec<Value>> {
        let install = self.cfg.text("installation_id");
        ledger.prepare(fresh)?;
        for (key, notice) in ledger.rows(install, |key, row| {
            row.status.unsettled().then_some((key, row))
        })? {
            if (self.stopped)(Duration::ZERO) {
                break;
            }
            self.advance(ledger, &key, notice)?;
        }
        ledger.issues(install)
    }
}

pub(super) struct Watch {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
    ledger: Ledger,
    installation: String,
}

impl Watch {
    pub(super) fn start(
        directory: &Path,
        cfg: &Config,
        api: &Discord,
        lock_id: (u64, u64),
    ) -> io::Result<Option<Self>> {
        let Some(root) = cfg.0["supervisor"]["state_dir"]
            .as_str()
            .filter(|root| !root.is_empty())
        else {
            return Ok(None);
        };
        if cfg.text("mode") != "teammate" {
            return Ok(None);
        }
        let root = PathBuf::from(root);
        let path = directory.join("discord.db");
        let lock_path = directory.join("bridge.lock");
        let ledger = Ledger(path.clone());
        let installation = cfg.text("installation_id").to_owned();
        let cfg = cfg.clone();
        let api = api.clone();
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("discord-schedule-notices".into())
            .spawn(move || {
                let stopped = |wait| {
                    stopped.recv_timeout(wait) != Err(mpsc::RecvTimeoutError::Timeout)
                        || !lease_matches(&lock_path, lock_id)
                };
                let poll = Poll {
                    cfg: &cfg,
                    api: &api,
                    now: &Timestamp::now,
                    stopped: &stopped,
                };
                let mut ledger = None;
                let mut next = Instant::now() + INTERVAL;
                while !stopped(Duration::ZERO) {
                    let since = cutoff(Timestamp::now());
                    let result = (|| {
                        let runs = match schedule::recent_outcomes(&root, since) {
                            Ok(runs) => runs,
                            Err(error) => {
                                eprintln!("discord: reading scheduled outcomes: {error}");
                                Vec::new()
                            }
                        };
                        let fresh: Vec<_> = runs
                            .into_iter()
                            .filter_map(|run| {
                                Notice::from_run(
                                    run,
                                    cfg.text("installation_id"),
                                    cutoff(Timestamp::now()),
                                )
                            })
                            .collect();
                        if ledger.is_none() {
                            ledger = Ledger::open(&path, !fresh.is_empty())?;
                        }
                        if let Some(ledger) = ledger.as_ref() {
                            poll.pass(ledger, fresh)?;
                        }
                        Ok::<(), io::Error>(())
                    })();
                    if let Err(error) = result {
                        eprintln!("discord: scheduled notices: {error}");
                    }
                    if stopped(next.saturating_duration_since(Instant::now())) {
                        break;
                    }
                    while next <= Instant::now() {
                        next += INTERVAL;
                    }
                }
            })?;
        Ok(Some(Self {
            stop: Some(stop),
            thread: Some(thread),
            ledger,
            installation,
        }))
    }

    pub(super) fn issues(&self) -> io::Result<Vec<Value>> {
        match self.ledger.issues(&self.installation) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match custody(&self.ledger.0)? {
                    None => Ok(Vec::new()),
                    Some(intent) if intent.staged_exists(&self.ledger.0)? => Ok(Vec::new()),
                    Some(_) => Err(error),
                }
            }
            result => result,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests;
