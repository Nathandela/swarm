//! One writer under the connector lease. Only a confirmed Discord interaction can create intent.
use super::registration;
use crate::discord::config::{Config, Place, invalid, open_owner_file};
use crate::ipc::{
    self,
    guarded::{self, Deadline, Guard, Outcome, Voice},
    spawn,
};
use crate::supervisor::{late_mail_peer, runtime};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const FILE: &str = "rust-control-launches-v1.json";
const LIMIT: usize = 256 << 10;
const MAX_RECEIPTS: usize = 256;
const TERMINAL_MS: u64 = 15 * 60_000;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    guard: Guard,
    hash: String,
    at: u64,
    outcome: Outcome,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u8,
    installation: String,
    records: Vec<Record>,
}

fn damaged() -> io::Error {
    invalid("Personal launch receipts require local reconciliation")
}

impl Ledger {
    fn load(path: &Path, installation: &str) -> io::Result<Self> {
        let file = match open_owner_file(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    installation: installation.to_owned(),
                    records: Vec::new(),
                });
            }
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT {
            return Err(damaged());
        }
        let ledger: Self = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
        let mut seen = HashSet::new();
        let mut ops = HashSet::new();
        if ledger.version != 1
            || ledger.installation != installation
            || installation.is_empty()
            || ledger.records.len() > MAX_RECEIPTS
            || ledger.records.iter().any(|r| {
                r.guard.validate().is_err()
                    || r.guard.installation_id != installation
                    || r.guard.voice.is_some()
                    || !seen.insert(r.guard.interaction)
                    || !ops.insert(&r.guard.operation)
                    || r.at == 0
                    || !guarded::valid_hash(&r.hash)
                    || match &r.outcome {
                        Outcome::Absent => true,
                        Outcome::Applied(id) => !id
                            .strip_prefix(&format!("{}/", r.guard.endpoint))
                            .is_some_and(runtime::valid_id),
                        Outcome::Refused(reason) => !matches!(
                            reason.as_str(),
                            "expired" | "authority" | "unavailable" | "interrupted"
                        ),
                        Outcome::Unknown => false,
                    }
            })
        {
            return Err(damaged());
        }
        Ok(ledger)
    }

    fn prune(&mut self, now: u64) {
        self.records
            .retain(|r| r.outcome == Outcome::Unknown || now.saturating_sub(r.at) < TERMINAL_MS);
    }
}

pub(crate) fn verify_control_intent(place: &Path, guard: &Guard, hash: &str) -> io::Result<()> {
    guard.deadline.remaining()?;
    let ledger = Ledger::load(&place.join(FILE), &guard.installation_id)?;
    if !ledger
        .records
        .iter()
        .any(|r| r.guard == *guard && r.hash == hash && r.outcome == Outcome::Unknown)
    {
        return Err(damaged());
    }
    Ok(())
}

pub(super) struct Journal {
    path: PathBuf,
    ledger: Ledger,
    failed: bool,
    cursor: usize,
}

impl Journal {
    pub(super) fn open(root: &Path, installation: &str) -> io::Result<Self> {
        let path = root.join(FILE);
        Ok(Self {
            ledger: Ledger::load(&path, installation)?,
            path,
            failed: false,
            cursor: 0,
        })
    }

    fn update(&mut self, change: impl FnOnce(&mut Ledger)) -> io::Result<()> {
        if self.failed {
            return Err(damaged());
        }
        self.failed = true;
        if Ledger::load(&self.path, &self.ledger.installation)? != self.ledger {
            return Err(damaged());
        }
        change(&mut self.ledger);
        let bytes = serde_json::to_vec(&self.ledger)?;
        if bytes.len() > LIMIT {
            return Err(damaged());
        }
        runtime::write_atomic(&self.path, |file| file.write_all(&bytes))?;
        self.failed = false;
        Ok(())
    }

