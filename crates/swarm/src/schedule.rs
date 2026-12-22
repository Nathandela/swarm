pub(crate) mod agy;
mod calendar;
pub(crate) mod catalog;
mod cli;
mod engine;
pub(crate) mod reclaim;
mod rpc;
mod store;
mod timer;
pub(crate) mod worker;
mod workspace;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

pub(crate) fn id(now: Timestamp) -> Result<String> {
    let mut bytes = [0; 16];
    bytes[..6].copy_from_slice(&now.as_millisecond().to_be_bytes()[2..]);
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes[6..])?;
    let n = u128::from_be_bytes(bytes);
    Ok((0..26)
        .rev()
        .map(|i| char::from(ALPHABET[((n >> (i * 5)) & 31) as usize]))
        .collect())
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 26 && id.as_bytes()[0] <= b'7' && id.bytes().all(|b| ALPHABET.contains(&b))
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Calendar {
    pub(crate) kind: String,
    pub(crate) time_zone: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) time: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) date: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) weekday: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) cron: String,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Spec {
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) directory: String,
    pub(crate) authority: String,
    pub(crate) workspace: String,
    pub(crate) agents: Vec<String>,
    pub(crate) calendar: Calendar,
    pub(crate) grace: i64,
    pub(crate) allow_overlap: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) discord_installation: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) discord_channel: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) revision_id: String,
    pub(crate) spec: Spec,
    pub(crate) state: String,
    created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) lifecycle_generation: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Job {
    fn paused_revision(&self, generation: u64, updated: Timestamp) -> bool {
        self.state == "paused"
            && self.lifecycle_generation == generation
            && self.updated_at == updated
    }

    pub(crate) fn name(&self) -> &str {
        &self.spec.name
    }
    pub(crate) fn directory(&self) -> &str {
        &self.spec.directory
    }
    pub(crate) fn agents(&self) -> &[String] {
        &self.spec.agents
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Template {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) created_at: Timestamp,
    pub(crate) updated_at: Timestamp,
}

fn validate_text(name: &str, prompt: &str) -> Result<()> {
    if name.trim().is_empty() || prompt.trim().is_empty() {
        return Err("name and prompt are required".into());
    }
    if name.contains('\0') || prompt.contains('\0') {
        return Err("name and prompt must contain valid UTF-8 text".into());
    }
    if name.chars().any(char::is_control) {
        return Err("name must be one line without control characters".into());
    }
    if prompt
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return Err("prompt contains an unsupported control character".into());
    }
    Ok(())
}

impl Spec {
    fn prepare(&mut self, host: &Path) -> Result<()> {
        validate_text(&self.name, &self.prompt)?;
        if !matches!(
            self.authority.as_str(),
            "observe" | "workspace-write" | "agent-default"
        ) {
            return Err("select an authority".into());
        }
        if !matches!(self.workspace.as_str(), "worktree" | "directory") {
            return Err("select a workspace mode".into());
        }
        if self.agents.is_empty() {
            return Err("select at least one agent".into());
        }
        for (i, agent) in self.agents.iter().enumerate() {
            check_route_authority(agent, &self.authority)?;
            if self.agents[..i].contains(agent) {
                return Err(format!("agent {agent:?} is listed twice").into());
            }
        }
        if self.grace < 0 {
            return Err("catch-up grace must be nonnegative".into());
        }
        if !self.discord_channel.is_empty() || !self.discord_installation.is_empty() {
            if !self
                .discord_channel
                .parse::<u64>()
                .is_ok_and(|id| id != 0 && id.to_string() == self.discord_channel)
            {
                return Err("discord channel must be a channel ID".into());
            }
            if self.discord_installation.is_empty()
                || self.discord_installation.len() > 128
                || !self
                    .discord_installation
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic())
            {
                return Err("discord installation must be the connector's installation ID".into());
            }
        }
        calendar::Rule::compile(&self.calendar, host)?;
        self.directory = resolve_directory(&self.directory)?;
        Ok(())
    }
}

