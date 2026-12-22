use super::{
    Job, Result, Spec, Template,
    calendar::{Rule, Zone},
    id, valid_id, validate_text,
};
use bbolt_rs::{
    Bolt, BucketApi, BucketRwApi, CursorApi, DbApi, DbRwAPI, TxApi, TxRwApi, TxRwRefApi,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const JOBS: &str = "jobs";
const REVISIONS: &str = "revisions";
const EVALUATED: &str = "evaluated";
const RUNS: &str = "occurrences";
const HISTORY: &str = "job_occurrences";
const ACTIVE: &str = "active_occurrences";
const TEMPLATES: &str = "templates";
const TEMPLATE_CREATES: &str = "template_create_receipts";
const NOT_FOUND: &str = "schedule record not found";
const ARCHIVED: &str = "schedule job is archived";
const CONFLICT: &str = "schedule job revision changed";
const ZERO: &str = "0001-01-01T00:00:00Z";
// Go bbolt v1.3.11 and bbolt-rs v1.3.10 share this per-value limit.
pub(super) const MAX_TEMPLATE_VALUE: usize = (1 << 31) - 2;

pub(super) struct Store {
    dir: PathBuf,
    pub host: PathBuf,
}

pub(super) enum TemplateTarget<'a> {
    Create(Option<&'a str>),
    Edit(&'a str, Option<Timestamp>),
}

enum TemplateReply<'a> {
    Local,
    Inline(&'a str),
    Upload(Instant),
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Occurrence {
    pub id: String,
    pub job_id: String,
    revision_id: String,
    request_hash: String,
    pub(super) spec: Spec,
    pub due_at: String,
    claimed_at: Timestamp,
    pub manual: bool,
    pub state: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_directory: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) attempts: Vec<Attempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<Completion>,
    #[serde(default = "zero_time")]
    pub projected_at: Timestamp,
    #[serde(default = "zero_time")]
    pub released_at: Timestamp,
    #[serde(default = "zero_time")]
    pub completed_at: Timestamp,
    /// Set before a finished worktree is removed, so an interrupted removal is recognized.
    #[serde(default = "zero_time", skip_serializing_if = "is_zero_time")]
    pub workspace_removal_started_at: Timestamp,
    /// The workspace path is history once this is set. Its branch was kept.
    #[serde(default = "zero_time", skip_serializing_if = "is_zero_time")]
    pub workspace_reclaimed_at: Timestamp,
    #[serde(flatten)]
    additional: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(crate) struct Completion {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(super) struct Attempt {
    pub id: String,
    pub agent: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub operation_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub completion_token_hash: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub prompt_started: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub prompt_delivered: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dispatch_started: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub workspace: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub state: String,
    pub started_at: Timestamp,
    pub updated_at: Timestamp,
    #[serde(flatten)]
    pub(super) additional: serde_json::Map<String, serde_json::Value>,
}

pub(super) fn zero_time() -> Timestamp {
    ZERO.parse().expect("valid zero time")
}

fn is_zero_time(at: &Timestamp) -> bool {
    *at == zero_time()
}

impl Occurrence {
    pub(crate) fn outcome_at(&self) -> Result<Timestamp> {
        let due = self.due_at.parse()?;
        Ok(self
            .attempts
            .iter()
            .map(|attempt| attempt.updated_at)
            .chain([due, self.claimed_at, self.completed_at])
            .max()
            .unwrap_or(due))
    }

    pub(crate) fn discord_notice_spec(&self) -> Option<&Spec> {
        let retrying = self.state == "blocked"
            && self.spec.allow_overlap
            && self
                .attempts
                .last()
                .is_some_and(|attempt| attempt.state == "workspace_busy");
        (!retrying
            && !self.spec.discord_installation.is_empty()
            && !self.spec.discord_channel.is_empty())
        .then_some(&self.spec)
    }

    pub(super) fn dispatch_pending(&self) -> bool {
        self.state == "queued"
            || self.state == "attention"
                && self
                    .attempts
                    .iter()
                    .any(|attempt| attempt.state == "unknown")
    }

    pub(crate) fn live_session(&self) -> Option<&str> {
        if !matches!(self.state.as_str(), "working" | "needs-input") {
            return None;
        }
        self.attempts
            .last()
            .filter(|attempt| !attempt.session_id.is_empty())
            .map(|attempt| attempt.session_id.as_str())
    }
}

impl Occurrence {
    fn new(
        job: &Job,
        due: String,
        instant: Timestamp,
        now: Timestamp,
        invocation: Option<&str>,
    ) -> Result<Self> {
        let mut run = Self {
            id: match invocation {
                Some(id) => id.into(),
                None => digest(format!("{}/{instant}", job.id)),
            },
            job_id: job.id.clone(),
            revision_id: job.revision_id.clone(),
            request_hash: String::new(),
            spec: job.spec.clone(),
            due_at: due,
            claimed_at: now,
            manual: invocation.is_some(),
            state: "queued".into(),
            detail: String::new(),
            additional: serde_json::Map::new(),
            workspace: String::new(),
            source_directory: String::new(),
            attempts: Vec::new(),
            completion: None,
            projected_at: zero_time(),
            released_at: zero_time(),
            completed_at: zero_time(),
            workspace_removal_started_at: zero_time(),
            workspace_reclaimed_at: zero_time(),
        };
        run.request_hash = run.hash()?;
        Ok(run)
    }

    fn hash(&self) -> Result<String> {
        #[derive(Serialize)]
        #[serde(rename_all = "PascalCase")]
        struct Input<'a> {
            #[serde(rename = "ID")]
            id: &'a str,
            #[serde(rename = "JobID")]
            job: &'a str,
            #[serde(rename = "RevisionID")]
            revision: &'a str,
            spec: &'a Spec,
            due_at: &'a str,
            claimed_at: Timestamp,
            manual: bool,
        }
        let data = serde_json::to_string(&Input {
            id: &self.id,
            job: &self.job_id,
            revision: &self.revision_id,
            spec: &self.spec,
            due_at: &self.due_at,
            claimed_at: self.claimed_at,
            manual: self.manual,
        })?;
        Ok(digest(go_json(data)))
    }

    fn preserves_identity(&self, next: &Self) -> bool {
        let stable = |a: &str, b: &str| a.is_empty() || a == b;
        let stable_time = |a: Timestamp, b: Timestamp| a == zero_time() || a == b;
        if self.attempts.len() > next.attempts.len()
            || !stable(&self.workspace, &next.workspace)
            || !stable(&self.source_directory, &next.source_directory)
            || !stable_time(self.completed_at, next.completed_at)
            || !stable_time(self.projected_at, next.projected_at)
            || !stable_time(self.released_at, next.released_at)
            || (self.completion.is_some() && self.completion != next.completion)
        {
            return false;
        }
        let mut ids = std::collections::BTreeSet::new();
        for (index, a) in next.attempts.iter().enumerate() {
            if !valid_id(&a.id) || !ids.insert(&a.id) {
                return false;
            }
            if let Some(b) = self.attempts.get(index)
                && (a.id != b.id
                    || a.agent != b.agent
                    || a.started_at != b.started_at
                    || !stable(&b.operation_id, &a.operation_id)
                    || !stable(&b.completion_token_hash, &a.completion_token_hash)
                    || !stable(&b.session_id, &a.session_id)
                    || !stable(&b.workspace, &a.workspace)
                    || (b.dispatch_started && !a.dispatch_started)
                    || (b.prompt_started && !a.prompt_started)
                    || (b.prompt_delivered && !a.prompt_delivered))
            {
                return false;
            }
        }
        true
    }

    pub(super) fn reserves(&self) -> bool {
        match self.state.as_str() {
            "queued" | "working" | "needs-input" => true,
            "attention" => self.attempts.last().is_some_and(|a| a.state == "unknown"),
            "ready" => self.released_at == zero_time(),
            _ => false,
        }
    }
}

struct Evaluation {
    cursor: Timestamp,
    job_id: String,
    zone: Option<String>,
    wall: Option<String>,
    run: Option<(Timestamp, Occurrence)>,
}

impl Store {
    pub fn open(root: &Path, host: &Path) -> Result<Self> {
        Self::open_inner(root, host, None)
    }

    pub(super) fn open_before(root: &Path, host: &Path, deadline: Instant) -> Result<Self> {
        Self::open_inner(root, host, Some(deadline))
    }

    fn open_inner(root: &Path, host: &Path, deadline: Option<Instant>) -> Result<Self> {
        require_time(deadline)?;
        let store = Self {
            dir: root.join("schedules"),
            host: host.into(),
        };
        crate::supervisor::runtime::private_dir(&store.dir)?;
        let _lock = store.lock_file("state.lock", libc::LOCK_EX, deadline)?;
        let path = store.dir.join("state.db");
        if private_file(&path, false)?.is_some() {
            let (pin, db) = catalog_reader(&path, deadline)?;
            let tx = db.begin()?;
            if [JOBS, REVISIONS, EVALUATED, RUNS, HISTORY, ACTIVE, TEMPLATES]
                .into_iter()
                .all(|name| tx.bucket(name).is_some())
            {
                return Ok(store);
            }
            if [JOBS, REVISIONS, EVALUATED, RUNS, HISTORY, ACTIVE]
                .into_iter()
                .any(|name| tx.bucket(name).is_none())
            {
                return Err("unrecognized schedule catalog buckets".into());
            }
            drop(tx);
            drop(db);
            drop(pin);
            initialize(&path, deadline)?;
        } else {
            // Publish a new catalog only after all buckets are durably committed.
            let temp = store
                .dir
                .join(format!(".catalog-{}", id(Timestamp::now())?));
            let result = initialize(&temp, deadline).and_then(|()| {
                require_time(deadline)?;
                std::fs::rename(&temp, &path).map_err(Into::into)
            });
            if result.is_err() {
                let _ = std::fs::remove_file(temp);
            }
            result?;
        }
        File::open(&store.dir)?.sync_all()?;
        Ok(store)
    }

    pub(super) fn existing(root: &Path, host: &Path) -> Result<Option<Self>> {
        let store = Self {
            dir: root.join("schedules"),
            host: host.into(),
        };
        let meta = match std::fs::symlink_metadata(&store.dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // SAFETY: geteuid has no arguments or side effects.
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err("schedule catalog directory is not private and owned by this user".into());
        }
        if private_file(&store.dir.join("state.db"), false)?.is_none() {
            return Ok(None);
        }
        private_file(&store.dir.join("state.lock"), false)?
            .ok_or("missing schedule catalog lock")?;
        Ok(Some(store))
    }

    pub fn dispatch_lock(&self) -> Result<File> {
        self.lock_file("dispatch.lock", libc::LOCK_EX, None)
    }

    fn lock(&self, mode: libc::c_int) -> Result<File> {
        self.lock_file("state.lock", mode, None)
    }

    fn lock_file(&self, name: &str, mode: libc::c_int, deadline: Option<Instant>) -> Result<File> {
        require_time(deadline)?;
        let lock = private_file(&self.dir.join(name), true)?.ok_or("missing schedule lock file")?;
        catalog_flock(&lock, mode, deadline)?;
        Ok(lock)
    }

    fn view<T>(&self, f: impl FnOnce(&dyn ReadBucket) -> Result<T>) -> Result<T> {
        let _lock = self.lock(libc::LOCK_SH)?;
        let path = self.dir.join("state.db");
        private_file(&path, false)?.ok_or("schedule database disappeared")?;
        let db = Bolt::open_ro(&path)?;
        let tx = db.begin()?;
        f(&tx)
    }

    fn write<T>(&self, f: impl FnOnce(&mut dyn WriteBucket) -> Result<T>) -> Result<T> {
        self.write_deciding(None, |tx| Ok((f(tx)?, true)))
    }

    fn write_deciding<T>(
        &self,
        deadline: Option<Instant>,
        f: impl FnOnce(&mut dyn WriteBucket) -> Result<(T, bool)>,
    ) -> Result<T> {
        let _lock = self.lock_file("state.lock", libc::LOCK_EX, deadline)?;
        let path = self.dir.join("state.db");
        private_file(&path, false)?.ok_or("schedule database disappeared")?;
        let (_pin, mut db) = catalog_writer(&path, deadline, false)?;
        let mut tx = db.begin_rw()?;
        require_time(deadline)?;
        let (result, commit) = f(&mut tx)?;
        if commit {
            require_time(deadline)?;
            tx.commit()?;
        }
        Ok(result)
    }

    pub fn jobs(&self) -> Result<Vec<Job>> {
        let mut jobs: Vec<Job> = self.view(|tx| records(tx, JOBS))?;
        jobs.sort_by(|a, b| a.spec.name.cmp(&b.spec.name).then_with(|| a.id.cmp(&b.id)));
        Ok(jobs)
    }

    pub fn job(&self, id: &str) -> Result<Job> {
        self.view(|tx| require(tx, JOBS, id))
    }

    pub fn create(&self, spec: Spec, now: Timestamp, draft: bool) -> Result<Job> {
        self.create_bound(spec, now, draft, None)
    }

    pub(super) fn create_bound(
        &self,
        mut spec: Spec,
        now: Timestamp,
        draft: bool,
        operation: Option<&str>,
    ) -> Result<Job> {
        spec.prepare(&self.host)?;
        if !draft {
            self.check_future(&spec, now)?;
        }
        let job = Job {
            id: operation.map_or_else(|| id(now), |operation| Ok(operation.to_owned()))?,
            revision_id: id(now)?,
            spec,
            state: if draft { "paused" } else { "active" }.into(),
            created_at: now,
            updated_at: now,
            lifecycle_generation: 0,
        };
        self.write(|tx| {
            if let Some(existing) = get::<Job>(tx, JOBS, &job.id)? {
                if operation.is_some() && job.spec == existing.spec && job.state == existing.state {
                    return Ok(existing);
                }
                return Err(
                    "automation creation operation already belongs to a different job".into(),
                );
            }
            self.set_revision(tx, &job, now)?;
            Ok(job)
        })
    }

    pub(super) fn creation_receipt(
        &self,
        operation: &str,
        spec: &Spec,
        state: &str,
    ) -> Result<Option<Job>> {
        self.view(|tx| match get::<Job>(tx, JOBS, operation)? {
            Some(job) if &job.spec == spec && job.state == state => Ok(Some(job)),
            Some(_) => {
                Err("automation creation operation already belongs to a different job".into())
            }
            None => Ok(None),
        })
    }

    pub fn edit(
        &self,
        job: &str,
        expected: Option<&str>,
        spec: Spec,
        now: Timestamp,
    ) -> Result<Job> {
        self.edit_bound(job, expected, spec, None, now)
    }

    pub(super) fn edit_bound(
        &self,
        job: &str,
        expected: Option<&str>,
        spec: Spec,
        transition: Option<(&str, u64, Timestamp, &str)>,
        now: Timestamp,
    ) -> Result<Job> {
        self.edit_to_revision(job, expected, spec, transition, None, now)
    }

    pub(super) fn edit_to_revision(
        &self,
        job: &str,
        expected: Option<&str>,
        mut spec: Spec,
        transition: Option<(&str, u64, Timestamp, &str)>,
        planned: Option<&str>,
        now: Timestamp,
    ) -> Result<Job> {
        spec.prepare(&self.host)?;
        self.write(|tx| {
            let mut job: Job = require(tx, JOBS, job)?;
            if job.state == "archived" {
                return Err(ARCHIVED.into());
            }
            if expected.is_some_and(|id| id != job.revision_id)
                || transition.is_some_and(|(state, generation, updated, _)| {
                    job.state != state
                        || job.lifecycle_generation != generation
                        || job.updated_at != updated
                })
            {
                return Err(CONFLICT.into());
            }
            if let Some(revision) = planned
                && tx.get_raw(REVISIONS, revision)?.is_some()
            {
                return Err("automation revision operation was already used".into());
            }
            let next_state = transition.map(|(_, _, _, state)| state);
            if next_state == Some("active") && job.state != "active"
                || next_state != Some("paused") && spec.calendar != job.spec.calendar
            {
                self.check_future(&spec, now)?;
            }
            if let Some(old) = self.evaluate(tx, &job, before(now)?, now, &mut None)? {
                let reason = (next_state == Some("paused") && job.state == "active")
                    .then_some("job was paused before this trigger was claimed");
                save_evaluation(tx, old, reason)?;
            }
            if let Some(state) = next_state
                && job.state != state
            {
                job.lifecycle_generation = job
                    .lifecycle_generation
                    .checked_add(1)
                    .ok_or("automation lifecycle generation exhausted")?;
                job.state = state.into();
            }
            job.spec = spec;
            job.revision_id = planned.map_or_else(|| id(now), |value| Ok(value.to_owned()))?;
            job.updated_at = now;
            self.set_revision(tx, &job, now)?;
            Ok(job)
        })
    }

    pub fn set_state(&self, id: &str, state: &str, now: Timestamp) -> Result<Job> {
        self.set_state_bound(id, state, None, now)
    }

    pub(super) fn set_state_bound(
        &self,
        id: &str,
        state: &str,
        expected: Option<(&str, &str, u64, Timestamp)>,
        now: Timestamp,
    ) -> Result<Job> {
        self.write(|tx| {
            let mut job: Job = require(tx, JOBS, id)?;
            if expected.is_some_and(|(revision, state, generation, updated)| {
                job.revision_id != revision
                    || job.state != state
                    || job.lifecycle_generation != generation
                    || job.updated_at != updated
            }) {
                return Err(CONFLICT.into());
            }
            if expected.is_some() && job.state == "paused" && state == "active" {
                return Err("open the paused automation and use Save and enable".into());
            }
            if job.state == state {
                return Ok(job);
            }
            if job.state == "archived" {
                return Err(ARCHIVED.into());
            }
            if let Some(old) = self.evaluate(tx, &job, before(now)?, now, &mut None)? {
                let reason = format!("job was {state} before this trigger was claimed");
                save_evaluation(tx, old, Some(&reason))?;
            }
            job.lifecycle_generation = job
                .lifecycle_generation
                .checked_add(1)
                .ok_or("automation lifecycle generation exhausted")?;
            job.state = state.into();
            job.updated_at = now;
            put(tx, JOBS, &job.id, &job)?;
            self.reset_cursor(tx, &job, now)?;
            Ok(job)
        })
    }

    pub(super) fn check_future(&self, spec: &Spec, now: Timestamp) -> Result<()> {
        Self::check_future_at(&self.host, spec, now)
    }

    pub(super) fn check_future_at(host: &Path, spec: &Spec, now: Timestamp) -> Result<()> {
        if Rule::compile(&spec.calendar, host)?
            .find(before(now)?, false)
            .is_none()
        {
            return Err("schedule has no future trigger".into());
        }
        Ok(())
    }

    fn set_revision(&self, tx: &mut dyn WriteBucket, job: &Job, now: Timestamp) -> Result<()> {
        put(tx, JOBS, &job.id, job)?;
        put(
            tx,
            REVISIONS,
            &job.revision_id,
            &serde_json::json!({
                "id":job.revision_id, "job_id":job.id, "spec":job.spec, "created_at":now,
            }),
        )?;
        self.reset_cursor(tx, job, now)
    }

    fn reset_cursor(&self, tx: &mut dyn WriteBucket, job: &Job, now: Timestamp) -> Result<()> {
        if job.spec.calendar.time_zone == "host" {
            let zone = super::calendar::Zone::host(&self.host)?.id;
            put(tx, EVALUATED, &format!("{}/zone", job.id), &zone)?;
        }
        put(tx, EVALUATED, &job.id, &before(now)?)
    }

    pub fn templates(&self) -> Result<Vec<Template>> {
        let mut list: Vec<Template> = self.view(|tx| records(tx, TEMPLATES))?;
        list.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(list)
    }

    pub fn template(&self, id: &str) -> Result<Template> {
        self.view(|tx| require(tx, TEMPLATES, id))
    }

    pub fn save_template(
        &self,
        existing: Option<&str>,
        name: String,
        prompt: String,
        now: Timestamp,
    ) -> Result<Template> {
        let target = existing.map_or(TemplateTarget::Create(None), |id| {
            TemplateTarget::Edit(id, None)
        });
        self.save_template_inner(target, name, prompt, TemplateReply::Local, now)
    }

    pub fn save_template_if_current(
        &self,
        target: TemplateTarget<'_>,
        name: String,
        prompt: String,
        endpoint_id: &str,
        now: Timestamp,
    ) -> Result<Template> {
        self.save_template_inner(
            target,
            name,
            prompt,
            TemplateReply::Inline(endpoint_id),
            now,
        )
    }

    pub(super) fn save_uploaded_template(
        &self,
        target: TemplateTarget<'_>,
        name: String,
        prompt: String,
        now: Timestamp,
        deadline: Instant,
    ) -> Result<Template> {
        self.save_template_inner(target, name, prompt, TemplateReply::Upload(deadline), now)
    }

    fn save_template_inner(
        &self,
        target: TemplateTarget<'_>,
        name: String,
        prompt: String,
        reply: TemplateReply<'_>,
        now: Timestamp,
    ) -> Result<Template> {
        validate_text(&name, &prompt)?;
        let deadline = match reply {
            TemplateReply::Upload(deadline) => Some(deadline),
            _ => None,
        };
        self.write_deciding(deadline, |tx| {
            let receipt = match target {
                TemplateTarget::Create(Some(id)) => {
                    let fingerprint = template_fingerprint(&name, &prompt)?;
                    require_time(deadline)?;
                    tx.ensure_bucket(TEMPLATE_CREATES)?;
                    if let Some(saved) = tx.get_raw(TEMPLATE_CREATES, id)? {
                        if saved != fingerprint.as_bytes() {
                            return Err(
                                "personal template ID already belongs to another request".into()
                            );
                        }
                        let current = match reply {
                            TemplateReply::Upload(_) => uploaded_record::<Template>(tx, id)?,
                            _ => get::<Template>(tx, TEMPLATES, id)?,
                        }
                        .ok_or("the previously saved personal template was deleted")?;
                        if current.name != name || current.prompt != prompt {
                            return Err("the previously saved personal template was edited".into());
                        }
                        if let TemplateReply::Inline(endpoint_id) = reply {
                            check_template_reply(&current, endpoint_id)?;
                        }
                        return Ok((current, false));
                    }
                    Some((id, fingerprint))
                }
                _ => None,
            };
            let mut template: Template = match target {
                TemplateTarget::Edit(id, expected_updated_at) => {
                    let template: Template = match reply {
                        TemplateReply::Upload(_) => {
                            // The old prompt can itself be a large Bolt value. Only its identity and times survive an edit.
                            let saved: TemplateTimes = uploaded_record(tx, id)?.ok_or(NOT_FOUND)?;
                            if saved.id != id {
                                return Err("personal template ID does not match its record".into());
                            }
                            Template {
                                id: saved.id,
                                name: String::new(),
                                prompt: String::new(),
                                created_at: saved.created_at,
                                updated_at: saved.updated_at,
                            }
                        }
                        _ => require(tx, TEMPLATES, id)?,
                    };
                    if expected_updated_at.is_some_and(|expected| expected != template.updated_at) {
                        return Err("personal template changed; refresh before editing".into());
                    }
                    template
                }
                TemplateTarget::Create(chosen) => {
                    let id = match chosen {
                        Some(id) => id.to_owned(),
                        None => id(now)?,
                    };
                    if tx.has_raw(TEMPLATES, &id)? {
                        return Err(
                            "personal template ID already belongs to another request".into()
                        );
                    }
                    Template {
                        id,
                        name: String::new(),
                        prompt: String::new(),
                        created_at: now,
                        updated_at: now,
                    }
                }
            };
            template.name = name;
            template.prompt = prompt;
            template.updated_at = now;
            if let TemplateReply::Inline(endpoint_id) = reply {
                check_template_reply(&template, endpoint_id)?;
            }
            if matches!(reply, TemplateReply::Upload(_)) {
                let size = template_size(
                    &template.id,
                    &template.name,
                    &template.prompt,
                    template.created_at,
                    template.updated_at,
                )?;
                let mut bytes = Vec::new();
                bytes.try_reserve_exact(size)?;
                template.serialize(&mut serde_json::Serializer::with_formatter(
                    &mut bytes,
                    GoTemplateJson,
                ))?;
                require_time(deadline)?;
                tx.put_raw(TEMPLATES, &template.id, &bytes)?;
            } else {
                put(tx, TEMPLATES, &template.id, &template)?;
            }
            if let Some((id, fingerprint)) = receipt {
                tx.put_raw(TEMPLATE_CREATES, id, fingerprint.as_bytes())?;
            }
            Ok((template, true))
        })
    }

    pub fn delete_template(&self, id: &str) -> Result<()> {
        self.delete_template_if_current(id, None)
    }

    pub fn delete_template_if_current(
        &self,
        id: &str,
        expected_updated_at: Option<Timestamp>,
    ) -> Result<()> {
        self.write(|tx| {
            let template: Template = require(tx, TEMPLATES, id)?;
            if expected_updated_at.is_some_and(|expected| expected != template.updated_at) {
                return Err("personal template changed; refresh before deleting".into());
            }
            tx.delete_raw(TEMPLATES, id)
        })
    }

    pub fn history(&self, job: &str) -> Result<Vec<Occurrence>> {
        let mut list: Vec<(Timestamp, Occurrence)> = self.view(|tx| {
            require::<Job>(tx, JOBS, job)?;
            let mut runs = Vec::new();
            tx.walk(HISTORY, Some(&format!("{job}/")), &mut |_, id| {
                let run: Occurrence = require(tx, RUNS, std::str::from_utf8(id)?)?;
                runs.push((run.due_at.parse()?, run));
                Ok(())
            })?;
            Ok(runs)
        })?;
        list.sort_by(|(at, a), (bt, b)| bt.cmp(at).then_with(|| a.id.cmp(&b.id)));
        Ok(list.into_iter().map(|(_, run)| run).collect())
    }

    pub(crate) fn recent_outcomes(root: &Path, since: Timestamp) -> Result<Vec<Occurrence>> {
        let Some(store) = Self::existing(root, Path::new("/etc/localtime"))? else {
            return Ok(Vec::new());
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let lock_path = store.dir.join("state.lock");
        let lock = private_file(&lock_path, false)?.ok_or("missing schedule catalog lock")?;
        catalog_flock(&lock, libc::LOCK_SH, Some(deadline))?;
        let path = store.dir.join("state.db");
        let (pin, db) = catalog_reader(&path, Some(deadline))?;
        let pin = pin.ok_or("missing pinned schedule catalog")?;
        let tx = db.begin()?;
        let mut runs = Vec::new();
        tx.walk(RUNS, None, &mut |key, value| {
            require_time(Some(deadline))?;
            let run: Occurrence = serde_json::from_slice(value)?;
            let at = run.outcome_at()?;
            if at >= since {
                if key != run.id.as_bytes() || run.hash()? != run.request_hash {
                    return Err(
                        "schedule outcome inputs do not match their immutable identity".into(),
                    );
                }
                runs.push((at, run));
            }
            Ok(())
        })?;
        runs.sort_by_key(|(at, _)| *at);
        require_same_bolt(&lock, &lock_path)?;
        require_same_bolt(&pin, &path)?;
        require_time(Some(deadline))?;
        Ok(runs.into_iter().map(|(_, run)| run).collect())
    }

    pub fn occurrence(&self, id: &str) -> Result<Occurrence> {
        self.view(|tx| require(tx, RUNS, id))
    }

    pub(super) fn runs(&self) -> Result<Vec<Occurrence>> {
        self.view(|tx| records(tx, RUNS))
    }

    pub fn active(&self) -> Result<Vec<Occurrence>> {
        let mut runs = self.view(|tx| {
            let mut runs = Vec::new();
            tx.walk(ACTIVE, None, &mut |key, _| {
                let run: Occurrence = require(tx, RUNS, std::str::from_utf8(key)?)?;
                runs.push((run.due_at.parse::<Timestamp>()?, run));
                Ok(())
            })?;
            Ok(runs)
        })?;
        runs.sort_by(|(at, a), (bt, b)| at.cmp(bt).then_with(|| a.id.cmp(&b.id)));
        Ok(runs.into_iter().map(|(_, run)| run).collect())
    }

    pub fn update(
        &self,
        id: &str,
        f: impl FnOnce(&mut Occurrence) -> Result<()>,
    ) -> Result<Occurrence> {
        self.write(|tx| {
            let before: Occurrence = require(tx, RUNS, id)?;
            let mut next = before.clone();
            f(&mut next)?;
            if next.request_hash != before.request_hash || next.hash()? != before.request_hash {
                return Err("schedule occurrence inputs are immutable".into());
            }
            if !before.preserves_identity(&next) {
                return Err("schedule execution identities are immutable".into());
            }
            if serde_json::to_vec(&before)? != serde_json::to_vec(&next)? {
                put_run(tx, &next)?;
            }
            Ok(next)
        })
    }

    pub fn claim_manual(&self, job: &str, invocation: &str, now: Timestamp) -> Result<Occurrence> {
        if !valid_id(invocation) {
            return Err("invalid schedule invocation ID".into());
        }
        self.write(|tx| self.claim_manual_tx(tx, job, invocation, now))
    }

    fn claim_manual_tx(
        &self,
        tx: &mut dyn WriteBucket,
        job: &str,
        invocation: &str,
        now: Timestamp,
    ) -> Result<Occurrence> {
        if let Some(existing) = get::<Occurrence>(tx, RUNS, invocation)? {
            if !existing.manual || existing.job_id != job {
                return Err(CONFLICT.into());
            }
            return Ok(existing);
        }
        let job: Job = require(tx, JOBS, job)?;
        if job.state == "archived" {
            return Err(ARCHIVED.into());
        }
        let due = if job.spec.calendar.time_zone == "host" {
            let zone = super::calendar::Zone::host(&self.host)?;
            go_wall(now, &zone)
        } else {
            now.to_string()
        };
        let mut run = Occurrence::new(&job, due, now, now, Some(invocation))?;
        check_overlap(tx, &mut run)?;
        put_run(tx, &run)?;
        Ok(run)
    }

    fn board_run_at(tx: &dyn ReadBucket, job: &str) -> Result<Option<Occurrence>> {
        let operation: Option<String> = get(tx, EVALUATED, &format!("{job}/board-manual"))?;
        operation
            .map(|id| {
                let run: Occurrence = require(tx, RUNS, &id)?;
                if !run.manual || run.job_id != job {
                    return Err("invalid board manual-run link".into());
                }
                Ok(run)
            })
            .transpose()
    }

    pub(super) fn board_run(&self, job: &str) -> Result<Option<Occurrence>> {
        self.view(|tx| Self::board_run_at(tx, job))
    }

    pub(super) fn claim_board_run(
        &self,
        job: &str,
        previous: Option<&str>,
        now: Timestamp,
    ) -> Result<Occurrence> {
        self.write(|tx| {
            let current = Self::board_run_at(tx, job)?;
            if let Some(previous) = previous {
                if !current
                    .as_ref()
                    .is_some_and(|run| run.id == previous && !run.dispatch_pending())
                {
                    return Err("automation run changed or is still pending; reopen the job".into());
                }
            } else if let Some(current) = current {
                return Ok(current);
            }
            let operation = id(now)?;
            let run = self.claim_manual_tx(tx, job, &operation, now)?;
            put(tx, EVALUATED, &format!("{job}/board-manual"), &operation)?;
            Ok(run)
        })
    }

    pub fn claim_due(&self, now: Timestamp) -> Result<Vec<Occurrence>> {
        let due = |tx: &dyn ReadBucket| -> Result<Vec<Evaluation>> {
            let mut list = Vec::new();
            let mut host = None;
            for job in records(tx, JOBS)? {
                if let Some(evaluation) = self.evaluate(tx, &job, now, now, &mut host)? {
                    list.push(evaluation);
                }
            }
            list.sort_by(|a, b| {
                a.cursor
                    .cmp(&b.cursor)
                    .then_with(|| a.job_id.cmp(&b.job_id))
            });
            Ok(list)
        };
        if self.view(due)?.is_empty() {
            return Ok(Vec::new());
        }
        self.write(|tx| {
            let mut claimed = Vec::new();
            for item in due(tx)? {
                if let Some(run) = save_evaluation(tx, item, None)?
                    && run.state != "missed"
                {
                    claimed.push(run);
                }
            }
            Ok(claimed)
        })
    }

    fn evaluate(
        &self,
        tx: &dyn ReadBucket,
        job: &Job,
        through: Timestamp,
        now: Timestamp,
        host: &mut Option<Zone>,
    ) -> Result<Option<Evaluation>> {
        if job.state != "active" {
            return Ok(None);
        }
        let mut from: Timestamp = require(tx, EVALUATED, &job.id)?;
        let minute = Timestamp::from_second(through.as_second().div_euclid(60) * 60)?;
        let mut cursor = None;
        if through < from {
            let rewind = before(minute)?.max(before(job.updated_at)?);
            if rewind < from {
                from = rewind;
                cursor = Some(from);
            }
        }
        let rule = Rule::compile_cached(&job.spec.calendar, &self.host, host)?;
        let mut zone = None;
        if let Some(active_zone) = &rule.zone.id {
            let old = get::<String>(tx, EVALUATED, &format!("{}/zone", job.id))?;
            if old.as_ref() != Some(active_zone) {
                from = from.max(before(minute)?);
                cursor = Some(from);
                zone = Some(active_zone.clone());
            }
        }
        let mut wall = None;
        let mut run = None;
        if let Some(at) = rule.find(through, true)
            && at > from
        {
            cursor = Some(at);
            let due = if rule.zone.id.is_some() {
                let local = at.to_zoned(rule.zone.tz.clone());
                wall = Some(format!(
                    "{}/wall/{}",
                    job.id,
                    local.strftime("%Y-%m-%dT%H:%M")
                ));
                go_wall(at, &rule.zone)
            } else {
                at.to_string()
            };
            run = Some((at, Occurrence::new(job, due, at, now, None)?));
        }
        Ok(cursor.map(|cursor| Evaluation {
            cursor,
            job_id: job.id.clone(),
            zone,
            wall,
            run,
        }))
    }
}

fn go_wall(at: Timestamp, zone: &super::calendar::Zone) -> String {
    let offset = zone.tz.to_offset(at).seconds();
    if offset == 0 {
        return at.to_string();
    }
    // Go retains the civil time, but RFC3339 marshaling truncates sub-minute offsets.
    let minutes = offset / 60;
    let absolute = minutes.abs();
    let sign = if minutes < 0 { '-' } else { '+' };
    let local = at.to_zoned(zone.tz.clone());
    format!(
        "{}{sign}{:02}:{:02}",
        local.strftime("%Y-%m-%dT%H:%M:%S%.f"),
        absolute / 60,
        absolute % 60
    )
}

fn before(at: Timestamp) -> Result<Timestamp> {
    Ok(Timestamp::from_nanosecond(at.as_nanosecond() - 1)?)
}

fn save_evaluation(
    tx: &mut dyn WriteBucket,
    item: Evaluation,
    skip: Option<&str>,
) -> Result<Option<Occurrence>> {
    put(tx, EVALUATED, &item.job_id, &item.cursor)?;
    if let Some(zone) = item.zone {
        put(tx, EVALUATED, &format!("{}/zone", item.job_id), &zone)?;
    }
    if let Some(wall) = item.wall {
        if tx.has_raw(EVALUATED, &wall)? {
            return Ok(None);
        }
        tx.put_raw(EVALUATED, &wall, &[1])?;
    }
    let Some((due, mut run)) = item.run else {
        return Ok(None);
    };
    if tx.has_raw(RUNS, &run.id)? {
        return Ok(None);
    }
    let age = run.claimed_at.as_nanosecond() - due.as_nanosecond();
    let grace = i128::from(run.spec.grace);
    let missed = skip.or_else(|| {
        ((grace == 0 && age >= 60_000_000_000) || (grace > 0 && age > grace))
            .then_some("latest trigger is outside the catch-up window")
    });
    if let Some(reason) = missed {
        run.state = "missed".into();
        run.detail = reason.into();
    } else {
        check_overlap(tx, &mut run)?;
    }
    put_run(tx, &run)?;
    Ok(Some(run))
}

fn check_overlap(tx: &dyn ReadBucket, run: &mut Occurrence) -> Result<()> {
    tx.walk(ACTIVE, None, &mut |key, _| {
        if run.state == "blocked" {
            return Ok(());
        }
        let other: Occurrence = require(tx, RUNS, std::str::from_utf8(key)?)?;
        if !other.reserves() {
            return Ok(());
        }
        let same_job =
            run.job_id == other.job_id && (!run.spec.allow_overlap || !other.spec.allow_overlap);
        let a = Path::new(&run.spec.directory);
        let b = Path::new(&other.spec.directory);
        let related_directory = !run.spec.allow_overlap
            && !other.spec.directory.is_empty()
            && (run.spec.workspace == "directory" || other.spec.workspace == "directory")
            && (a.starts_with(b) || b.starts_with(a));
        if same_job || related_directory {
            run.state = "blocked".into();
            run.detail = format!("overlap with active occurrence {}", other.id);
        }
        Ok(())
    })
}

fn put_run(tx: &mut dyn WriteBucket, run: &Occurrence) -> Result<()> {
    put(tx, RUNS, &run.id, run)?;
    tx.put_raw(
        HISTORY,
        &format!("{}/{}", run.job_id, run.id),
        run.id.as_bytes(),
    )?;
    let retry = run.state == "blocked"
        && run.spec.allow_overlap
        && run
            .attempts
            .last()
            .is_some_and(|a| a.state == "workspace_busy");
    if run.reserves() || retry || (run.state == "ready" && run.projected_at == zero_time()) {
        tx.put_raw(ACTIVE, &run.id, &[1])?;
    } else {
        tx.delete_raw(ACTIVE, &run.id)?;
    }
    Ok(())
}

pub(super) fn go_json(data: String) -> String {
    // Go's encoding/json escapes HTML and the JavaScript line separators.
    data.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub(super) fn digest(data: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn require_time(deadline: Option<Instant>) -> io::Result<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

fn catalog_flock(file: &File, mode: libc::c_int, deadline: Option<Instant>) -> io::Result<()> {
    let flags = mode | if deadline.is_some() { libc::LOCK_NB } else { 0 };
    loop {
        require_time(deadline)?;
        // SAFETY: the descriptor stays open for the advisory lock.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return require_time(deadline);
        }
        let error = io::Error::last_os_error();
        match (error.kind(), deadline) {
            (io::ErrorKind::Interrupted, _) => {}
            (io::ErrorKind::WouldBlock, Some(deadline)) => std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(10)),
            ),
            _ => return Err(error),
        }
    }
}

fn pinned_bolt_path(file: &File) -> PathBuf {
    let aliases = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    Path::new(aliases).join(file.as_raw_fd().to_string())
}

fn require_same_bolt(file: &File, path: &Path) -> io::Result<()> {
    let pinned = file.metadata()?;
    let current = std::fs::symlink_metadata(path)?;
    if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
        return Err(io::Error::other(
            "schedule database changed during lock acquisition",
        ));
    }
    Ok(())
}

fn open_pinned_bolt(file: &File) -> io::Result<Bolt> {
    Bolt::open(pinned_bolt_path(file)).map_err(io::Error::other)
}

fn catalog_reader(path: &Path, deadline: Option<Instant>) -> Result<(Option<File>, impl DbApi)> {
    if let Some(deadline) = deadline {
        let pin = private_file(path, false)?.ok_or("schedule database disappeared")?;
        catalog_flock(&pin, libc::LOCK_SH, Some(deadline))?;
        // Bolt takes another shared flock on this exact inode while the original stays pinned.
        let db = Bolt::open_ro(pinned_bolt_path(&pin))?;
        require_time(Some(deadline))?;
        return Ok((Some(pin), db));
    }
    Ok((None, Bolt::open_ro(path.to_path_buf())?))
}

// The pinned Bolt library always uses blocking flock when opening a writer.
// Schedule writers already share state.lock. Bound the remaining race with an independent raw Bolt opener.
static BOLT_OPENER: AtomicBool = AtomicBool::new(false);

struct BoltOpener;

impl Drop for BoltOpener {
    fn drop(&mut self) {
        BOLT_OPENER.store(false, Ordering::Release);
    }
}

fn catalog_writer(
    path: &Path,
    deadline: Option<Instant>,
    initialize: bool,
) -> Result<(Option<File>, Bolt)> {
    let Some(deadline) = deadline else {
        return Ok((None, Bolt::open(path)?));
    };
    require_time(Some(deadline))?;
    let pin = if initialize && !path.try_exists()? {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?
    } else {
        let pin = private_file_mode(path, true, false)?.ok_or("schedule database disappeared")?;
        if pin.metadata()?.len() == 0 {
            return Err("incomplete schedule database".into());
        }
        pin
    };
    catalog_flock(&pin, libc::LOCK_EX, Some(deadline))?;
    if cfg!(target_os = "macos") {
        // Darwin's /dev/fd duplicates the original open file description, including its flock.
        let db = open_pinned_bolt(&pin)?;
        require_time(Some(deadline))?;
        require_same_bolt(&pin, path)?;
        return Ok((Some(pin), db));
    }
    BOLT_OPENER
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .map_err(|_| io::Error::other("a schedule database opener is still waiting for Bolt"))?;
    let permit = BoltOpener;
    let (send, receive) = std::sync::mpsc::sync_channel(0);
    std::thread::Builder::new().spawn(move || {
        let opened = (|| {
            require_time(Some(deadline))?;
            // The Linux alias produces a new open file description, so Bolt must acquire its own lock.
            // SAFETY: this borrowed descriptor holds the preflight lock.
            if unsafe { libc::flock(pin.as_raw_fd(), libc::LOCK_UN) } != 0 {
                return Err(io::Error::last_os_error());
            }
            require_time(Some(deadline))?;
            let db = open_pinned_bolt(&pin)?;
            Ok((pin, db))
        })();
        drop(permit);
        // The opener has neither an upload buffer nor a transaction to begin after a timeout.
        let _ = send.send(opened);
    })?;
    let (pin, db) = receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut.into(),
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                io::Error::other("schedule database opener stopped")
            }
        })??;
    require_time(Some(deadline))?;
    require_same_bolt(&pin, path)?;
    Ok((Some(pin), db))
}

