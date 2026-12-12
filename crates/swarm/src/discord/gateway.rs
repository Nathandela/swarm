//! The Gateway startup handshake is shared by connector verification and replay tests.
use super::config::{Config, invalid, load_token, snowflake};
use crate::supervisor::runtime;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tungstenite::{Message, WebSocket, client_tls_with_config, protocol::WebSocketConfig};

const HOST: &str = "gateway.discord.gg";
const URL: &str = "wss://gateway.discord.gg/?v=10&encoding=json";
const MAX_FRAME: usize = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn probe(config: &Config) -> io::Result<&'static str> {
    let (mut socket, _) = open(config)?;
    let _ = socket.close(None);
    Ok("message intents accepted")
}

pub(super) type Connection = WebSocket<tungstenite::stream::MaybeTlsStream<TcpStream>>;

pub(super) fn open(config: &Config) -> io::Result<(Connection, Cursor)> {
    with_team_intents(config, |team| {
        open_once(config, intents(config, team), team)
    })
}

pub(super) fn open_observer(config: &Config) -> io::Result<(Connection, Cursor)> {
    open_once(config, OBSERVER_INTENTS, false)
}

// GUILDS and GUILD_MESSAGES without direct messages or privileged content.
pub(super) const OBSERVER_INTENTS: u64 = 1 | 1 << 9;

fn team_calls(config: &Config) -> bool {
    config.text("mode") == "teammate" && config.0["calls"]["mode"] == "team"
}

fn with_team_intents<T>(
    config: &Config,
    mut connect: impl FnMut(bool) -> io::Result<T>,
) -> io::Result<T> {
    let team = team_calls(config);
    match connect(team) {
        Err(error) if team && error.to_string() == "Discord Gateway closed with code 4014" => {
            connect(false)
        }
        result => result,
    }
}

/// Discord resets a bot token after 1000 IDENTIFY calls in 24 hours, so a
/// crash-looping connector must not identify on every restart.
const IDENTIFY_PER_HOUR: usize = 20;
const _: () = assert!(IDENTIFY_PER_HOUR * 24 < 1000);

/// A spent IDENTIFY budget; callers wait in process until `retry_at`.
#[derive(Debug)]
struct BudgetSpent {
    retry_at: u64,
    wait: u64,
}

impl std::fmt::Display for BudgetSpent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "IDENTIFY budget spent; retry in {}s", self.wait)
    }
}

impl std::error::Error for BudgetSpent {}

pub(super) fn identify_retry_at(error: &io::Error) -> Option<SystemTime> {
    error
        .get_ref()
        .and_then(|error| error.downcast_ref::<BudgetSpent>())
        .map(|spent| UNIX_EPOCH + Duration::from_secs(spent.retry_at))
}

/// Discord counts IDENTIFY per application, and the token directory may be read-only.
fn ledger_path(state: &Path, config: &Config) -> io::Result<PathBuf> {
    let application = config.text("application_id");
    if !snowflake(application) {
        return Err(invalid("invalid Discord application_id"));
    }
    Ok(state.join(format!("discord-identify-{application}.json")))
}