pub(crate) fn check_route_authority(agent: &str, authority: &str) -> Result<()> {
    match agent {
        "codex" => Ok(()),
        "claude" | "agy" if authority == "agent-default" => Ok(()),
        "claude" | "agy" => {
            Err(format!("{agent} requires configured agent permissions for scheduled runs").into())
        }
        "hermes" | "opencode" => Err(format!("{agent} has no scheduled execution route").into()),
        _ => Err(format!("unknown agent {agent:?}").into()),
    }
}

pub(crate) fn resolve_directory(directory: &str) -> Result<String> {
    let path = match directory {
        s if s.trim().is_empty() => return Err("select a directory".into()),
        "~" => home()?,
        s if s.starts_with("~/") => home()?.join(s[2..].trim_start_matches('/')),
        s => PathBuf::from(s),
    };
    let directory = fs::canonicalize(path).map_err(|e| format!("resolve directory: {e}"))?;
    if !directory.is_dir() {
        return Err(format!("{directory:?} is not a directory").into());
    }
    Ok(directory
        .into_os_string()
        .into_string()
        .map_err(|_| "directory path must contain valid UTF-8 text")?)
}

pub(crate) fn editor_firing(calendar: &Calendar) -> Result<(String, String)> {
    let rule = calendar::Rule::compile(calendar, Path::new("/etc/localtime"))?;
    let Some(next) = rule.find(Timestamp::now(), false) else {
        return Ok(("No future trigger".into(), String::new()));
    };
    let host = if calendar.time_zone == "host" {
        rule.zone.tz.iana_name().unwrap_or("Local").to_owned()
    } else {
        String::new()
    };
    Ok((
        next.to_zoned(rule.zone.tz)
            .strftime("%a, %d %b %Y %H:%M %Z")
            .to_string(),
        host,
    ))
}

fn home() -> Result<PathBuf> {
    crate::ipc::env_path("HOME").ok_or_else(|| "HOME is required".into())
}

fn file(path: &str) -> io::Result<String> {
    if path == "-" {
        io::read_to_string(io::stdin().lock())
    } else {
        fs::read_to_string(path)
    }
}

pub(crate) fn automation_timer_status(cancel: &std::sync::atomic::AtomicBool) -> String {
    timer::board_status(cancel).unwrap_or_else(|_| "status unavailable".into())
}

pub(crate) fn automation_install_timer(
    path: &Path,
    endpoint: &str,
    expected: &str,
) -> io::Result<()> {
    timer::board_install(path, endpoint, expected)
        .map_err(|error| io::Error::other(error.to_string()))
}

pub(crate) fn automation_install_timer_checked(
    path: &Path,
    endpoint: &str,
    status: &str,
    validate: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    timer::board_install_checked(path, endpoint, status, &mut || {
        validate().map_err(Into::into)
    })
    .map_err(|error| io::Error::other(error.to_string()))
}

pub(crate) fn automation_invocation() -> io::Result<String> {
    id(Timestamp::now()).map_err(|error| io::Error::other(error.to_string()))
}

pub(crate) use cli::run;
pub(crate) use engine::{Backend, Engine, Launch, LaunchOutcome, WorkerState};
pub(crate) use store::Completion;
pub(crate) use store::Occurrence;

pub(crate) fn recent_outcomes(root: &Path, since: Timestamp) -> Result<Vec<Occurrence>> {
    store::Store::recent_outcomes(root, since)
}

#[cfg(test)]
struct Temp(PathBuf);

#[cfg(test)]
impl Temp {
    fn new() -> Self {
        let parent = fs::canonicalize(std::env::temp_dir()).unwrap();
        let path = parent.join(format!("swarm-schedule-{}", id(Timestamp::now()).unwrap()));
        crate::supervisor::runtime::private_dir(&path).unwrap();
        Self(path)
    }
}

#[cfg(test)]
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