fn initialize(path: &Path, deadline: Option<Instant>) -> Result<()> {
    let (_pin, mut db) = catalog_writer(path, deadline, true)?;
    let mut tx = db.begin_rw()?;
    require_time(deadline)?;
    for bucket in [JOBS, REVISIONS, EVALUATED, RUNS, HISTORY, ACTIVE, TEMPLATES] {
        tx.create_bucket_if_not_exists(bucket)?;
    }
    require_time(deadline)?;
    tx.commit()?;
    Ok(())
}

fn check_template_reply(template: &Template, endpoint_id: &str) -> Result<()> {
    let reply = serde_json::json!({
        "op":"schedule_template_change", "template":template, "endpoint_id":endpoint_id,
    });
    if serde_json::to_vec(&reply)?.len() >= crate::ipc::wire::MAX_FRAME {
        return Err("personal template reply exceeds the owner socket frame limit".into());
    }
    Ok(())
}

pub(super) fn template_fingerprint(name: &str, prompt: &str) -> io::Result<String> {
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, &(name, prompt))?;
    Ok(format!("{:x}", digest.finalize()))
}

#[derive(Deserialize)]
struct TemplateTimes {
    id: String,
    #[serde(rename = "name")]
    _name: ExistingText,
    #[serde(rename = "prompt")]
    _prompt: ExistingText,
    created_at: Timestamp,
    updated_at: Timestamp,
}