    fn admit(&mut self, guard: &Guard, hash: &str, now: u64) -> io::Result<bool> {
        if self.failed
            || guard.installation_id != self.ledger.installation
            || guard.voice.is_some()
            || !guarded::valid_hash(hash)
            || now == 0
        {
            return Err(damaged());
        }
        guard.validate()?;
        if let Some(r) = self
            .ledger
            .records
            .iter()
            .find(|r| r.guard.interaction == guard.interaction)
        {
            if &r.guard != guard || r.hash != hash {
                return Err(damaged());
            }
            return Ok(false);
        }
        guard.deadline.remaining()?;
        let rows = &self.ledger.records;
        if rows.iter().any(|r| r.guard.operation == guard.operation) {
            return Err(damaged());
        }
        if rows
            .iter()
            .filter(|r| now.saturating_sub(r.at) < 60_000)
            .count()
            >= 5
            || rows
                .iter()
                .filter(|r| r.outcome == Outcome::Unknown || now.saturating_sub(r.at) < TERMINAL_MS)
                .count()
                >= MAX_RECEIPTS
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Launch receipts are busy",
            ));
        }
        self.update(|ledger| {
            ledger.prune(now);
            ledger.records.push(Record {
                guard: guard.clone(),
                hash: hash.into(),
                at: now,
                outcome: Outcome::Unknown,
            });
        })?;
        Ok(true)
    }

    fn finish(&mut self, idx: usize, outcome: Outcome) -> io::Result<()> {
        if outcome == Outcome::Unknown || outcome == Outcome::Absent {
            return Ok(());
        }
        if self
            .ledger
            .records
            .get(idx)
            .is_none_or(|r| r.outcome != Outcome::Unknown)
        {
            return Err(damaged());
        }
        self.update(|ledger| ledger.records[idx].outcome = outcome)
    }

    pub(super) fn summary(&self) -> String {
        if self.failed {
            return "Launch receipts need local repair.".into();
        }
        let held = self
            .ledger
            .records
            .iter()
            .filter(|r| r.outcome == Outcome::Unknown)
            .count();
        let Some(last) = self.ledger.records.last() else {
            return String::new();
        };
        let agent = &last.guard.agent;
        let mut message = match &last.outcome {
            Outcome::Applied(id) => format!("{agent} started · {}", short_id(id)),
            Outcome::Refused(reason) => format!("{agent} did not start · {reason}"),
            _ => format!("{agent} launch unconfirmed. Check /swarm agents before retrying."),
        };
        if held > 0 && (last.outcome != Outcome::Unknown || held > 1) {
            message.push_str(&format!(" · {held} unconfirmed"));
        }
        message
    }

    // Status only. Even after a restart this path has no prompt or permission to submit it.
    pub(super) fn reconcile(&mut self, place: &Place, cfg: &Config) -> io::Result<bool> {
        if self.failed {
            return Err(damaged());
        }
        let n = self.ledger.records.len();
        let Some(i) = (0..n)
            .map(|offset| (self.cursor + offset) % n)
            .find(|&i| self.ledger.records[i].outcome == Outcome::Unknown)
        else {
            return Ok(false);
        };
        self.cursor = (i + 1) % n;
        let record = &self.ledger.records[i];
        let mut client = connect(place, cfg, false)?;
        let expired = record
            .guard
            .deadline
            .remaining()
            .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut);
        let result = match record.guard.status(&mut client, &record.hash)? {
            Outcome::Absent if expired => Outcome::Refused("expired".into()),
            Outcome::Unknown | Outcome::Absent => return Ok(false),
            result => result,
        };
        self.finish(i, result)?;
        Ok(true)
    }

    pub(super) fn submit(
        &mut self,
        s: &super::State,
        event: &super::schema::Event,
    ) -> io::Result<String> {
        let super::schema::Command::Spawn { cli, prompt, name } = &event.command else {
            return Err(damaged());
        };
        s.check_command(event)?;
        let mut client = connect(&s.place, &s.cfg, false)?;
        let guard = authorize(&s.place, &s.cfg, event, cli, client.endpoint(), None)?;
        let name = name.as_deref().unwrap_or_default();
        let hash = guard.fingerprint(prompt, name)?;
        if !self.admit(&guard, &hash, spawn::now_ms())? {
            return Ok(self.summary());
        }
        let i = self.ledger.records.len() - 1;
        // The launch gate must still see this live connection after any supervisor queue.
        if s.check(event)
            .and_then(|_| s.permit.issue(event.epoch, &guard, &hash, client.stream()))
            .is_err()
        {
            self.finish(i, Outcome::Refused("authority".into()))?;
            return Ok(self.summary());
        }
        let outcome = guard
            .launch(&mut client, prompt, name)
            .unwrap_or(Outcome::Unknown);
        s.permit.clear();
        self.finish(i, outcome)?;
        Ok(self.summary())
    }
}

pub(super) fn short_id(id: &str) -> &str {
    let local = id.rsplit('/').next().unwrap_or("");
    local.get(..8).unwrap_or(local)
}

pub(super) fn connect(place: &Place, cfg: &Config, voice: bool) -> io::Result<ipc::Client> {
    let mut caps = vec![late_mail_peer::CAP, "owner-launch", guarded::CAP];
    if voice {
        // This peer supplies only the guarded endpoint. The selected dispatcher negotiates
        // manager capabilities after the provider and its new slot have been verified.
        caps.push(crate::discord::INBOX_V4);
    }
    let route = late_mail_peer::route(
        place.supervisor_root(),
        Path::new(cfg.text("daemon_socket")),
    )?;
    let client =
        late_mail_peer::connect_with(&route, &caps, Instant::now() + Duration::from_millis(900))?;
    cfg.check_supervisor(&client, &caps)?;
    Ok(client)
}

