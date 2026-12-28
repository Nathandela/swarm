//! Explicit owner selection for stopped terminals whose original binding is incomplete.
use super::{Value, field, io, json};
use crate::providers::{claude, codex_receipt};
use std::{os::unix::fs::MetadataExt, path::Path};

pub(crate) const CAP: &str = "resume-choice";

/// Keep machine decisions independent of the user-facing repair instructions.
#[derive(Debug)]
pub(crate) struct Repair {
    pub reason: &'static str,
    message: String,
}
pub(crate) fn repair(reason: &'static str, message: impl Into<String>) -> io::Error {
    io::Error::other(Repair {
        reason,
        message: message.into(),
    })
}
pub(crate) fn reason(error: &io::Error) -> &'static str {
    if let Some(repair) = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<Repair>())
    {
        repair.reason
    } else if error.get_ref().is_some_and(|cause| cause.is::<Choice>()) {
        "selection_required"
    } else if error.kind() == io::ErrorKind::ResourceBusy {
        "another_writer"
    } else {
        "admission_refused"
    }
}

impl std::fmt::Display for Repair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Repair {}

#[derive(Debug)]
pub(crate) struct Pending(pub String);

impl std::fmt::Display for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Resume pending. Check swarm spawn --status {} before retrying.",
            self.0
        )
    }
}
impl std::error::Error for Pending {}

pub(crate) fn pending(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<Pending>())
}

/// This request did not launch. A previous operation owns the exact reservation.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Existing {
    pub operation_id: String,
    pub successor: String,
    pub pending: bool,
}

impl std::fmt::Display for Existing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.pending {
            Pending(self.operation_id.clone()).fmt(f)
        } else {
            write!(f, "Already reopened as {}", self.successor)
        }
    }
}
impl std::error::Error for Existing {}

pub(crate) fn existing(error: &io::Error) -> Option<&Existing> {
    error.get_ref()?.downcast_ref()
}

/// A transport failure cannot tell us whether a shim started.
pub(crate) fn launch(client: &mut super::Client, id: &str, launch: &Value) -> io::Result<Value> {
    if !client.supports("owner-launch") {
        return Err(io::Error::other(
            "resume needs a daemon with owner-launch support",
        ));
    }
    let pending = || io::Error::other(Pending(id.into()));
    let reply = client
        .exchange(
            json!({"op":"owner_launch","operation_id":id,"launch":launch}),
            "launch",
            super::resume_timeout(field(launch, "agent")),
        )
        .map_err(|err| {
            if super::launch_refused(&err)
                || existing(&err).is_some()
                || err.get_ref().is_some_and(|e| e.is::<Choice>())
            {
                err
            } else {
                pending()
            }
        })?;
    if reply["operation_id"] != id
        || reply["endpoint_id"] != client.endpoint()
        || !field(&reply["session"], "id")
            .split_once('/')
            .is_some_and(|(ep, local)| ep == client.endpoint() && !local.is_empty())
    {
        return Err(pending());
    }
    Ok(reply)
}

pub(crate) fn status(client: &mut super::Client, id: &str) -> io::Result<Value> {
    let reply = client.request_body(
        json!({"op":"owner_launch_status","subject_operation_id":id}),
        "owner_launch_status",
    )?;
    if reply["subject_operation_id"] != id
        || reply["endpoint_id"] != client.endpoint()
        || !reply["operation_outcome"].is_object()
    {
        return Err(io::Error::other("uncorrelated launch status"));
    }
    Ok(reply["operation_outcome"].clone())
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Choice {
    pub threads: Vec<String>,
    pub directory: String,
    pub modified_unix: Vec<i64>,
    pub has_original: bool,
    pub settings: bool,
    pub changed: bool,
    proof: String,
}

// Include in-place appends even when a writer has already closed the history.
pub(crate) fn history_stamp(stat: &std::fs::Metadata) -> Value {
    json!([
        stat.dev(),
        stat.ino(),
        stat.len(),
        stat.mtime(),
        stat.mtime_nsec()
    ])
}

impl Choice {
    pub(crate) fn select<'a>(
        options: &Value,
        directory: &Path,
        original: Option<(&'a str, &'a Path)>,
        opened: impl IntoIterator<Item = (&'a str, &'a Path)>,
        changed: bool,
        settings: bool,
        evidence: &Value,
    ) -> io::Result<String> {
        let mut threads = Vec::new();
        let mut modified_unix = Vec::new();
        let mut files = Vec::new();
        for (id, path) in original.into_iter().chain(opened) {
            let stat = path.symlink_metadata()?;
            if !stat.is_file() {
                return Err(io::Error::other("history changed during selection"));
            }
            threads.push(id.to_owned());
            modified_unix.push(stat.mtime());
            files.push(json!([id, history_stamp(&stat)]));
        }
        let proof = codex_receipt::hash(
            &json!([
                options["resume_from"],
                directory,
                original.is_some(),
                files,
                changed,
                settings,
                evidence
            ])
            .to_string(),
        );
        let choice = Self {
            threads,
            directory: directory.to_string_lossy().into_owned(),
            modified_unix,
            has_original: original.is_some(),
            settings,
            changed,
            proof,
        };
        if options.get("resume_choice").is_none() {
            return Err(io::Error::other(choice));
        }
        let answer = field(options, "resume_choice");
        choice
            .threads
            .iter()
            .find(|id| choice.answer(id) == answer)
            .cloned()
            .ok_or_else(|| io::Error::other("resume selection changed; reopen the stopped session"))
    }

    pub(crate) fn modified(&self, index: usize) -> String {
        jiff::Timestamp::from_second(self.modified_unix[index])
            .map(|at| at.strftime("%Y-%m-%d %H:%MZ").to_string())
            .unwrap_or_else(|_| "time unavailable".into())
    }

    pub(crate) fn answer(&self, id: &str) -> String {
        format!("{}:{id}", self.proof)
    }

    pub(crate) fn decode(value: &Value) -> io::Result<Self> {
        let choice: Self = serde_json::from_value(value.clone())?;
        if !super::guarded::valid_hash(&choice.proof)
            || choice.threads.is_empty()
            || !Path::new(&choice.directory).is_absolute()
            || choice.threads.len() != choice.modified_unix.len()
            || !choice.changed && (!choice.settings || choice.threads.len() != 1)
            || choice.threads.iter().any(|id| !claude::canonical_id(id))
        {
            return Err(io::Error::other("invalid resume selection"));
        }
        Ok(choice)
    }
}

impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.settings && self.changed {
            "Claude conversation changed and its project settings were not saved. Review both on the board."
        } else if self.settings {
            "Claude has no saved project settings. Confirm the current settings on the board."
        } else {
            "The conversation changed in the viewer. Select the intended thread on the board."
        })
    }
}

impl std::error::Error for Choice {}
