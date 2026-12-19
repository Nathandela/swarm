//! Private Discord launch protocol. No wire field can select a path, binary or flags.
use super::{Client, field, spawn};
use crate::discord::controls::schema::{valid_name, valid_prompt};
use crate::supervisor::{late_mail_peer, runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub(crate) const CAP: &str = "discord-guarded-owner-launch-v1";
pub(crate) const LAUNCH: &str = "discord_owner_launch";
pub(crate) const STATUS: &str = "discord_owner_launch_status";
const WINDOW: Duration = Duration::from_secs(10);

fn invalid() -> io::Error {
    io::Error::other("unverified Discord launch")
}

#[cfg(target_os = "linux")]
fn boot_id() -> io::Result<String> {
    crate::supervisor::session::boot_id().ok_or_else(invalid)
}

#[cfg(target_os = "macos")]
fn boot_id() -> io::Result<String> {
    let mut bytes = [0u8; 64];
    let mut length = bytes.len();
    // SAFETY: the kernel writes at most length bytes into this buffer. No new value.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || length != 37 || bytes[36] != 0 {
        return Err(invalid());
    }
    String::from_utf8(bytes[..36].to_vec()).map_err(|_| invalid())
}

fn boot() -> io::Result<&'static str> {
    static BOOT: OnceLock<String> = OnceLock::new();
    if let Some(id) = BOOT.get() {
        return Ok(id);
    }
    let id = boot_id()?;
    Ok(BOOT.get_or_init(|| id))
}

