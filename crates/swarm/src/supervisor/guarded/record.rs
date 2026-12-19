//! Only a durable prepared record authorizes release. The session token stays in session.json.
use super::{Guard, Outcome, State, field, invalid, runtime};
use crate::{ipc::guarded::valid_hash, providers::codex_receipt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Prepared,
    OutcomeUnknown,
    Applied,
    Refused,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    directory: [u64; 2],
    conversation: Option<String>,
    previous: Option<Value>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    schema: u8,
    operation_id: String,
    pub guard: Guard,
    pub request_hash: String,
    pub session_id: String,
    session_instance: String,
    binding: Option<Binding>,
    pub state: Phase,
    reason: Option<String>,
}

pub(in crate::supervisor) struct Reservation {
    pub(super) record: Record,
    token: String,
    pub session_hash: String,
}

fn path(root: &Path, operation: &str) -> PathBuf {
    root.join("operations")
        .join(format!("{:x}.json", Sha256::digest(operation)))
}

fn sync(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn identity(dir: &Path) -> io::Result<Option<[u64; 2]>> {
    match dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() && meta.uid() == runtime::uid() && meta.mode() & 0o077 == 0 => {
            Ok(Some([meta.dev(), meta.ino()]))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err(invalid()),
    }
}

fn marker(root: &Path, conversation: &str) -> io::Result<PathBuf> {
    let dir = root.join("manager-launches");
    identity(&dir)?.ok_or_else(invalid)?;
    Ok(dir.join(format!("{:x}.json", Sha256::digest(conversation))))
}

fn marker_value(path: &Path) -> io::Result<Option<Value>> {
    match runtime::read_json(path) {
        Ok(value) if value.is_object() => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err(invalid()),
    }
}

fn valid_marker(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| fields.len() == 3)
        && runtime::valid_id(field(value, "session_id"))
        && valid_hash(field(value, "request_hash"))
        && !field(value, "operation_id").is_empty()
        && field(value, "operation_id").len() <= 128
}

impl Reservation {
    pub(super) fn new(root: &Path, guard: Guard, request_hash: String) -> io::Result<Self> {
        identity(&root.join("operations"))?.ok_or_else(invalid)?;
        if !matches!(path(root,&guard.operation).symlink_metadata(),Err(e) if e.kind()==ErrorKind::NotFound)
        {
            return Err(invalid());
        }
        let token = runtime::random_id()?;
        let record = Record {
            schema: 2,
            operation_id: guard.operation.clone(),
            guard,
            request_hash,
            session_id: runtime::random_id()?,
            session_instance: codex_receipt::instance(&token),
            binding: None,
            state: Phase::Prepared,
            reason: None,
        };
        record.save(root)?;
        Ok(Self {
            record,
            token,
            session_hash: String::new(),
        })
    }

    pub(in crate::supervisor) fn coordinates(&self) -> (String, String, Value) {
        (
            self.record.session_id.clone(),
            self.token.clone(),
            self.record.proof(),
        )
    }

    pub(in crate::supervisor) fn claim(
        &mut self,
        root: &Path,
        managed: Option<&Value>,
        previous: Option<Value>,
    ) -> io::Result<()> {
        self.record.require_current(root)?;
        let conversation =
            managed.map(|scope| field(&scope["launch"]["manager"], "conversation_id").to_owned());
        let stage = self.record.stage(root);
        let dir = root.join(&self.record.session_id);
        if identity(&dir)?.is_some()
            || conversation.is_some() != self.record.guard.voice.is_some()
            || previous.as_ref().is_some_and(|prior| !valid_marker(prior))
        {
            return Err(invalid());
        }
        // An interrupted mkdir leaves a non-restorable empty name, never a new session.
        fs::DirBuilder::new().mode(0o700).create(&stage)?;
        self.record.binding = Some(Binding {
            directory: identity(&stage)?.ok_or_else(invalid)?,
            conversation,
            previous,
        });
        self.record.save(root)?;
        fs::rename(stage, dir)?;
        sync(root)
    }

    pub(super) fn bound(&self) -> bool {
        self.record.binding.is_some()
    }

    pub(in crate::supervisor) fn publish_marker(&self, root: &Path) -> io::Result<()> {
        self.record.require_current(root)?;
        let binding = self.record.binding.as_ref().ok_or_else(invalid)?;
        let Some(conversation) = &binding.conversation else {
            return Ok(());
        };
        let file = marker(root, conversation)?;
        if marker_value(&file)? != binding.previous {
            return Err(invalid());
        }
        runtime::write_json(&file, &self.record.marker())
    }
}