struct ExistingText;

impl<'de> Deserialize<'de> for ExistingText {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_str(Self)
    }
}

impl serde::de::Visitor<'_> for ExistingText {
    type Value = ExistingText;

    fn expecting(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format.write_str("stored template text")
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> std::result::Result<Self, E> {
        Ok(self)
    }
}

fn uploaded_record<T: DeserializeOwned>(tx: &dyn ReadBucket, id: &str) -> Result<Option<T>> {
    let mut result = None;
    tx.walk(TEMPLATES, Some(id), &mut |key, value| {
        if key == id.as_bytes() {
            result = Some(serde_json::from_slice(value)?);
        }
        Ok(())
    })?;
    Ok(result)
}

#[derive(Default)]
pub(super) struct ByteCount(pub usize);

impl io::Write for ByteCount {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(data.len())
            .ok_or_else(|| io::Error::other("encoded size overflow"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct GoTemplateJson;

impl serde_json::ser::Formatter for GoTemplateJson {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        text: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (index, ch) in text.char_indices() {
            let escape = match ch {
                '<' => b"\\u003c",
                '>' => b"\\u003e",
                '&' => b"\\u0026",
                '\u{2028}' => b"\\u2028",
                '\u{2029}' => b"\\u2029",
                _ => continue,
            };
            writer.write_all(&text.as_bytes()[start..index])?;
            writer.write_all(escape)?;
            start = index + ch.len_utf8();
        }
        writer.write_all(&text.as_bytes()[start..])
    }
}

pub(super) fn template_size(
    id: &str,
    name: &str,
    prompt: &str,
    created_at: Timestamp,
    updated_at: Timestamp,
) -> io::Result<usize> {
    #[derive(Serialize)]
    struct BorrowedTemplate<'a> {
        id: &'a str,
        name: &'a str,
        prompt: &'a str,
        created_at: Timestamp,
        updated_at: Timestamp,
    }
    let mut count = ByteCount::default();
    BorrowedTemplate {
        id,
        name,
        prompt,
        created_at,
        updated_at,
    }
    .serialize(&mut serde_json::Serializer::with_formatter(
        &mut count,
        GoTemplateJson,
    ))?;
    if count.0 > MAX_TEMPLATE_VALUE {
        return Err(io::Error::other(
            "personal template exceeds the Go Bolt encoded value limit",
        ));
    }
    Ok(count.0)
}

fn private_file(path: &Path, create: bool) -> Result<Option<File>> {
    private_file_mode(path, create, create)
}

fn private_file_mode(path: &Path, write: bool, create: bool) -> Result<Option<File>> {
    let file = match OpenOptions::new()
        .read(true)
        .write(write)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    // The effective uid identifies the owner of the local scheduler state.
    if !meta.is_file()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(format!("schedule state file must be private: {}", path.display()).into());
    }
    Ok(Some(file))
}