/// Records one IDENTIFY in the application's ledger, or refuses when the rolling hour is spent.
pub(super) fn admit_identify(ledger: &Path, now: u64) -> io::Result<()> {
    let _lease = runtime::lock_for(&ledger.with_extension("lock"), TIMEOUT)?;
    let mut recent: Vec<u64> = match runtime::read_json(ledger) {
        Ok(data) => serde_json::from_value(data).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
    .map_err(|error| {
        io::Error::other(format!(
            "Discord IDENTIFY ledger {} is unreadable: {error}",
            ledger.display()
        ))
    })?;
    // An entry from a clock that has since been corrected backwards no longer counts.
    recent.retain(|at| *at <= now && now < at.saturating_add(3_600));
    if recent.len() >= IDENTIFY_PER_HOUR {
        let retry_at = recent
            .iter()
            .min()
            .map_or(now, |at| at.saturating_add(3_600));
        return Err(io::Error::other(BudgetSpent {
            retry_at,
            wait: retry_at - now,
        }));
    }
    recent.push(now);
    runtime::write_json(ledger, &json!(recent))
}

fn open_once(config: &Config, intents: u64, team: bool) -> io::Result<(Connection, Cursor)> {
    let token_file = Path::new(config.text("token_file"));
    let token = load_token(token_file)?;
    let state = crate::ipc::state_path()?;
    std::fs::create_dir_all(&state)?;
    let ledger = ledger_path(&state, config)?;
    let timeout = Instant::now() + TIMEOUT;
    let mut stream = None;
    for address in (HOST, 443).to_socket_addrs()? {
        let remaining = timeout.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Ok(socket) = TcpStream::connect_timeout(&address, remaining) {
            stream = Some(socket);
            break;
        }
    }
    let stream = stream.ok_or_else(|| io::Error::other("Discord Gateway TCP connect failed"))?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    let (mut socket, _) = client_tls_with_config(URL, stream, Some(limits), None)
        .map_err(|_| io::Error::other("Discord Gateway TLS or WebSocket handshake failed"))?;
    let cursor = ready_with(&mut socket, config, &token, intents, team, &ledger)?;
    if config.0["calls"].is_object() {
        use tungstenite::stream::MaybeTlsStream;
        match socket.get_mut() {
            MaybeTlsStream::Plain(stream) => {
                stream.set_read_timeout(Some(Duration::from_millis(20)))?
            }
            MaybeTlsStream::Rustls(stream) => stream
                .sock
                .set_read_timeout(Some(Duration::from_millis(20)))?,
            _ => return Err(invalid("unsupported Gateway transport for calls")),
        }
    }
    Ok((socket, cursor))
}

pub(super) struct Cursor {
    sequence: Value,
    interval: Duration,
    next: Instant,
    awaiting: bool,
    pub(super) team_membership_events: bool,
}

impl Cursor {
    pub(super) fn sequence(&self) -> u64 {
        self.sequence.as_u64().unwrap_or(0)
    }

    pub(super) fn event(
        &mut self,
        socket: &mut WebSocket<impl Read + Write>,
    ) -> io::Result<Option<Value>> {
        if Instant::now() >= self.next {
            if self.awaiting {
                return Err(io::Error::other(
                    "Discord Gateway did not acknowledge heartbeat",
                ));
            }
            send(socket, json!({"op": 1, "d": self.sequence}))?;
            self.awaiting = true;
            self.next = Instant::now() + self.interval;
        }
        let Some(event) = read(socket)? else {
            return Ok(None);
        };
        if event["op"] == 11 {
            self.awaiting = false;
        } else if event["op"] == 1 {
            send(socket, json!({"op": 1, "d": self.sequence}))?;
        } else if event["op"] == 7 || event["op"] == 9 {
            return Err(io::Error::other(
                "Discord Gateway session interrupted; history repair is required",
            ));
        } else if event["op"] == 0 {
            let current = event["s"]
                .as_u64()
                .ok_or_else(|| invalid("Discord dispatch lacks sequence"))?;
            let previous = self
                .sequence
                .as_u64()
                .ok_or_else(|| invalid("Discord READY lacks sequence"))?;
            if current <= previous {
                return Ok(None);
            }
            if previous.checked_add(1) != Some(current) {
                return Err(invalid(
                    "Discord Gateway sequence gap; history repair is required",
                ));
            }
            self.sequence = event["s"].clone();
            return Ok(Some(event));
        }
        Ok(None)
    }
}

#[cfg(test)]
struct LedgerDir(PathBuf);

#[cfg(test)]
impl LedgerDir {
    fn new() -> io::Result<Self> {
        let path =
            crate::test_temp::root().join(format!("swarm-identify-{}", runtime::random_id()?));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

#[cfg(test)]
impl Drop for LedgerDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
pub(super) fn ready(
    socket: &mut WebSocket<impl Read + Write>,
    config: &Config,
    token: &str,
) -> io::Result<Cursor> {
    let team = team_calls(config);
    let dir = LedgerDir::new()?;
    let ledger = dir.0.join("bot.identify.json");
    ready_with(socket, config, token, intents(config, team), team, &ledger)
}

fn intents(config: &Config, team: bool) -> u64 {
    if config.text("mode") == "personal" {
        1 << 12
            | if config.0["calls"].is_object() {
                1 | 1 << 7
            } else {
                0
            }
    } else {
        OBSERVER_INTENTS | (1 << 12) | (1 << 15) | if team { (1 << 7) | (1 << 1) } else { 0 }
    }
}

pub(super) fn ready_with(
    socket: &mut WebSocket<impl Read + Write>,
    config: &Config,
    token: &str,
    intents: u64,
    team: bool,
    ledger: &Path,
) -> io::Result<Cursor> {
    let timeout = Instant::now() + TIMEOUT;
    let hello = next(socket, timeout)?;
    let interval = hello["d"]["heartbeat_interval"]
        .as_u64()
        .filter(|ms| *ms > 0 && *ms <= 120_000)
        .ok_or_else(|| invalid("invalid Discord Gateway heartbeat interval"))?;
    if hello["op"] != 10 {
        return Err(invalid("Discord Gateway did not send Hello"));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    admit_identify(ledger, now.as_secs())?;
    send(
        socket,
        json!({"op": 2, "d": {
            "token": token, "intents": intents,
            "properties": {"os": std::env::consts::OS, "browser": "swarm", "device": "swarm"}
        }}),
    )?;
    let mut sequence = Value::Null;
    let mut last_heartbeat = Instant::now();
    loop {
        let event = next(socket, timeout)?;
        if event["s"].is_u64() {
            sequence = event["s"].clone();
        }
        if event["op"] == 0 && event["t"] == "READY" {
            if event["d"]["application"]["id"] != config.text("application_id")
                || event["d"]["user"]["id"] != config.text("application_id")
                || event["d"]["user"]["bot"] != true
            {
                return Err(invalid("Discord Gateway returned a different bot identity"));
            }
            if !event["s"].is_u64() {
                return Err(invalid("Discord READY lacks sequence"));
            }
            return Ok(Cursor {
                sequence,
                interval: Duration::from_millis(interval),
                next: last_heartbeat + Duration::from_millis(interval),
                awaiting: false,
                team_membership_events: team,
            });
        }
        if event["op"] == 7 || event["op"] == 9 {
            return Err(io::Error::other("Discord Gateway requested a new session"));
        }
        if event["op"] == 1 || last_heartbeat.elapsed() >= Duration::from_millis(interval) {
            send(socket, json!({"op": 1, "d": sequence}))?;
            last_heartbeat = Instant::now();
        }
    }
}

fn next(socket: &mut WebSocket<impl Read + Write>, timeout: Instant) -> io::Result<Value> {
    while Instant::now() < timeout {
        if let Some(event) = read(socket)? {
            return Ok(event);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "Discord Gateway startup timed out",
    ))
}

fn read(socket: &mut WebSocket<impl Read + Write>) -> io::Result<Option<Value>> {
    match socket.read() {
        Ok(Message::Text(body)) => serde_json::from_str(&body)
            .map(Some)
            .map_err(|_| invalid("invalid Discord Gateway event")),
        Ok(Message::Ping(_)) => {
            socket
                .flush()
                .map_err(|_| io::Error::other("Discord Gateway pong failed"))?;
            Ok(None)
        }
        Ok(Message::Pong(_)) => Ok(None),
        Ok(Message::Close(frame)) => {
            let code = frame.map(|close| u16::from(close.code)).unwrap_or(1005);
            Err(io::Error::other(format!(
                "Discord Gateway closed with code {code}"
            )))
        }
        Err(tungstenite::Error::Io(err))
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        _ => Err(io::Error::other("Discord Gateway event read failed")),
    }
}

pub(super) fn send(socket: &mut WebSocket<impl Read + Write>, event: Value) -> io::Result<()> {
    socket
        .send(Message::text(event.to_string()))
        .map_err(|_| io::Error::other("Discord Gateway event write failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn identify_ledger() -> (LedgerDir, PathBuf) {
        let dir = LedgerDir::new().unwrap();
        let ledger = dir.0.join("bot.identify.json");
        (dir, ledger)
    }

    #[test]
    fn identify_budget_refuses_a_restart_loop_before_discord_resets_the_token() {
        let (_dir, ledger) = identify_ledger();
        let start = 1_800_000_000;
        for restart in 0..IDENTIFY_PER_HOUR as u64 {
            admit_identify(&ledger, start + restart * 10).unwrap();
        }
        let refused = admit_identify(&ledger, start + 300).unwrap_err();
        assert!(refused.to_string().contains("IDENTIFY budget"), "{refused}");
        // A refusal is not an IDENTIFY and must not consume budget.
        assert!(admit_identify(&ledger, start + 310).is_err());
    }

    #[test]
    fn identify_budget_recovers_once_the_hour_has_passed() {
        let (_dir, ledger) = identify_ledger();
        let start = 1_800_000_000;
        for restart in 0..IDENTIFY_PER_HOUR as u64 {
            admit_identify(&ledger, start + restart).unwrap();
        }
        assert!(admit_identify(&ledger, start + 3_599).is_err());
        admit_identify(&ledger, start + 3_600).unwrap();
    }

    #[test]
    fn identify_entries_from_a_clock_that_ran_ahead_are_dropped() {
        let (_dir, ledger) = identify_ledger();
        let start = 1_800_000_000;
        let ahead = start + 86_400;
        for restart in 0..IDENTIFY_PER_HOUR as u64 {
            admit_identify(&ledger, ahead + restart).unwrap();
        }
        // The clock is corrected backwards: the future entries no longer hold the budget.
        admit_identify(&ledger, start).unwrap();
    }

    #[test]
    fn identify_budget_refusal_carries_retry_at_for_callers_and_doctor() {
        let (_dir, ledger) = identify_ledger();
        let start = 1_800_000_000;
        for restart in 0..IDENTIFY_PER_HOUR as u64 {
            admit_identify(&ledger, start + restart).unwrap();
        }
        let refused = admit_identify(&ledger, start + 300).unwrap_err();
        assert_eq!(
            identify_retry_at(&refused),
            Some(std::time::UNIX_EPOCH + Duration::from_secs(start + 3_600))
        );
        let finding = super::super::doctor::finding("Gateway", Err(refused));
        assert_eq!(finding["detail"], "IDENTIFY budget spent; retry in 3300s");
        assert_eq!(identify_retry_at(&io::Error::other("other")), None);
    }

    #[test]
    fn concurrent_identify_admissions_never_exceed_the_hourly_cap() {
        let (_dir, ledger) = identify_ledger();
        let admitted: usize = (0..2)
            .map(|_| {
                let ledger = ledger.clone();
                std::thread::spawn(move || {
                    (0..IDENTIFY_PER_HOUR)
                        .filter(|_| admit_identify(&ledger, 1_800_000_000).is_ok())
                        .count()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .sum();
        assert_eq!(admitted, IDENTIFY_PER_HOUR);
    }

    #[test]
    fn corrupt_identify_ledger_refuses_instead_of_resetting_the_budget() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, ledger) = identify_ledger();
        std::fs::write(&ledger, b"not json").unwrap();
        std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o600)).unwrap();
        let refused = admit_identify(&ledger, 1_800_000_000).unwrap_err();
        assert!(refused.to_string().contains("IDENTIFY ledger"), "{refused}");
        assert_eq!(std::fs::read(&ledger).unwrap(), b"not json");
    }

    #[test]
    fn gateway_failure_before_hello_costs_no_identify() {
        let (_dir, ledger) = identify_ledger();
        let (client, server) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut ws = tungstenite::accept(server).unwrap();
            ws.close(None).unwrap();
            let _ = ws.flush();
        });
        let (mut ws, _) = tungstenite::client("ws://localhost", client).unwrap();
        let config = Config(json!({"mode":"personal","application_id":"123"}));
        assert!(ready_with(&mut ws, &config, "fixture", 1 << 12, false, &ledger).is_err());
        server.join().unwrap();
        assert!(!ledger.exists());
    }

    #[test]
    fn identify_ledger_lives_in_state_so_a_read_only_token_directory_connects() {
        use std::os::unix::fs::PermissionsExt;
        let dir = LedgerDir::new().unwrap();
        let root = &dir.0;
        let (state, tokens) = (root.join("state"), root.join("tokens"));
        crate::supervisor::runtime::private_dir(&state).unwrap();
        crate::supervisor::runtime::private_dir(&tokens).unwrap();
        std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o500)).unwrap();
        let config = Config(json!({
            "mode":"personal","application_id":"123",
            "token_file": tokens.join("bot").to_str().unwrap()
        }));
        let ledger = ledger_path(&state, &config).unwrap();
        assert_eq!(ledger, state.join("discord-identify-123.json"));
        assert!(ledger_path(&state, &Config(json!({"application_id":"../x"}))).is_err());
        let (client, server) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let mut ws = tungstenite::accept(server).unwrap();
            send(&mut ws, json!({"op":10, "d":{"heartbeat_interval":45000}})).unwrap();
            assert_eq!(next(&mut ws, Instant::now() + TIMEOUT).unwrap()["op"], 2);
            send(
                &mut ws,
                json!({"op":0, "s":1, "t":"READY", "d":{"application":{"id":"123"},"user":{"id":"123","bot":true}}}),
            )
            .unwrap();
        });
        let (mut ws, _) = tungstenite::client("ws://localhost", client).unwrap();
        let ready = ready_with(&mut ws, &config, "fixture", 1 << 12, false, &ledger);
        server.join().unwrap();
        std::fs::set_permissions(&tokens, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(ready.is_ok());
        let recent = crate::supervisor::runtime::read_json(&ledger).unwrap();
        assert_eq!(recent.as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn denied_team_membership_intent_retries_once_with_team_voice_off() {
        let cfg = Config(json!({"mode":"teammate","calls":{"mode":"team"}}));
        let mut attempts = Vec::new();
        let ready = with_team_intents(&cfg, |team| {
            attempts.push(team);
            if team {
                Err(io::Error::other("Discord Gateway closed with code 4014"))
            } else {
                Ok("text")
            }
        })
        .unwrap();
        assert_eq!(ready, "text");
        assert_eq!(attempts, [true, false]);
        let mut attempts = Vec::new();
        let result = with_team_intents(&cfg, |team| {
            attempts.push(team);
            Err::<(), _>(io::Error::other("Discord Gateway closed with code 4004"))
        });
        assert!(result.is_err());
        assert_eq!(attempts, [true]);
    }

    #[test]
    fn synthetic_personal_gateway_verifies_bot_and_only_requests_dm_intent() {
        for ready_id in ["123", "789"] {
            let (client, server) = UnixStream::pair().unwrap();
            let server = std::thread::spawn(move || {
                let mut ws = tungstenite::accept(server).unwrap();
                send(&mut ws, json!({"op":10, "d":{"heartbeat_interval":45000}})).unwrap();
                let identify = next(&mut ws, Instant::now() + TIMEOUT).unwrap();
                assert_eq!(identify["op"], 2);
                assert_eq!(identify["d"]["intents"], 1 << 12);
                assert_eq!(identify["d"]["token"], "fixture");
                send(&mut ws, json!({"op":1, "d":null})).unwrap();
                let heartbeat = next(&mut ws, Instant::now() + TIMEOUT).unwrap();
                assert_eq!(heartbeat, json!({"op":1, "d":null}));
                send(&mut ws, json!({"op":11})).unwrap();
                send(
                    &mut ws,
                    json!({"op":0, "s":1, "t":"READY", "d":{"application":{"id":ready_id},"user":{"id":ready_id,"bot":true}}}),
                )
                .unwrap();
            });
            let (mut ws, _) = tungstenite::client("ws://localhost", client).unwrap();
            let config = Config(json!({"mode":"personal","application_id":"123"}));
            assert_eq!(
                ready(&mut ws, &config, "fixture").is_ok(),
                ready_id == "123"
            );
            server.join().unwrap();
        }
    }
}