impl Record {
    pub(super) fn require_current(&self, root: &Path) -> io::Result<()> {
        identity(&root.join("operations"))?.ok_or_else(invalid)?;
        if runtime::read_json(&path(root, &self.operation_id))? != serde_json::to_value(self)? {
            return Err(invalid());
        }
        Ok(())
    }

    fn stage(&self, root: &Path) -> PathBuf {
        root.join(format!(".preparing-{}", self.session_id))
    }

    fn marker(&self) -> Value {
        json!({"session_id":self.session_id,"operation_id":self.operation_id,"request_hash":self.request_hash})
    }

    fn proof(&self) -> Value {
        json!({"operation_id":self.operation_id,"request_hash":self.request_hash})
    }

    pub(super) fn save(&self, root: &Path) -> io::Result<()> {
        runtime::write_json(
            &path(root, &self.operation_id),
            &serde_json::to_value(self)?,
        )
    }

    fn decode(value: Value, file: &Path, root: &Path, endpoint: &str) -> io::Result<Self> {
        let record: Self = serde_json::from_value(value.clone())?;
        record.guard.validate()?;
        if serde_json::to_value(&record)? != value
            || record.schema != 2
            || record.operation_id != record.guard.operation
            || record.guard.endpoint != endpoint
            || file != path(root, &record.operation_id)
            || !valid_hash(&record.request_hash)
            || !runtime::valid_id(&record.session_id)
            || !valid_hash(&record.session_instance)
            || matches!(record.state, Phase::Applied | Phase::OutcomeUnknown)
                && record.binding.is_none()
            || (record.state == Phase::Refused) != record.reason.is_some()
            || record.reason.as_deref().is_some_and(|r| {
                !matches!(r, "expired" | "authority" | "unavailable" | "interrupted")
            })
            || record.binding.as_ref().is_some_and(|binding| {
                binding.conversation.is_some() != record.guard.voice.is_some()
                    || binding
                        .conversation
                        .as_ref()
                        .is_some_and(|id| id.is_empty() || id.len() > 128)
                    || binding.previous.as_ref().is_some_and(|prior| {
                        binding.conversation.is_none()
                            || !valid_marker(prior)
                            || prior["session_id"] == record.session_id
                    })
            })
        {
            return Err(invalid());
        }
        Ok(record)
    }

    pub(super) fn read(state: &State, operation: &str) -> io::Result<Option<Self>> {
        identity(&state.root.join("operations"))?.ok_or_else(invalid)?;
        let file = path(&state.root, operation);
        let value = match runtime::read_json(&file) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let record = Self::decode(value, &file, &state.root, &state.endpoint)?;
        if record.state == Phase::Applied
            && !super::super::removal::completed(&state.root, &record.session_id)?
        {
            let binding = record.binding.as_ref().ok_or_else(invalid)?;
            let dir = state.root.join(&record.session_id);
            if identity(&dir)? != Some(binding.directory) {
                return Err(invalid());
            }
            record.verify_session(&runtime::read_json(&dir.join("session.json"))?, binding)?;
        }
        // A prior rename may have become visible without its directory sync.
        sync(&state.root.join("operations"))?;
        Ok(Some(record))
    }

    pub(super) fn outcome(&self) -> io::Result<Outcome> {
        Ok(match self.state {
            Phase::Applied => {
                Outcome::Applied(format!("{}/{}", self.guard.endpoint, self.session_id))
            }
            Phase::OutcomeUnknown => Outcome::Unknown,
            Phase::Refused => Outcome::Refused(self.reason.clone().ok_or_else(invalid)?),
            Phase::Prepared => return Err(invalid()),
        })
    }