type EntryVisitor<'a> = dyn FnMut(&[u8], &[u8]) -> Result<()> + 'a;

trait ReadBucket {
    fn get_raw(&self, bucket: &str, key: &str) -> Result<Option<Vec<u8>>>;
    fn has_raw(&self, bucket: &str, key: &str) -> Result<bool>;
    fn walk(&self, bucket: &str, prefix: Option<&str>, f: &mut EntryVisitor<'_>) -> Result<()>;
}

impl<'tx, T: TxApi<'tx>> ReadBucket for T {
    fn get_raw(&self, name: &str, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .bucket(name)
            .ok_or("missing schedule bucket")?
            .get(key)
            .map(<[u8]>::to_vec))
    }

    fn has_raw(&self, name: &str, key: &str) -> Result<bool> {
        Ok(self
            .bucket(name)
            .ok_or("missing schedule bucket")?
            .get(key)
            .is_some())
    }

    fn walk(&self, name: &str, prefix: Option<&str>, f: &mut EntryVisitor<'_>) -> Result<()> {
        let bucket = self.bucket(name).ok_or("missing schedule bucket")?;
        if let Some(prefix) = prefix {
            let mut cursor = bucket.cursor();
            let mut entry = cursor.seek(prefix);
            while let Some((key, value)) = entry {
                if !key.starts_with(prefix.as_bytes()) {
                    break;
                }
                f(key, value.ok_or("unexpected nested schedule bucket")?)?;
                entry = cursor.next();
            }
        } else {
            for (key, value) in bucket.iter_entries() {
                f(key, value)?;
            }
        }
        Ok(())
    }
}

