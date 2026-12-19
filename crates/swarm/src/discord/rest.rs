//! Discord v10 enrollment and read-side verification. Credentials stay in-process.
#[cfg(test)]
mod live_transport;
pub(super) mod views;

use super::config::{Config, invalid, load_token, snowflake};
use crate::supervisor::mail_files::{self, Captured};
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

const API: &str = "https://discord.com/api/v10";
const MAX_RESPONSE: u64 = 1 << 20;

#[cfg(test)]
thread_local! {
    pub(super) static LOOPBACK_FIXTURE_PORT: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Route {
    Global,
    Read,
    Commands,
    Messages,
    Reactions,
}

type Pauses = std::collections::BTreeMap<Route, (Instant, Duration)>;

#[derive(Clone)]
pub(super) struct Discord {
    agent: ureq::Agent,
    pauses: std::sync::Arc<std::sync::Mutex<Pauses>>,
    authorization: String,
    #[cfg(test)]
    fixture_origin: Option<String>,
}

pub(super) enum Post {
    Acknowledged(Value),
    RateLimited(u64),
    Unconfirmed,
}

pub(super) enum ThreadPost {
    Outcome(Post),
    BadRequest,
}

pub(super) enum NoticeResponse {
    Accepted(Value),
    Refused(u16),
    RateLimited,
    Unconfirmed,
}

impl Discord {
    pub(super) fn connect(cfg: &Config) -> io::Result<Self> {
        #[cfg(test)]
        if let Some(port) = LOOPBACK_FIXTURE_PORT.get() {
            return Self::loopback_fixture(cfg, port);
        }
        let token = load_token(Path::new(cfg.text("token_file")))?;
        let authorization = format!("Bot {token}");
        let config = ureq::Agent::config_builder()
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(8)))
            .build();
        Ok(Self {
            pauses: Default::default(),
            agent: config.into(),
            authorization,
            #[cfg(test)]
            fixture_origin: None,
        })
    }

    #[cfg(test)]
    pub(super) fn loopback_fixture(cfg: &Config, port: u16) -> io::Result<Self> {
        let token = load_token(Path::new(cfg.text("token_file")))?;
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(3)))
            .build()
            .new_agent();
        Ok(Self {
            pauses: Default::default(),
            agent,
            authorization: format!("Bot {token}"),
            fixture_origin: Some(format!("http://127.0.0.1:{port}/api/v10")),
        })
    }

    fn endpoint(&self, path: &str) -> String {
        #[cfg(test)]
        if let Some(origin) = &self.fixture_origin {
            return format!("{origin}{path}");
        }
        format!("{API}{path}")
    }

    // A throttled saved reaction must never delay history repair or a text reply.
    fn delay(&self, route: Route) -> u64 {
        let Ok(pauses) = self.pauses.lock() else {
            return 60_000;
        };
        [Route::Global, route]
            .iter()
            .filter_map(|r| pauses.get(r))
            .map(|(at, delay)| delay.saturating_sub(at.elapsed()))
            .map(|left| {
                if left.is_zero() {
                    0
                } else {
                    (left.as_millis() as u64).max(1)
                }
            })
            .max()
            .unwrap_or(0)
    }
    pub(super) fn message_ready(&self) -> bool {
        self.delay(Route::Messages) == 0
    }

    fn throttle(&self, route: Route, ms: u64) {
        let delay = Duration::from_millis(ms);
        if let Ok(mut pauses) = self.pauses.lock()
            && pauses
                .get(&route)
                .is_none_or(|(at, wait)| wait.saturating_sub(at.elapsed()) < delay)
        {
            pauses.insert(route, (Instant::now(), delay));
        }
    }

    pub(super) fn request(&self, path: &str, body: Option<&Value>) -> io::Result<Value> {
        let route = if path.starts_with("/applications/") {
            Route::Commands
        } else if body.is_some() {
            Route::Messages
        } else {
            Route::Read
        };
        if self.delay(route) > 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Discord API rate limited the request",
            ));
        }
        let endpoint = self.endpoint(path);
        let response = match body {
            Some(body) => self
                .agent
                .post(&endpoint)
                .config()
                .http_status_as_error(false)
                .build()
                .header("Authorization", &self.authorization)
                .send_json(body),
            None => self
                .agent
                .get(&endpoint)
                .config()
                .http_status_as_error(false)
                .build()
                .header("Authorization", &self.authorization)
                .call(),
        };
        self.response(response, None, route)
    }

    pub(super) fn change_command(
        &self,
        application: &str,
        id: Option<&str>,
        body: Option<&Value>,
    ) -> io::Result<Value> {
        if !snowflake(application) || id.is_some_and(|id| !snowflake(id)) {
            return Err(invalid("invalid Discord application command identity"));
        }
        if self.delay(Route::Commands) > 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let base = self.endpoint(&format!("/applications/{application}/commands"));
        let (response, status) = match (id, body) {
            (None, Some(data)) => (
                self.agent
                    .post(base)
                    .config()
                    .http_status_as_error(false)
                    .build()
                    .header("Authorization", &self.authorization)
                    .send_json(data),
                201,
            ),
            (Some(id), Some(data)) => (
                self.agent
                    .patch(format!("{base}/{id}"))
                    .config()
                    .http_status_as_error(false)
                    .build()
                    .header("Authorization", &self.authorization)
                    .send_json(data),
                200,
            ),
            (Some(id), None) => (
                self.agent
                    .delete(format!("{base}/{id}"))
                    .config()
                    .http_status_as_error(false)
                    .build()
                    .header("Authorization", &self.authorization)
                    .call(),
                204,
            ),
            (None, None) => return Err(invalid("missing command ID")),
        };
        match response {
            Ok(response) if status == 201 && response.status().as_u16() == 200 => {
                Err(io::ErrorKind::AlreadyExists.into())
            }
            Ok(response) if status == 200 && matches!(response.status().as_u16(), 400 | 409) => {
                Err(invalid(
                    "Discord refused the rename. Check the application's commands for a /swarm conflict",
                ))
            }
            response => self.response(response, Some(status), Route::Commands),
        }
    }

    fn response(
        &self,
        response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
        expected_status: Option<u16>,
        route: Route,
    ) -> io::Result<Value> {
        let mut response =
            response.map_err(|_| io::Error::other("Discord API transport failed"))?;
        match response.status().as_u16() {
            200..=299
                if expected_status.is_none_or(|status| status == response.status().as_u16()) => {}
            429 => {
                self.rate_limit(route, &mut response);
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Discord API rate limited the request",
                ));
            }
            404 => return Err(io::ErrorKind::NotFound.into()),
            401 | 403 => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Discord API rejected the bot credential or permissions",
                ));
            }
            status => {
                return Err(io::Error::other(format!(
                    "Discord API returned HTTP {status}"
                )));
            }
        }
        if expected_status == Some(204) {
            return Ok(Value::Null);
        }
        response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_json()
            .map_err(|_| invalid("invalid Discord API response"))
    }

    /// This endpoint uses only the one-shot interaction token. Never retry or log its URL.
    pub(super) fn interaction_callback(
        &self,
        id: u64,
        token: String,
        text: &str,
        deadline: Instant,
    ) -> bool {
        if id == 0
            || !(1..=512).contains(&token.len())
            || matches!(token.as_str(), "." | "..")
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || text.trim().is_empty()
            || text.encode_utf16().count() > 1900
        {
            return false;
        }
        let url = self.endpoint(&format!("/interactions/{id}/{token}/callback"));
        let body = json!({"type":4,"data":{"content":text,"flags":64,
            "allowed_mentions":{"parse":[],"replied_user":false}}});
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        self.agent
            .post(url)
            .config()
            .timeout_global(Some(remaining))
            .build()
            .send_json(&body)
            .is_ok_and(|response| response.status() == 204 && Instant::now() < deadline)
    }

    pub(super) fn notice_request(
        &self,
        path: &str,
        body: Option<&Value>,
        deadline: Instant,
        stopped: &dyn Fn(Duration) -> bool,
    ) -> NoticeResponse {
        use NoticeResponse::*;
        let endpoint = self.endpoint(path);
        let route = if body.is_some() {
            Route::Messages
        } else {
            Route::Read
        };
        let mut delay = Duration::from_millis(self.delay(route));
        for _ in 0..8 {
            if delay >= deadline.saturating_duration_since(Instant::now()) || stopped(delay) {
                return if body.is_some() && !delay.is_zero() {
                    RateLimited
                } else {
                    Unconfirmed
                };
            }
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(8));
            if timeout.is_zero() {
                return Unconfirmed;
            }
            let response = match body {
                Some(body) => self
                    .agent
                    .post(&endpoint)
                    .config()
                    .http_status_as_error(false)
                    .timeout_global(Some(timeout))
                    .build()
                    .header("Authorization", &self.authorization)
                    .send_json(body),
                None => self
                    .agent
                    .get(&endpoint)
                    .config()
                    .http_status_as_error(false)
                    .timeout_global(Some(timeout))
                    .build()
                    .header("Authorization", &self.authorization)
                    .call(),
            };
            let Ok(mut response) = response else {
                return Unconfirmed;
            };
            let status = response.status().as_u16();
            if status == 429 {
                let Some(ms) = self
                    .rate_limit(route, &mut response)
                    .filter(|ms| *ms <= 60_000)
                else {
                    return RateLimited;
                };
                delay = Duration::from_millis(ms);
                continue;
            }
            let Ok(bytes) = response
                .body_mut()
                .with_config()
                .limit(MAX_RESPONSE)
                .read_to_vec()
            else {
                return Unconfirmed;
            };
            return match status {
                200..=299 => serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .filter(|value| !value.is_null())
                    .map_or(Unconfirmed, Accepted),
                400..=499 => Refused(status),
                _ => Unconfirmed,
            };
        }
        RateLimited
    }

    fn bot(&self, configured: &str) -> io::Result<Value> {
        let me = self.request("/users/@me", None)?;
        let id = me["id"].as_str().filter(|id| snowflake(id));
        if me["bot"] != true || id.is_none() || (!configured.is_empty() && id != Some(configured)) {
            return Err(invalid("token does not match the configured bot identity"));
        }
        Ok(me)
    }

    pub(super) fn discover(&self, cfg: &mut Config) -> io::Result<()> {
        let me = self.bot(cfg.text("application_id"))?;
        cfg.0["application_id"] = me["id"].clone();
        if cfg.text("name").is_empty() {
            cfg.0["name"] = me["username"].clone();
        }
        if cfg.text("mode") == "personal" {
            let owner = cfg.text("owner_id");
            if !snowflake(owner) || owner == cfg.text("application_id") {
                return Err(invalid("personal mode requires a valid human --owner-id"));
            }
            let dm = self.request("/users/@me/channels", Some(&json!({"recipient_id": owner})))?;
            let channel = personal_channel(&dm, owner)
                .ok_or_else(|| invalid("Discord DM is outside the enrolled owner scope"))?;
            if !cfg.text("dm_channel_id").is_empty() && cfg.text("dm_channel_id") != channel {
                return Err(invalid("Discord DM does not match the enrolled channel"));
            }
            cfg.0["dm_channel_id"] = json!(channel);
        } else if cfg.0["guild_ids"].as_array().is_none_or(Vec::is_empty) {
            let guilds = self.request("/users/@me/guilds", None)?;
            let id = guilds
                .as_array()
                .filter(|guilds| guilds.len() == 1)
                .and_then(|guilds| guilds[0]["id"].as_str())
                .filter(|id| snowflake(id))
                .ok_or_else(|| invalid("select an installed server using --guild"))?;
            cfg.0["guild_ids"] = json!([id]);
        }
        Ok(())
    }

    pub(super) fn verify_app(&self, cfg: &Config) -> io::Result<String> {
        let me = self.bot(cfg.text("application_id"))?;
        me["username"]
            .as_str()
            .filter(|name| {
                !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
            })
            .map(str::to_owned)
            .ok_or_else(|| invalid("invalid Discord bot username"))
    }

    pub(super) fn verify_credential(&self, cfg: &Config) -> io::Result<()> {
        let token = load_token(Path::new(cfg.text("token_file")))?;
        if self.authorization.strip_prefix("Bot ") != Some(token.as_str()) {
            return Err(invalid("the original Discord credential changed"));
        }
        Ok(())
    }

    pub(super) fn owner_history(
        &self,
        cfg: &Config,
        before: &str,
        limit: usize,
    ) -> io::Result<Vec<Value>> {
        if !before.is_empty() && !snowflake(before) {
            return Err(invalid("invalid Discord history cursor"));
        }
        self.verify_dm(cfg, None)?;
        let channel = cfg.text("dm_channel_id");
        let mut path = format!("/channels/{channel}/messages?limit={limit}");
        if !before.is_empty() {
            path.push_str(&format!("&before={before}"));
        }
        let value = self.request(&path, None)?;
        let rows = value
            .as_array()
            .filter(|rows| rows.len() <= limit)
            .ok_or_else(|| invalid("invalid Discord history page"))?;
        if rows.iter().any(|message| {
            message["channel_id"] != channel
                || !message["guild_id"].is_null()
                || !message["id"].as_str().is_some_and(snowflake)
        }) {
            return Err(invalid(
                "Discord history page contains a different audience or invalid identity",
            ));
        }
        Ok(rows.clone())
    }

    pub(super) fn owner_message(&self, cfg: &Config, id: &str) -> io::Result<Option<Value>> {
        if !snowflake(id) {
            return Err(invalid("invalid Discord message ID"));
        }
        self.verify_dm(cfg, None)?;
        self.late_owner_message(cfg, id)
    }

    pub(super) fn late_owner_message(&self, cfg: &Config, id: &str) -> io::Result<Option<Value>> {
        if !snowflake(id) {
            return Err(invalid("invalid Discord message ID"));
        }
        let channel = cfg.text("dm_channel_id");
        let message = match self.request(&format!("/channels/{channel}/messages/{id}"), None) {
            Ok(message) => message,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if message["id"] != id || message["channel_id"] != channel {
            return Err(invalid(
                "Discord source message does not match the requested route",
            ));
        }
        Ok(Some(message))
    }

    pub(super) fn create_public_thread(
        &self,
        parent: &str,
        message: &str,
        name: &str,
    ) -> ThreadPost {
        if !snowflake(parent) || !snowflake(message) {
            return ThreadPost::Outcome(Post::Unconfirmed);
        }
        self.post_json(
            &self.endpoint(&format!("/channels/{parent}/messages/{message}/threads")),
            &json!({"name":name}),
        )
    }

    fn post_json(&self, url: &str, body: &Value) -> ThreadPost {
        let delay = self.delay(Route::Messages);
        if delay > 0 {
            return ThreadPost::Outcome(Post::RateLimited(delay));
        }
        let response = self
            .agent
            .post(url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", &self.authorization)
            .send_json(body);
        if response
            .as_ref()
            .is_ok_and(|reply| reply.status().as_u16() == 400)
        {
            ThreadPost::BadRequest
        } else {
            ThreadPost::Outcome(self.post_outcome(response))
        }
    }

    pub(super) fn post_publication(
        &self,
        cfg: &Config,
        nonce: &str,
        body: &str,
        files: &[Captured],
    ) -> Post {
        self.post_publication_channel(cfg.text("dm_channel_id"), nonce, body, None, files)
    }

    pub(super) fn post_publication_channel(
        &self,
        channel: &str,
        nonce: &str,
        body: &str,
        recipient: Option<&str>,
        files: &[Captured],
    ) -> Post {
        if !snowflake(channel) || recipient.is_some_and(|id| !snowflake(id)) {
            return Post::Unconfirmed;
        }
        let mut payload = json!({"content":body,"nonce":nonce,"enforce_nonce":true,"allowed_mentions":{"parse":[]}});
        if let Some(id) = recipient {
            payload["allowed_mentions"]["users"] = json!([id]);
        }
        self.send_message(channel, nonce, payload, files)
    }

    pub(super) fn post_quiet(
        &self,
        cfg: &Config,
        nonce: &str,
        text: &str,
        files: &[Captured],
    ) -> Post {
        let id = cfg.text("dm_channel_id");
        if cfg.text("mode") != "personal" || !snowflake(id) {
            return Post::Unconfirmed;
        }
        self.send_message(
            id,
            nonce,
            json!({"content":text,"nonce":nonce,"enforce_nonce":true,"flags":4096,
            "allowed_mentions":{"parse":[],"replied_user":false}}),
            files,
        )
    }

    pub(super) fn quiet_receipt(&self, cfg: &Config, nonce: &str, text: &str) -> Post {
        let channel = cfg.text("dm_channel_id");
        if cfg.text("mode") != "personal"
            || !snowflake(channel)
            || text.is_empty()
            || text.encode_utf16().count() > 1900
            || nonce.len() > 25
            || nonce.is_empty()
        {
            return Post::Unconfirmed;
        }
        let payload = json!({"content":text,"nonce":nonce,"enforce_nonce":true,"flags":4096,
            "allowed_mentions":{"parse":[],"replied_user":false}});
        match self.send_message(channel, nonce, payload, &[]) {
            Post::Acknowledged(row)
                if row["channel_id"] != channel
                    || row["author"]["id"] != cfg.text("application_id")
                    || row["author"]["bot"] != true
                    || !row["webhook_id"].is_null()
                    || row["nonce"] != nonce
                    || row["content"] != text
                    || !snowflake(crate::ipc::field(&row, "id"))
                    || row["flags"].as_u64().unwrap_or(0) & 4096 == 0 =>
            {
                Post::Unconfirmed
            }
            result => result,
        }
    }

    /// A reaction is a best-effort saved indicator. It never owns a request.
    pub(super) fn saved_reaction(&self, cfg: &Config, id: &str) {
        let channel = cfg.text("dm_channel_id");
        let route = Route::Reactions;
        if cfg.text("mode") != "personal"
            || self.delay(route) > 0
            || !snowflake(channel)
            || !snowflake(id)
        {
            return;
        }
        let url = self.endpoint(&format!(
            "/channels/{channel}/messages/{id}/reactions/%F0%9F%93%A5/@me"
        ));
        if let Ok(mut response) = self
            .agent
            .put(url)
            .config()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .header("Authorization", &self.authorization)
            .send_empty()
            && response.status().as_u16() == 429
        {
            self.rate_limit(route, &mut response);
        }
    }

    fn send_message(&self, channel: &str, nonce: &str, payload: Value, files: &[Captured]) -> Post {
        let delay = self.delay(Route::Messages);
        if delay > 0 {
            return Post::RateLimited(delay);
        }
        let url = self.endpoint(&format!("/channels/{channel}/messages"));
        let request = self
            .agent
            .post(url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Authorization", &self.authorization);
        let response = if files.is_empty() {
            request.send_json(payload)
        } else {
            let Ok((boundary, data)) = file_multipart(payload, nonce, files) else {
                return Post::Unconfirmed;
            };
            request
                .header(
                    "Content-Type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .send(data.as_slice())
        };
        self.post_outcome(response)
    }

    pub(super) fn verify_dm(
        &self,
        cfg: &Config,
        channel: Option<&str>,
    ) -> io::Result<&'static str> {
        let enrolled = cfg.text("dm_channel_id");
        if channel.is_some_and(|channel| channel != enrolled) {
            return Err(invalid("channel is outside the enrolled owner DM"));
        }
        let dm = self.request(&format!("/channels/{enrolled}"), None)?;
        if personal_channel(&dm, cfg.text("owner_id")) != Some(enrolled) {
            return Err(invalid("channel is outside the enrolled owner DM"));
        }
        Ok("verified one-to-one channel for the enrolled owner")
    }
}

fn file_multipart(
    mut payload: Value,
    nonce: &str,
    files: &[Captured],
) -> io::Result<(String, Vec<u8>)> {
    use std::io::Write;
    if nonce.len() != 24 || !nonce.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid("invalid publication attachment nonce"));
    }
    let mut bytes = 0;
    let mut names = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    if files.is_empty()
        || files.len() > mail_files::MAX_FILES
        || files.iter().any(|file| {
            bytes += file.data.len();
            bytes > mail_files::MAX_BYTES
                || !ids.insert(&file.file.id)
                || !names.insert(file.file.name.to_lowercase())
                || !mail_files::verify_publication(&file.file, &file.data)
        })
    {
        return Err(invalid("invalid publication attachment set"));
    }
    payload["attachments"] = json!(
        files
            .iter()
            .enumerate()
            .map(|(id, item)| json!({"id":id,"filename":item.file.name}))
            .collect::<Vec<_>>()
    );
    let payload = serde_json::to_vec(&payload)?;
    let boundary = (0..8)
        .map(|counter| format!("swarm-{nonce}-{counter}"))
        .find(|boundary| {
            let bytes = boundary.as_bytes();
            !payload.windows(bytes.len()).any(|window| window == bytes)
                && files
                    .iter()
                    .all(|file| !file.data.windows(bytes.len()).any(|window| window == bytes))
        })
        .ok_or_else(|| invalid("worker file data conflicts with multipart framing"))?;
    let mut body = Vec::new();
    write!(
        &mut body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n"
    )?;
    body.extend_from_slice(&payload);
    body.extend_from_slice(b"\r\n");
    for (id, item) in files.iter().enumerate() {
        let filename = item.file.name.replace('"', "\\\"");
        write!(
            &mut body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"files[{id}]\"; filename=\"{filename}\"\r\nContent-Type: {}\r\n\r\n",
            item.file.content_type
        )?;
        body.extend_from_slice(&item.data);
        body.extend_from_slice(b"\r\n");
    }
    write!(&mut body, "--{boundary}--\r\n")?;
    Ok((boundary, body))
}