    fn verify_session(&self, data: &Value, binding: &Binding) -> io::Result<()> {
        let token = field(data, "token");
        if data["id"] != self.session_id
            || !runtime::valid_id(token)
            || codex_receipt::instance(token) != self.session_instance
            || data["provider"]["name"] != self.guard.agent
            || data["guarded_launch"] != self.proof()
            || !data["checkout"].is_null()
            || !data["mailbox"].is_null()
            || !data["schedule"].is_null()
            || match &binding.conversation {
                Some(id) => {
                    data["manager"]["launch"]["manager"]["conversation_id"] != *id
                        || data["manager"]["launch_operation"] != self.operation_id
                        || data["manager"]["request_hash"] != self.request_hash
                }
                None => !data["manager"].is_null(),
            }
        {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn verify_reserved(&self, root: &Path) -> io::Result<Value> {
        self.require_current(root)?;
        let binding = self.binding.as_ref().ok_or_else(invalid)?;
        let dir = root.join(&self.session_id);
        if identity(&dir)? != Some(binding.directory)
            || fs::read_dir(&dir)?
                .any(|entry| !entry.is_ok_and(|file| file.file_name() == "session.json"))
        {
            return Err(invalid());
        }
        let data = runtime::read_json(&dir.join("session.json"))?;
        self.verify_session(&data, binding)?;
        if let Some(conversation) = &binding.conversation
            && marker_value(&marker(root, conversation)?)? != Some(self.marker())
        {
            return Err(invalid());
        }
        Ok(data)
    }

    fn release(&self, root: &Path) -> io::Result<()> {
        self.require_current(root)?;
        let stage = self.stage(root);
        let dir = root.join(&self.session_id);
        let Some(binding) = &self.binding else {
            if identity(&dir)?.is_some() {
                return Err(invalid());
            }
            if identity(&stage)?.is_some() {
                fs::remove_dir(stage)?;
            }
            return sync(root);
        };
        let location = match (identity(&stage)?, identity(&dir)?) {
            (Some(id), None) if id == binding.directory => Some(stage),
            (None, Some(id)) if id == binding.directory => Some(dir),
            (None, None) => None,
            _ => return Err(invalid()),
        };
        let mut files = Vec::new();
        if let Some(location) = &location {
            for entry in fs::read_dir(location)? {
                let entry = entry?;
                let name = entry.file_name();
                if name == "session.json" {
                    self.verify_session(&runtime::read_json(&entry.path())?, binding)?;
                } else if name
                    .to_str()
                    .and_then(|s| s.strip_prefix(".save-"))
                    .is_some_and(runtime::valid_id)
                {
                    runtime::read_private(&entry.path(), 1 << 20)?;
                } else {
                    // In particular, a claimed directory cannot be unwound.
                    return Err(invalid());
                }
                files.push(entry.path());
            }
        }
        if let Some(conversation) = &binding.conversation {
            let file = marker(root, conversation)?;
            let current = marker_value(&file)?;
            if current != binding.previous {
                if current != Some(self.marker()) {
                    return Err(invalid());
                }
                match &binding.previous {
                    Some(previous) => runtime::write_json(&file, previous)?,
                    None => fs::remove_file(&file)?,
                }
            }
            sync(&root.join("manager-launches"))?;
        }
        if let Some(location) = location {
            if identity(&location)? != Some(binding.directory) {
                return Err(invalid());
            }
            for file in files {
                fs::remove_file(file)?;
            }
            sync(&location)?;
            fs::remove_dir(location)?;
        }
        sync(root)
    }

    pub(super) fn refuse(&mut self, root: &Path, reason: &str) -> io::Result<Outcome> {
        if self.state != Phase::Prepared {
            return Err(invalid());
        }
        self.release(root)?;
        self.state = Phase::Refused;
        self.reason = Some(reason.into());
        self.save(root)?;
        self.outcome()
    }
}

pub(crate) fn validate_guarded_operation(
    row: &Value,
    file: &Path,
    root: &Path,
    endpoint: &str,
) -> io::Result<()> {
    Record::decode(row.clone(), file, root, endpoint).map(drop)
}

pub(in crate::supervisor) fn recover(root: &Path, endpoint: &str) -> io::Result<()> {
    for entry in fs::read_dir(root.join("operations"))? {
        let file = entry?.path();
        // Semantic sends live alongside launches as semantic-<hash>.json.
        if file.extension().is_none_or(|ext| ext != "json")
            || !file
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(valid_hash)
        {
            continue;
        }
        let value = runtime::read_json(&file)?;
        if value["schema"] == 1 && value.get("guard").is_none() {
            continue;
        }
        let mut record = Record::decode(value, &file, root, endpoint)?;
        if record.state == Phase::Prepared {
            record.refuse(root, "interrupted")?;
        }
    }
    Ok(())
}