fn now_ms() -> io::Result<u64> {
    #[cfg(target_os = "linux")]
    let clock = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_MONOTONIC;
    let mut stamp = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: stamp points to one initialized writable timespec.
    if unsafe { libc::clock_gettime(clock, &mut stamp) } != 0 || stamp.tv_sec < 0 {
        return Err(invalid());
    }
    Ok(stamp.tv_sec as u64 * 1000 + stamp.tv_nsec as u64 / 1_000_000)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Deadline {
    boot: String,
    until_ms: u64,
}

impl Deadline {
    pub(crate) fn at(received_at: Instant) -> io::Result<Self> {
        let now = now_ms()?;
        let age = Instant::now()
            .checked_duration_since(received_at)
            .ok_or_else(invalid)?;
        let left = WINDOW.checked_sub(age).ok_or_else(invalid)?;
        Ok(Self {
            boot: boot()?.into(),
            until_ms: now + left.as_millis() as u64,
        })
    }

    pub(crate) fn remaining(&self) -> io::Result<Duration> {
        let left = Duration::from_millis(self.until_ms.saturating_sub(now_ms()?));
        if left.is_zero() || left > WINDOW || self.boot != boot()? {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(left)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Voice {
    pub epoch: u64,
    pub sequence: u64,
    pub slot: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Guard {
    pub installation_id: String,
    pub generation: String,
    pub operation: String,
    pub interaction: u64,
    pub agent: String,
    pub endpoint: String,
    pub deadline: Deadline,
    pub connector_pid: u32,
    pub connector_birth: u64,
    pub voice: Option<Voice>,
    pub listener: Option<[u64; 2]>,
    supervisor: String,
    scope: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "state",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum Outcome {
    Applied(String),
    Refused(String),
    Unknown,
    Absent,
}

fn digest(data: impl Serialize) -> io::Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&data)?)))
}

pub(crate) fn valid_hash(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn verify_reservation(data: &Value, expected: Option<&str>) -> io::Result<()> {
    match (data.get("guarded_launch"), expected) {
        (None, None) => Ok(()),
        (Some(proof), Some(hash))
            if proof.is_object()
                && hash == crate::providers::codex_receipt::hash(&data.to_string()) =>
        {
            Ok(())
        }
        _ => Err(invalid()),
    }
}

impl Guard {
    pub(crate) fn new(
        grant: &Value,
        endpoint: &str,
        operation: &str,
        interaction: u64,
        agent: &str,
        deadline: Deadline,
        voice: Option<Voice>,
    ) -> io::Result<Self> {
        let listener = if voice.is_some() {
            if grant["command_voice"] != true {
                return Err(invalid());
            }
            Some(late_mail_peer::socket_identity(
                &Path::new(field(grant, "place")).join("call-auth.sock"),
            )?)
        } else {
            None
        };
        let socket = Path::new(field(grant, "supervisor_socket"));
        let guard = Self {
            installation_id: field(grant, "installation_id").into(),
            generation: field(grant, "generation").into(),
            operation: operation.into(),
            interaction,
            agent: agent.into(),
            endpoint: endpoint.into(),
            deadline,
            connector_pid: serde_json::from_value(grant["connector_pid"].clone())?,
            connector_birth: grant["connector_birth"].as_u64().ok_or_else(invalid)?,
            listener,
            voice,
            supervisor: digest(socket.canonicalize()?)?,
            scope: digest(json!([
                grant["application_id"],
                grant["owner_id"],
                grant["channel_id"],
                grant["command_id"],
                grant["command_version"],
                grant["place"],
                grant["work_dir"],
                grant["cwd_identity"]
            ]))?,
        };
        guard.validate()?;
        Ok(guard)
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        let issued = self
            .operation
            .split(':')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(invalid)?;
        if !spawn::replayable(&self.operation, issued)
            || !runtime::valid_id(&self.generation)
            || [
                self.installation_id.as_str(),
                &self.generation,
                &self.endpoint,
                &self.deadline.boot,
            ]
            .iter()
            .any(|value| {
                value.is_empty() || value.len() > 128 || value.chars().any(char::is_control)
            })
            || self.interaction == 0
            || self.connector_pid <= 1
            || self.connector_birth == 0
            || !valid_hash(&self.supervisor)
            || !valid_hash(&self.scope)
            || !matches!(
                self.agent.as_str(),
                "claude" | "codex" | "agy" | "hermes" | "opencode"
            )
            || self.listener.is_some() != self.voice.is_some()
            || self.voice.as_ref().is_some_and(|v| {
                v.slot != self.agent
                    || !matches!(v.slot.as_str(), "codex" | "claude")
                    || v.epoch == 0
                    || v.sequence == 0
            })
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(crate) fn fingerprint(&self, prompt: &str, name: &str) -> io::Result<String> {
        self.validate()?;
        let valid = if self.voice.is_some() {
            prompt.is_empty() && name.is_empty()
        } else {
            valid_prompt(prompt) && (name.is_empty() || valid_name(name))
        };
        if !valid {
            return Err(invalid());
        }
        digest((CAP, self, prompt, name))
    }

    pub(crate) fn launch(
        &self,
        client: &mut Client,
        prompt: &str,
        name: &str,
    ) -> io::Result<Outcome> {
        let hash = self.fingerprint(prompt, name)?;
        self.exchange(client, &hash, Some((prompt, name)))
    }

    pub(crate) fn status(&self, client: &mut Client, hash: &str) -> io::Result<Outcome> {
        self.exchange(client, hash, None)
    }

    fn exchange(
        &self,
        client: &mut Client,
        hash: &str,
        data: Option<(&str, &str)>,
    ) -> io::Result<Outcome> {
        self.validate()?;
        let pin = client.late_route();
        if !valid_hash(hash)
            || client.endpoint() != self.endpoint
            || !client.supports(CAP)
            || !client.supports("owner-launch")
            || !client.supports(late_mail_peer::CAP)
            || digest(field(pin, "socket"))? != self.supervisor
            || data.is_some()
                && self.voice.is_some()
                && (!client.supports("manager-launch") || !client.supports("manager-native-cli"))
        {
            return Err(invalid());
        }
        late_mail_peer::verify_owner(client, pin)?;
        let op = if data.is_some() { LAUNCH } else { STATUS };
        let mut body = json!({"op":op,"guard":self,"request_hash":hash});
        let timeout = if let Some((prompt, name)) = data {
            body["prompt"] = json!(prompt);
            body["name"] = json!(name);
            if self.voice.is_some() {
                Duration::from_secs(60)
            } else {
                super::launch_timeout(&self.agent)
            }
        } else {
            super::REQUEST_TIMEOUT
        };
        let reply = client.exchange(body, op, timeout)?;
        if reply["endpoint_id"] != self.endpoint
            || reply["guard"] != json!(self)
            || reply["request_hash"] != hash
        {
            return Err(invalid());
        }
        let outcome: Outcome = serde_json::from_value(reply["operation_outcome"].clone())?;
        match &outcome {
            Outcome::Applied(id)
                if !id
                    .strip_prefix(&format!("{}/", self.endpoint))
                    .is_some_and(runtime::valid_id) =>
            {
                Err(invalid())
            }
            Outcome::Absent if data.is_some() => Err(invalid()),
            Outcome::Refused(reason)
                if !matches!(
                    reason.as_str(),
                    "expired" | "authority" | "unavailable" | "interrupted"
                ) =>
            {
                Err(invalid())
            }
            _ => Ok(outcome),
        }
    }
}

#[cfg(test)]
impl Guard {
    pub(crate) fn fixture(agent: &str, voice: Option<Voice>) -> Self {
        Self {
            installation_id: "fixture".into(),
            generation: runtime::random_id().unwrap(),
            operation: spawn::new_id().unwrap(),
            interaction: 111,
            agent: agent.into(),
            deadline: Deadline::at(Instant::now()).unwrap(),
            endpoint: "fixture".into(),
            connector_pid: std::process::id(),
            connector_birth: runtime::birth(std::process::id()).unwrap(),
            listener: voice.as_ref().map(|_| [7, 8]),
            voice,
            supervisor: "a".repeat(64),
            scope: "b".repeat(64),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_rejects_a_replaced_or_downgraded_session() {
        let mut data = json!({"guarded_launch":{"operation_id":"owner"},"cwd":"/fixture","provider":{"name":"agy"}});
        let hash = crate::providers::codex_receipt::hash(&data.to_string());
        verify_reservation(&data, Some(&hash)).unwrap();
        assert!(verify_reservation(&data, None).is_err());
        data["cwd"] = json!("/swapped");
        assert!(verify_reservation(&data, Some(&hash)).is_err());
        data.as_object_mut().unwrap().shift_remove("guarded_launch");
        assert!(verify_reservation(&data, Some(&hash)).is_err());
        verify_reservation(&data, None).unwrap();
    }

    #[test]
    fn admission_deadline_uses_receipt_time_and_boot_instead_of_wall_time() {
        let mut deadline = Deadline::at(Instant::now() - Duration::from_secs(7)).unwrap();
        assert!(deadline.remaining().unwrap() <= Duration::from_secs(3));
        deadline.boot.push('x');
        assert_eq!(
            deadline.remaining().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert!(Deadline::at(Instant::now() - Duration::from_secs(11)).is_err());
        let mut delayed = Deadline::at(Instant::now()).unwrap();
        delayed.until_ms += 10000;
        assert!(delayed.remaining().is_err());
    }

    #[test]
    fn only_literal_prompt_and_label_are_accepted_and_bound_to_a_canonical_provider() {
        for agent in ["codex", "claude", "agy", "hermes", "opencode"] {
            let guard = Guard::fixture(agent, None);
            let literal = "task\n\t$(exit 1) '\" ; 元";
            let hash = guard.fingerprint(literal, "Short-name 1").unwrap();
            assert_ne!(guard.fingerprint(literal, "").unwrap(), hash);
            for bad in [
                "",
                " \n",
                "\t--help",
                " \n/resume",
                "bad\r",
                "\u{200f}-c",
                "foo\u{202a}bar",
            ] {
                assert!(guard.fingerprint(bad, "").is_err());
            }
            for label in ["!bad", "-cli", "un\tsafe", "a/b"] {
                assert!(guard.fingerprint(literal, label).is_err());
            }
            let mut other = json!(guard);
            other["env"] = json!(["PATH=untrusted"]);
            assert!(serde_json::from_value::<Guard>(other).is_err());
        }
        for bad in ["Claude", "claude-code", "/bin/sh", ""] {
            assert!(Guard::fixture(bad, None).fingerprint("hello", "").is_err());
        }
    }
}