impl Discord {
    fn rate_limit(
        &self,
        route: Route,
        response: &mut ureq::http::Response<ureq::Body>,
    ) -> Option<u64> {
        let headers = response.headers();
        let global = headers
            .get("x-ratelimit-global")
            .is_some_and(|v| v == "true")
            || headers
                .get("x-ratelimit-scope")
                .is_some_and(|v| v == "global");
        let header = response
            .headers()
            .get("retry-after")
            .and_then(|header| header.to_str().ok())
            .and_then(|value| value.parse::<f64>().ok());
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_json::<Value>()
            .ok();
        let global = global || body.as_ref().is_some_and(|b| b["global"] == true);
        let ms = header
            .into_iter()
            .chain(body.and_then(|b| b["retry_after"].as_f64()))
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .map(|seconds| (seconds * 1000.0).ceil() as u64)
            .max();
        self.throttle(
            if global { Route::Global } else { route },
            ms.unwrap_or(60_000),
        );
        ms
    }

    fn post_outcome(
        &self,
        response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Post {
        let mut response = match response {
            Ok(response) => response,
            Err(_) => return Post::Unconfirmed,
        };
        if response.status().as_u16() == 429 {
            return Post::RateLimited(
                self.rate_limit(Route::Messages, &mut response)
                    .unwrap_or(60_000),
            );
        }
        if !response.status().is_success() {
            return Post::Unconfirmed;
        }
        match response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .read_json::<Value>()
        {
            Ok(message) => Post::Acknowledged(message),
            Err(_) => Post::Unconfirmed,
        }
    }
}
fn personal_channel<'a>(dm: &'a Value, owner: &str) -> Option<&'a str> {
    let id = dm["id"].as_str().filter(|id| snowflake(id))?;
    let recipients = dm["recipients"].as_array()?;
    let [member] = recipients.as_slice() else {
        return None;
    };
    let empty = |key| dm[key].is_null() || dm[key] == "";
    (dm["type"] == 1
        && empty("guild_id")
        && empty("parent_id")
        && snowflake(owner)
        && member["id"] == owner
        && (member.get("bot").is_none() || member["bot"] == false)
        && (member.get("system").is_none() || member["system"] == false))
        .then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_control_receipts_never_mention_and_share_one_retry_window() -> io::Result<()> {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let cfg = Config(json!({"mode":"personal","dm_channel_id":"400","application_id":"3"}));
        let api = Discord {
            pauses: Default::default(),
            authorization: "Bot fixture".into(),
            fixture_origin: Some(format!("http://{}", listener.local_addr()?)),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(2)))
                .build()
                .new_agent(),
        };
        let other = api.clone();
        let server = std::thread::spawn(move || -> io::Result<()> {
            for i in 0..3 {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut reader = BufReader::new(&mut stream);
                let mut first = String::new();
                reader.read_line(&mut first)?;
                let mut size = 0;
                for line in reader.by_ref().lines() {
                    let line = line?;
                    if line.is_empty() {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        size = n.trim().parse().unwrap();
                    }
                }
                if i == 2 {
                    assert_eq!(
                        first.trim_end(),
                        "PUT /channels/400/messages/401/reactions/%F0%9F%93%A5/@me HTTP/1.1"
                    );
                    write!(
                        stream,
                        "HTTP/1.1 429 Throttled\r\nX-RateLimit-Scope: global\r\nRetry-After: 30\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                    )?;
                    break;
                }
                assert_eq!(first.trim_end(), "POST /channels/400/messages HTTP/1.1");
                let body: Value = serde_json::from_reader(reader.take(size))?;
                assert_eq!(
                    body,
                    json!({"content":"@everyone","nonce":"abc","enforce_nonce":true,
                    "flags":4096,"allowed_mentions":{"parse":[],"replied_user":false}})
                );
                let response = json!({"content":"@everyone","id":"402","nonce":"abc","flags":4096,
                    "author":{"id":"3","bot":true},"channel_id":if i==0 {"400"} else {"500"}})
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )?;
            }
            listener.set_nonblocking(true)?;
            assert!(listener.accept().is_err());
            Ok(())
        });
        assert!(matches!(
            api.quiet_receipt(&cfg, "abc", "@everyone"),
            Post::Acknowledged(_)
        ));
        assert!(matches!(
            api.quiet_receipt(&cfg, "abc", "@everyone"),
            Post::Unconfirmed
        ));
        api.saved_reaction(&cfg, "401");
        assert!(!other.message_ready());
        other.throttle(Route::Messages, 1);
        assert!(
            matches!(other.post_publication(&cfg,"retry","body",&[]),Post::RateLimited(ms) if ms>20_000)
        );
        server.join().unwrap()
    }

    #[test]
    fn reaction_throttle_leaves_owner_intake_available_until_a_global_limit() -> io::Result<()> {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let api = Discord {
            pauses: Default::default(),
            authorization: "Bot fixture".into(),
            fixture_origin: Some(format!("http://{}", listener.local_addr()?)),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(2)))
                .build()
                .new_agent(),
        };
        let cfg = Config(json!({"mode":"personal","dm_channel_id":"400","owner_id":"112"}));
        let server = std::thread::spawn(move || -> io::Result<()> {
            for (method, status, body) in [
                ("PUT", 429, json!({"global":false,"retry_after":20})),
                (
                    "GET",
                    200,
                    json!({"id":"400","type":1,"recipients":[{"id":"112"}]}),
                ),
                ("GET", 429, json!({"global":true,"retry_after":25})),
            ] {
                let (mut stream, _) = listener.accept()?;
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert!(line.starts_with(method));
                for header in reader.lines() {
                    if header?.is_empty() {
                        break;
                    }
                }
                let body = body.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        let other = api.clone();
        api.saved_reaction(&cfg, "401");
        assert!(other.delay(Route::Reactions) > 10_000);
        other.saved_reaction(&cfg, "402");
        assert!(other.message_ready());
        other.verify_dm(&cfg, None)?;
        assert_eq!(
            other.verify_dm(&cfg, None).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(api.delay(Route::Messages) > 20_000);
        assert!(api.delay(Route::Commands) > 20_000);
        server.join().unwrap()
    }

    #[test]
    fn scheduled_notice_observes_the_longer_retry_header() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = Discord {
            pauses: Default::default(),
            authorization: "Bot fixture".into(),
            fixture_origin: Some(format!("http://{}", listener.local_addr().unwrap())),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .build()
                .new_agent(),
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let body = r#"{"retry_after":0.001}"#;
            write!(stream, "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        });
        let observed = std::cell::Cell::new(Duration::ZERO);
        let response = api.notice_request(
            "/channels/555",
            None,
            Instant::now() + Duration::from_secs(8),
            &|delay| {
                observed.set(delay);
                !delay.is_zero()
            },
        );
        assert!(matches!(response, NoticeResponse::Unconfirmed));
        assert_eq!(observed.get(), Duration::from_secs(2));
        server.join().unwrap();
    }

    #[test]
    fn directed_post_allows_only_the_verified_user_mention() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let body = "<@401> hello <@999> @everyone <@&990>";
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut headers = BufReader::new(&mut connection);
            let mut line = String::new();
            headers.read_line(&mut line).unwrap();
            assert_eq!(line, "POST /channels/400/messages HTTP/1.1\r\n");
            let mut length = 0;
            loop {
                line.clear();
                assert_ne!(headers.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let payload: Value = serde_json::from_reader(headers.take(length)).unwrap();
            assert_eq!(
                payload,
                json!({"content":body,"nonce":"nonce","enforce_nonce":true,
                "allowed_mentions":{"parse":[],"users":["401"]}})
            );
            connection
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .unwrap();
        });
        let api = Discord {
            pauses: Default::default(),
            authorization: "Bot fixture".into(),
            fixture_origin: Some(origin),
            agent: ureq::Agent::config_builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(3)))
                .build()
                .new_agent(),
        };
        assert!(matches!(
            api.post_publication_channel("400", "nonce", body, Some("401"), &[]),
            Post::Acknowledged(_)
        ));
        server.join().unwrap();
    }

    #[test]
    #[ignore = "requires local openssl and Node; uses only loopback TLS"]
    fn loopback_tls_distinguishes_definitive_throttle_from_lost_response() {
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use ureq::tls::{Certificate, RootCerts, TlsConfig};
        struct Stop(Child);
        impl Drop for Stop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "swarm-rate-tls-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&dir).unwrap();
        let status = Command::new("openssl")
            .current_dir(&dir)
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=127.0.0.1",
                "-addext",
                "subjectAltName=IP:127.0.0.1",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
                "-keyout",
                "key.pem",
                "-out",
                "cert.pem",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        let js = r#"const https=require('node:https'),fs=require('node:fs'); let n=0;
const server=https.createServer({key:fs.readFileSync('key.pem'),cert:fs.readFileSync('cert.pem')},(req,res)=>{
  if(req.method==='GET'&&req.url==='/attachments/2/22/data.csv'&&req.headers.authorization===undefined) {
    res.writeHead(200,{'content-length':'4'}).end('a,b\n'); return;
  }
  if(req.method!=='POST'||req.url!=='/channels/2/messages/9/threads'||req.headers.authorization!=='Bot fixture') {
    res.writeHead(400).end();return;
  }
  req.resume();
  req.on('end',()=>{ if(++n===1){
    res.writeHead(429,{'retry-after':'0.05','content-type':'application/json'}).end('{"retry_after":0.2}');
  }else req.socket.destroy(); });
});
server.listen(0,'127.0.0.1',()=>console.log(server.address().port));"#;
        let child = Command::new("node")
            .current_dir(&dir)
            .args(["-e", js])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = Stop(child);
        let mut port = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let port = port.trim().parse::<u16>().unwrap();
        let certificate = std::fs::read(dir.join("cert.pem")).unwrap();
        let roots = RootCerts::new_with_certs(&[Certificate::from_pem(&certificate).unwrap()]);
        let tls = TlsConfig::builder().root_certs(roots).build();
        let api = Discord {
            pauses: Default::default(),
            authorization: "Bot fixture".into(),
            fixture_origin: None,
            agent: ureq::Agent::config_builder()
                .https_only(true)
                .proxy(None)
                .max_redirects(0)
                .tls_config(tls)
                .timeout_global(Some(Duration::from_secs(2)))
                .build()
                .new_agent(),
        };
        let url = format!("https://127.0.0.1:{port}/channels/2/messages/9/threads");
        assert!(matches!(
            api.post_json(&url, &json!({"name":"fixture"})),
            ThreadPost::Outcome(Post::RateLimited(200))
        ));
        // A local cooldown is a known refusal. The next actual request loses its response.
        assert!(matches!(
            api.post_json(&url, &json!({"name":"fixture"})),
            ThreadPost::Outcome(Post::RateLimited(1..=200))
        ));
        let end = Instant::now() + Duration::from_secs(2);
        while !api.message_ready() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            api.post_json(&url, &json!({"name":"fixture"})),
            ThreadPost::Outcome(Post::Unconfirmed)
        ));
        let attachment = format!("https://127.0.0.1:{port}/attachments/2/22/data.csv");
        assert_eq!(
            super::super::received_files::fetch(&api.agent, &attachment, 4).unwrap(),
            b"a,b\n"
        );
        drop(child);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attachments_form_uses_one_correlated_payload_and_exact_parts() {
        use crate::supervisor::mail_files::Descriptor;
        use sha2::Digest;
        let nonce = "0123456789abcdef01234567";
        let data = format!("row,swarm-{nonce}-0\n").into_bytes();
        let files = [Captured {
            file: Descriptor {
                id: "file".into(),
                name: "sample\"data.csv".into(),
                content_type: "text/csv".into(),
                sha256: format!("{:x}", sha2::Sha256::digest(&data)),
                size: data.len(),
            },
            data: data.clone(),
        }];
        let payload = json!({"nonce":nonce,"enforce_nonce":true,"allowed_mentions":{"parse":[]}});
        let (boundary, body) = file_multipart(payload, nonce, &files).unwrap();
        assert_eq!(boundary, format!("swarm-{nonce}-1"));
        let body = String::from_utf8(body).unwrap();
        let pieces: Vec<_> = body.split(&format!("--{boundary}")).collect();
        assert_eq!(pieces.len(), 4);
        let payload: Value =
            serde_json::from_str(pieces[1].split_once("\r\n\r\n").unwrap().1.trim()).unwrap();
        assert_eq!(payload["nonce"], nonce);
        assert_eq!(payload["enforce_nonce"], true);
        assert_eq!(payload["allowed_mentions"]["parse"], json!([]));
        assert_eq!(
            payload["attachments"],
            json!([{"id":0,"filename":"sample\"data.csv"}])
        );
        assert!(pieces[2].contains("name=\"files[0]\"; filename=\"sample\\\"data.csv\""));
        assert_eq!(
            pieces[2]
                .split_once("\r\n\r\n")
                .unwrap()
                .1
                .strip_suffix("\r\n")
                .unwrap()
                .as_bytes(),
            data
        );
    }

    #[test]
    fn owner_dm_rejects_group_cross_scope_and_bot_recipient() {
        let dm = json!({"id": "123", "type": 1, "recipients": [{"id": "456"}]});
        assert_eq!(personal_channel(&dm, "456"), Some("123"));
        assert_eq!(personal_channel(&dm, "789"), None);
        for (field, value) in [
            ("type", json!(3)),
            ("guild_id", json!("789")),
            ("recipients", json!([{"id":"456","bot":true}])),
            ("recipients", json!([{"id":"456"},{"id":"789"}])),
        ] {
            let mut wrong = dm.clone();
            wrong[field] = value;
            assert_eq!(personal_channel(&wrong, "456"), None);
        }
    }
}