trait WriteBucket: ReadBucket {
    fn ensure_bucket(&mut self, name: &str) -> Result<()>;
    fn put_raw(&mut self, bucket: &str, key: &str, value: &[u8]) -> Result<()>;
    fn delete_raw(&mut self, bucket: &str, key: &str) -> Result<()>;
}

impl<'tx, T: TxRwRefApi<'tx>> WriteBucket for T {
    fn ensure_bucket(&mut self, name: &str) -> Result<()> {
        self.create_bucket_if_not_exists(name)?;
        Ok(())
    }

    fn put_raw(&mut self, name: &str, key: &str, value: &[u8]) -> Result<()> {
        Ok(self
            .bucket_mut(name)
            .ok_or("missing schedule bucket")?
            .put(key, value)?)
    }

    fn delete_raw(&mut self, name: &str, key: &str) -> Result<()> {
        Ok(self
            .bucket_mut(name)
            .ok_or("missing schedule bucket")?
            .delete(key)?)
    }
}

fn records<T: DeserializeOwned>(tx: &dyn ReadBucket, name: &str) -> Result<Vec<T>> {
    let mut list = Vec::new();
    tx.walk(name, None, &mut |_, bytes| {
        list.push(serde_json::from_slice(bytes)?);
        Ok(())
    })?;
    Ok(list)
}