pub(super) fn authorize(
    place: &Place,
    cfg: &Config,
    event: &super::schema::Event,
    agent: &str,
    endpoint: &str,
    voice: Option<Voice>,
) -> io::Result<Guard> {
    let deadline = Deadline::at(event.received_at)?;
    let operation = spawn::new_id()?;
    let (_lock, grant) = registration::lock_control_grant(
        place.supervisor_root(),
        cfg.text("installation_id"),
        &event.generation,
    )?;
    if grant["place"] != serde_json::json!(place.dir.canonicalize()?)
        || grant["connector_pid"] != std::process::id()
        || grant["application_id"] != cfg.text("application_id")
        || grant["owner_id"] != cfg.text("owner_id")
        || grant["channel_id"] != cfg.text("dm_channel_id")
        || grant["work_dir"] != cfg.text("work_dir")
    {
        return Err(damaged());
    }
    Guard::new(
        &grant, endpoint, &operation, event.id, agent, deadline, voice,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn dir() -> io::Result<PathBuf> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        runtime::private_dir(&root)?;
        Ok(root)
    }

    #[test]
    fn confirmed_interaction_can_cross_the_supervisor_once_even_after_reopen() -> io::Result<()> {
        let root = dir()?;
        let mut writer = Journal::open(&root, "fixture")?;
        let mut stale = Journal::open(&root, "fixture")?;
        let guard = Guard::fixture("codex", None);
        let hash = guard.fingerprint("private task", "")?;
        assert!(verify_control_intent(&root, &guard, &hash).is_err());
        assert!(writer.admit(&guard, &hash, 1)?);
        assert!(!writer.admit(&guard, &hash, 2)?);
        assert!(writer.admit(&guard, &"f".repeat(64), 2).is_err());
        assert!(stale.admit(&guard, &hash, 2).is_err() && stale.failed);
        assert!(verify_control_intent(&root, &guard, &"f".repeat(64)).is_err());
        verify_control_intent(&root, &guard, &hash)?;
        let mut reopened = Journal::open(&root, "fixture")?;
        assert!(!reopened.admit(&guard, &hash, 3)?);
        assert!(!fs::read_to_string(root.join(FILE))?.contains("private task"));
        assert!(reopened.summary().contains("unconfirmed"));
        reopened.finish(
            0,
            Outcome::Applied(format!("fixture/{}", runtime::random_id()?)),
        )?;
        assert!(verify_control_intent(&root, &guard, &hash).is_err());
        assert!(
            reopened
                .finish(0, Outcome::Refused("expired".into()))
                .is_err()
        );
        assert!(
            Journal::open(&root, "fixture")?
                .summary()
                .contains("started")
        );
        assert!(Journal::open(&root, "replacement").is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn journal_fault_latches_before_any_submission_and_never_auto_replays() -> io::Result<()> {
        for after in [false, true] {
            let root = dir()?;
            let mut writer = Journal::open(&root, "fixture")?;
            let guard = Guard::fixture("claude", None);
            let hash = guard.fingerprint("test", "")?;
            runtime::FAIL_WRITE.with(|f| f.replace(Some((root.join(FILE), after))));
            assert!(writer.admit(&guard, &hash, 100).is_err() && writer.failed);
            assert!(writer.admit(&guard, &hash, 100).is_err());
            let reopened = Journal::open(&root, "fixture")?;
            assert_eq!(reopened.ledger.records.len(), usize::from(after));
            if after {
                assert_eq!(reopened.ledger.records[0].outcome, Outcome::Unknown);
            }
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn launch_rate_and_capacity_survive_restart_without_discarding_unknowns() -> io::Result<()> {
        let root = dir()?;
        let mut ledger = Journal::open(&root, "fixture")?;
        let mut guard = Guard::fixture("hermes", None);
        let hash = "d".repeat(64);
        for i in 1..=5 {
            guard.interaction = i;
            guard.operation = spawn::new_id()?;
            assert!(ledger.admit(&guard, &hash, i)?);
        }
        let mut ledger = Journal::open(&root, "fixture")?;
        guard.interaction = 6;
        guard.operation = spawn::new_id()?;
        assert_eq!(
            ledger.admit(&guard, &hash, 15).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut held = Vec::new();
        for i in 6..=MAX_RECEIPTS {
            guard.interaction = i as u64;
            guard.operation = spawn::new_id()?;
            held.push(Record {
                guard: guard.clone(),
                hash: hash.clone(),
                at: 1,
                outcome: Outcome::Unknown,
            });
        }
        ledger.update(|list| list.records.extend(held))?;
        let mut ledger = Journal::open(&root, "fixture")?;
        guard.interaction = 1000;
        guard.operation = spawn::new_id()?;
        assert!(ledger.admit(&guard, &hash, TERMINAL_MS + 10).is_err());
        assert!(!ledger.failed);
        ledger.finish(1, Outcome::Refused("expired".into()))?;
        assert!(ledger.admit(&guard, &hash, TERMINAL_MS + 10)?);
        let list = Journal::open(&root, "fixture")?;
        assert_eq!(list.ledger.records.len(), MAX_RECEIPTS);
        assert_eq!(list.ledger.records[0].guard.interaction, 1);
        assert_eq!(list.ledger.records[1].guard.interaction, 3);
        fs::remove_dir_all(root)
    }
}