fn get<T: DeserializeOwned>(tx: &dyn ReadBucket, bucket: &str, key: &str) -> Result<Option<T>> {
    Ok(tx
        .get_raw(bucket, key)?
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?)
}

fn require<T: DeserializeOwned>(tx: &dyn ReadBucket, bucket: &str, key: &str) -> Result<T> {
    get(tx, bucket, key)?.ok_or_else(|| NOT_FOUND.into())
}

fn put(tx: &mut dyn WriteBucket, bucket: &str, key: &str, value: &impl Serialize) -> Result<()> {
    tx.put_raw(bucket, key, &serde_json::to_vec(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::{Calendar, Temp};
    use std::thread;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        sync::{Arc, Barrier},
    };

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn recent_outcomes_reads_owned_state_without_creating_or_writing() {
        let dir = Temp::new();
        let cutoff = ts("2026-11-30T00:00:00Z");
        assert!(Store::recent_outcomes(&dir.0, cutoff).unwrap().is_empty());
        assert!(!dir.0.join("schedules").exists());
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let now = ts("2026-11-28T00:00:00Z");
        let job = store.create(spec(&dir.0), now, true).unwrap();
        let due = now.to_string();
        store
            .write(|tx| {
                for (id, claimed, completed, attempt) in [
                    ("old", now, now, now),
                    ("recent-by-attempt", now, now, ts("2026-12-01T00:00:00Z")),
                    ("exact-cutoff", cutoff, now, now),
                    ("recent-by-completion", now, ts("2026-11-30T01:00:00Z"), now),
                ] {
                    let mut run = Occurrence::new(&job, due.clone(), now, claimed, Some(id))?;
                    run.completed_at = completed;
                    run.attempts.push(Attempt {
                        updated_at: attempt,
                        ..Attempt::default()
                    });
                    put(tx, RUNS, id, &run)?;
                }
                Ok(())
            })
            .unwrap();
        let path = store.dir.join("state.db");
        let before = fs::read(&path).unwrap();
        let runs = Store::recent_outcomes(&dir.0, cutoff).unwrap();
        assert_eq!(
            runs.iter().map(|run| run.id.as_str()).collect::<Vec<_>>(),
            ["exact-cutoff", "recent-by-completion", "recent-by-attempt"],
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let key = "exact-cutoff";
        store
            .write(|tx| {
                let mut run: Occurrence = require(tx, RUNS, key)?;
                run.spec.discord_installation = "different-install".into();
                run.spec.discord_channel = "999".into();
                put(tx, RUNS, key, &run)
            })
            .unwrap();
        assert!(Store::recent_outcomes(&dir.0, cutoff).is_err());
        let lock = store.dir.join("state.lock");
        fs::remove_file(&lock).unwrap();
        assert!(Store::recent_outcomes(&dir.0, cutoff).is_err());
        assert!(!lock.exists());
    }

    #[test]
    fn upload_open_expires_while_an_independent_bolt_writer_is_still_held() {
        let temp = Temp::new();
        let host = Path::new("/etc/localtime");
        let store = Store::open(&temp.0, host).unwrap();
        let path = store.dir.join("state.db");
        let before = fs::read(&path).unwrap();
        let other = Bolt::open(&path).unwrap();
        let error = Store::open_before(&temp.0, host, Instant::now() + Duration::from_millis(50))
            .err()
            .unwrap();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        drop(other);
        Store::open_before(&temp.0, host, Instant::now() + Duration::from_secs(2)).unwrap();
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn upload_writer_opens_the_pinned_go_inode_across_replacement_and_restore() {
        let temp = Temp::new();
        let host = Path::new("/etc/localtime");
        let store = Store::open(&temp.0, host).unwrap();
        let path = store.dir.join("state.db");
        let original = include_bytes!("../../tests/fixtures/schedule/go-catalog.db");
        fs::write(&path, original).unwrap();
        let pin = private_file_mode(&path, true, false).unwrap().unwrap();
        catalog_flock(
            &pin,
            libc::LOCK_EX,
            Some(Instant::now() + Duration::from_secs(1)),
        )
        .unwrap();
        require_same_bolt(&pin, &path).unwrap();

        let displaced = store.dir.join("displaced.db");
        let replacement = store.dir.join("replacement.db");
        fs::rename(&path, &displaced).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let db = open_pinned_bolt(&pin).unwrap();
        fs::rename(&path, &replacement).unwrap();
        fs::rename(&displaced, &path).unwrap();
        require_same_bolt(&pin, &path).unwrap();

        // Path checks before and after an ordinary reopen would both pass here. The wrong inode
        // would have been initialized, and the original Go template would be missing in that handle.
        assert!(
            fs::read(replacement).unwrap().is_empty(),
            "a pathname reopen initialized the replacement"
        );
        assert_eq!(fs::read(path).unwrap(), original);
        let tx = db.begin().unwrap();
        let templates: Vec<Template> = records(&tx, TEMPLATES).unwrap();
        assert_eq!(templates[0].prompt, "Copy me");
    }

    #[test]
    fn upload_rollback_rechecks_deadline_between_staging_and_commit() {
        let temp = Temp::new();
        let store = Store::open(&temp.0, Path::new("/etc/localtime")).unwrap();
        let path = store.dir.join("state.db");
        let before = fs::read(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut staged = false;
        let error = store
            .write_deciding(Some(deadline), |tx| {
                tx.put_raw(TEMPLATES, "staged", b"{}")?;
                staged = true;
                std::thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(1),
                );
                Ok(((), true))
            })
            .unwrap_err();
        assert!(staged);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(fs::read(path).unwrap(), before);
    }

    fn spec(dir: &Path) -> Spec {
        Spec {
            name: "Revision one".into(),
            prompt: "Inspect changes\nRésumé <yes> & results".into(),
            directory: dir.to_str().unwrap().into(),
            authority: "observe".into(),
            workspace: "directory".into(),
            agents: vec!["codex".into()],
            calendar: Calendar {
                kind: "cron".into(),
                time_zone: "UTC".into(),
                cron: "* * * * *".into(),
                ..Calendar::default()
            },
            allow_overlap: true,
            ..Spec::default()
        }
    }

    #[test]
    fn board_intent_reopens_pending_without_allocating_a_second_occurrence() {
        let dir = Temp::new();
        let now = ts("2026-01-01T10:00:01Z");
        let open = || Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let store = open();
        let job = store.create(spec(&dir.0), now, false).unwrap();
        let first = store.claim_board_run(&job.id, None, now).unwrap();
        assert!(first.dispatch_pending());
        drop(store);
        let reopened = open();
        assert_eq!(reopened.board_run(&job.id).unwrap().unwrap().id, first.id);
        assert_eq!(
            reopened.claim_board_run(&job.id, None, now).unwrap().id,
            first.id
        );
        assert!(
            reopened
                .claim_board_run(&job.id, Some(&first.id), now)
                .is_err()
        );
        assert_eq!(reopened.history(&job.id).unwrap().len(), 1);
    }

    #[test]
    fn lifecycle_compare_and_swap_rejects_aba_at_the_same_clock_instant() {
        let dir = Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let now = ts("2026-01-01T10:00:01Z");
        let job = store.create(spec(&dir.0), now, false).unwrap();
        let expected = Some((
            &*job.revision_id,
            &*job.state,
            job.lifecycle_generation,
            job.updated_at,
        ));
        store
            .set_state_bound(&job.id, "paused", expected, now)
            .unwrap();
        let resumed = store.set_state(&job.id, "active", now).unwrap();
        assert_eq!(resumed.revision_id, job.revision_id);
        assert_eq!(resumed.updated_at, job.updated_at);
        assert_eq!(resumed.lifecycle_generation, job.lifecycle_generation + 2);
        assert!(
            store
                .set_state_bound(&job.id, "paused", expected, now)
                .is_err()
        );
        assert_eq!(store.job(&job.id).unwrap().state, "active");
        let mut draft = job.spec.clone();
        draft.name = "Edited draft".into();
        let pause_edit = |generation, updated| Some(("active", generation, updated, "paused"));
        assert!(
            store
                .edit_bound(
                    &job.id,
                    Some(&job.revision_id),
                    draft.clone(),
                    pause_edit(job.lifecycle_generation, job.updated_at),
                    now
                )
                .is_err()
        );
        let unchanged = store.job(&job.id).unwrap();
        assert!(unchanged.spec == job.spec);
        assert_eq!(unchanged.revision_id, job.revision_id);
        assert_eq!(unchanged.lifecycle_generation, resumed.lifecycle_generation);
        let saved = store
            .edit_bound(
                &job.id,
                Some(&resumed.revision_id),
                draft,
                pause_edit(resumed.lifecycle_generation, resumed.updated_at),
                now,
            )
            .unwrap();
        assert_eq!(saved.spec.name, "Edited draft");
        assert_eq!(saved.state, "paused");
        assert_ne!(saved.revision_id, resumed.revision_id);
        assert_eq!(saved.lifecycle_generation, resumed.lifecycle_generation + 1);
    }

    #[test]
    fn automation_create_retry_keeps_one_job_and_refuses_changed_contents() {
        let dir = crate::schedule::Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let now = ts("2026-01-01T10:00:01Z");
        let operation = id(now).unwrap();
        let mut value = spec(&dir.0);
        let first = store
            .create_bound(value.clone(), now, true, Some(&operation))
            .unwrap();
        let retry = store
            .create_bound(value.clone(), now, true, Some(&operation))
            .unwrap();
        assert_eq!(first.revision_id, retry.revision_id);
        value.name = "changed payload".into();
        assert!(
            store
                .create_bound(value, now, true, Some(&operation))
                .is_err()
        );
        assert_eq!(store.jobs().unwrap().len(), 1);
    }

    #[test]
    fn competing_ticks_claim_once_with_rewind_and_latest_catch_up() {
        let dir = Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let job = store
            .create(spec(&dir.0), ts("2026-01-01T10:00:01Z"), false)
            .unwrap();
        let due = ts("2026-01-01T10:01:00Z");
        let barrier = Arc::new(Barrier::new(4));
        thread::scope(|threads| {
            let mut workers = Vec::new();
            for _ in 0..4 {
                let (dir, barrier) = (&dir.0, Arc::clone(&barrier));
                workers.push(threads.spawn(move || {
                    let store = Store::open(dir, Path::new("/etc/localtime")).unwrap();
                    barrier.wait();
                    store.claim_due(due).unwrap().len()
                }));
            }
            assert_eq!(
                workers
                    .into_iter()
                    .map(|t| t.join().unwrap())
                    .sum::<usize>(),
                1
            );
        });
        let reopened = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        assert!(reopened.claim_due(due).unwrap().is_empty());
        assert!(
            reopened
                .claim_due(ts("2026-01-01T10:00:48Z"))
                .unwrap()
                .is_empty()
        );
        assert!(reopened.claim_due(due).unwrap().is_empty());
        assert_eq!(
            reopened
                .claim_due(ts("2026-01-01T10:58:04Z"))
                .unwrap()
                .len(),
            1
        );
        let runs = reopened.history(&job.id).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].due_at, "2026-01-01T10:58:00Z");
        assert_eq!(runs[1].due_at, "2026-01-01T10:01:00Z");
    }

    #[test]
    fn manual_retry_survives_pause_archive_and_stale_revision() {
        let dir = Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let now = ts("2026-01-01T10:00:00Z");
        let mut spec = spec(&dir.0);
        spec.allow_overlap = false;
        let job = store.create(spec.clone(), now, true).unwrap();
        assert!(store.claim_due(now).unwrap().is_empty());
        let invocation = id(now).unwrap();
        let first = store.claim_manual(&job.id, &invocation, now).unwrap();
        assert_eq!(first.state, "queued");
        assert_eq!(
            store
                .claim_manual(&job.id, &id(now).unwrap(), now)
                .unwrap()
                .state,
            "blocked"
        );
        spec.name = "Revision two".into();
        let edited = store
            .edit(&job.id, Some(&job.revision_id), spec.clone(), now)
            .unwrap();
        assert!(
            matches!(store.edit(&job.id, Some(&job.revision_id), spec, now), Err(e) if e.to_string() == CONFLICT)
        );
        assert_eq!(edited.state, "paused");
        store.set_state(&job.id, "archived", now).unwrap();
        let replay = store
            .claim_manual(&job.id, &invocation, ts("2027-01-01T00:00:00Z"))
            .unwrap();
        assert_eq!(replay.request_hash, first.request_hash);
        assert_eq!(replay.revision_id, job.revision_id);
        assert_eq!(replay.spec.name, "Revision one");
        assert!(
            matches!(store.claim_manual(&job.id, &id(now).unwrap(), now), Err(e) if e.to_string() == ARCHIVED)
        );
    }

    #[test]
    fn host_zone_changes_preserve_the_first_wall_slot() {
        let dir = Temp::new();
        let copied = dir.0.join("zone");
        let timezone = |name: &str| {
            // Copy a TZif file, leaving the workstation's timezone untouched.
            fs::copy(Path::new("/usr/share/zoneinfo").join(name), &copied).unwrap();
        };
        timezone("Europe/Zurich");
        let store = Store::open(&dir.0, &copied).unwrap();
        let mut spec = spec(&dir.0);
        spec.calendar.kind = "daily".into();
        spec.calendar.time_zone = "host".into();
        spec.calendar.time = "12:00".into();
        let job = store
            .create(spec, ts("2026-01-01T10:00:00Z"), false)
            .unwrap();
        let first = store.claim_due(ts("2026-01-01T11:00:00Z")).unwrap();
        assert_eq!(first[0].due_at, "2026-01-01T12:00:00+01:00");
        timezone("Europe/London");
        assert!(
            store
                .claim_due(ts("2026-01-01T12:00:00Z"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.history(&job.id).unwrap().len(), 1);
        assert_eq!(
            store.claim_due(ts("2026-01-02T12:00:00Z")).unwrap().len(),
            1
        );
    }

    #[test]
    fn historical_subminute_offset_keeps_exact_claim_identity() {
        let at = ts("1900-01-01T00:00:00.000000003Z");
        let zone = super::super::calendar::Zone {
            id: Some("fixture".into()),
            tz: jiff::tz::Offset::from_seconds(1172).unwrap().to_time_zone(),
        };
        assert_eq!(go_wall(at, &zone), "1900-01-01T00:19:32.000000003+00:19");
        let dir = Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let job = store.create(spec(&dir.0), at, true).unwrap();
        let run = Occurrence::new(&job, go_wall(at, &zone), at, at, None).unwrap();
        assert_eq!(
            run.id,
            digest(format!("{}/1900-01-01T00:00:00.000000003Z", job.id))
        );
    }

    #[test]
    fn historical_go_catalog_retains_completion_and_hash() {
        let dir = Temp::new();
        let state = dir.0.join("schedules");
        crate::supervisor::runtime::private_dir(&state).unwrap();
        let path = state.join("state.db");
        let fixture = include_bytes!("../../tests/fixtures/schedule/go-catalog.db");
        let mut db = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut db, fixture).unwrap();
        drop(db);

        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let job = store.jobs().unwrap().pop().unwrap();
        let before = store.history(&job.id).unwrap().pop().unwrap();
        assert_eq!(before.request_hash, before.hash().unwrap());
        assert_eq!(before.state, "ready");
        assert_eq!(
            before.completion.as_ref().unwrap().summary,
            "Fixture retained"
        );
        assert_eq!(before.attempts[0].session_id, "fixture-session");
        let template = store.templates().unwrap().pop().unwrap();
        assert!(valid_id(&template.id));
        assert_eq!(template.name, "Existing template");
        assert_eq!(template.prompt, "Copy me");
        assert_eq!(template.created_at, ts("2026-11-01T05:00:00Z"));
        assert_eq!(template.updated_at, template.created_at);
        assert_eq!(store.template(&template.id).unwrap().prompt, "Copy me");
        assert_eq!(fs::read(&path).unwrap(), fixture);

        let now = ts("2026-11-01T05:30:10.000000001Z");
        store.claim_due(now).unwrap();
        let reopened = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let history = reopened.history(&job.id).unwrap();
        assert_eq!(history[0].due_at, "2026-11-01T05:30:00Z");
        assert_eq!(history[0].claimed_at, now);
        assert_eq!(history[1].request_hash, before.request_hash);
        assert_eq!(history[1].completion, before.completion);
        assert_eq!(
            history[1].attempts[0].operation_id,
            before.attempts[0].operation_id
        );
    }

    #[test]
    fn schedule_notice_target_is_optional_and_frozen_in_claimed_occurrences() {
        let dir = Temp::new();
        let now = ts("2026-01-01T10:00:01Z");
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let unset = spec(&dir.0);
        let serialized = serde_json::to_value(&unset).unwrap();
        assert!(serialized.get("discord_installation").is_none());
        assert!(serialized.get("discord_channel").is_none());
        for (installation, channel, error) in [
            ("connector", "", "channel must be"),
            ("connector", "0", "channel must be"),
            ("connector", "012", "channel must be"),
            ("connector", "18446744073709551616", "channel must be"),
            ("", "12", "installation must be"),
            ("a b", "12", "installation must be"),
            ("résumé", "12", "installation must be"),
        ] {
            let mut spec = unset.clone();
            spec.discord_installation = installation.into();
            spec.discord_channel = channel.into();
            let Err(rejected) = store.create(spec, now, true) else {
                panic!("accepted invalid target {installation:?}/{channel:?}");
            };
            assert!(rejected.to_string().contains(error));
        }
        let mut target = unset;
        target.discord_installation = "connector".into();
        target.discord_channel = "18446744073709551615".into();
        let job = store.create(target, now, false).unwrap();
        let run = store.claim_manual(&job.id, &id(now).unwrap(), now).unwrap();
        let mut changed = job.spec.clone();
        changed.discord_channel = "99".into();
        store
            .edit(&job.id, Some(&job.revision_id), changed, now)
            .unwrap();
        let saved = store.occurrence(&run.id).unwrap();
        assert_eq!(saved.spec.discord_installation, "connector");
        assert_eq!(saved.spec.discord_channel, "18446744073709551615");
        assert_eq!(saved.hash().unwrap(), run.request_hash);
        assert_eq!(store.job(&job.id).unwrap().spec.discord_channel, "99");
    }

    #[test]
    fn idle_claims_leave_large_archived_history_unread() {
        let dir = Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        let now = ts("2026-01-01T10:00:00Z");
        let job = store.create(spec(&dir.0), now, true).unwrap();
        store
            .write(|tx| {
                for index in 0..1200 {
                    let when = Timestamp::from_second(now.as_second() - i64::from(index))?;
                    let mut run = Occurrence::new(&job, when.to_string(), when, now, None)?;
                    run.state = "incomplete".into();
                    put_run(tx, &run)?;
                }
                Ok(())
            })
            .unwrap();
        store.set_state(&job.id, "archived", now).unwrap();
        assert_eq!(store.history(&job.id).unwrap().len(), 1200);
        let started = std::time::Instant::now();
        for _ in 0..20 {
            assert!(store.active().unwrap().is_empty());
            assert!(store.claim_due(now).unwrap().is_empty());
        }
        eprintln!(
            "20 idle claim and active-index reads with 1200 terminal rows: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn catalog_rejects_insecure_state_file() {
        let dir = Temp::new();
        let store = Store::open(&dir.0, Path::new("/etc/localtime")).unwrap();
        fs::set_permissions(
            store.dir.join("state.db"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(matches!(store.jobs(), Err(e) if e.to_string().contains("must be private")));
    }
}
