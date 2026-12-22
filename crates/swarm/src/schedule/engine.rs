use super::{
    Result, id,
    store::{Attempt, Completion, Occurrence, Store, digest, zero_time},
    worker::Binding,
    workspace,
};
use jiff::Timestamp;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};
use subtle::ConstantTimeEq;

const STARTUP_REJECTED: &str = "Worker rejected startup before the opening prompt. Worker stop verified; check the provider login and installation.";
const QUOTA: &str = "Provider usage limit reached; worker stop verified.";
const OPENING_PROMPT_DEADLINE_SECONDS: i128 = 10 * 60;

pub(crate) struct Launch<'a> {
    pub run_id: &'a str,
    pub attempt_id: &'a str,
    pub operation_id: &'a str,
    pub token: &'a str,
    pub agent: &'a str,
    pub authority: &'a str,
    pub name: &'a str,
    pub workspace: &'a str,
    pub prompt: &'a str,
}

pub(crate) enum LaunchOutcome {
    Started(String),
    Refused(String),
    Busy(String),
    Unknown(String),
}

#[derive(Clone, Copy)]
pub(crate) enum WorkerState {
    Running,
    NeedsInput,
    Quota,
    QuotaStopped,
    Stopped,
    StartupRefused,
    Unknown,
}

pub(crate) trait Backend {
    /// The route must bind the supplied occurrence, attempt and exact authority before releasing a worker.
    fn launch(&self, launch: Launch<'_>) -> LaunchOutcome;
    /// Lookup the accepted operation without launching. Absence is not proof of refusal.
    fn reconcile(&self, operation: &str) -> Option<String>;
    /// Return evidence for this exact worker and attempt. A vanished PID is not verified stop.
    fn session(&self, session: &str, attempt: &str) -> Option<WorkerState>;
    fn stop(&self, session: &str, attempt: &str) -> Result<()>;
    fn reap_completed(&self, session: &str, attempt: &str) -> Result<()>;
    fn workspace_available(&self, path: &str) -> Result<bool>;
    /// The backend invokes begin only at its final authorized native-write boundary.
    fn send_prompt(
        &self,
        session: &str,
        attempt: &str,
        text: &str,
        begin: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()>;
    /// Evidence must come from a completed assistant message in the same bound native chat and run.
    fn closing_matches(&self, session: &str, attempt: &str, summary: &str) -> bool;
    /// Proves the bound worker is idle right now, under the same checks that authorize a reap.
    fn completed_idle(&self, session: &str, attempt: &str) -> bool;
    /// Projection is idempotent, verified against the bound session, including after a lost response.
    fn project(&self, session: &str, attempt: &str) -> Result<()>;
    fn handoff(&self, session: &str, attempt: &str) -> String;
}

pub(crate) struct Engine<B> {
    store: Store,
    state: PathBuf,
    backend: B,
}

#[derive(Debug)]
struct Changed;
impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("scheduled occurrence changed")
    }
}
impl std::error::Error for Changed {}

impl<B: Backend> Engine<B> {
    pub(crate) fn open(state: &Path, host: &Path, backend: B) -> Result<Self> {
        let store = Store::open(state, host)?;
        Ok(Self {
            store,
            state: fs::canonicalize(state)?,
            backend,
        })
    }

    pub(crate) fn tick(&self, now: Timestamp) -> Result<()> {
        let _dispatch = self.store.dispatch_lock()?;
        let mut errors = Vec::new();
        let mut reconciled = BTreeSet::new();
        // A verified exit can free the slot before claim persists overlap.
        for run in self.store.active()? {
            if run.state != "ready" && run.completion.is_none() {
                continue;
            }
            reconciled.insert(run.id.clone());
            if let Err(err) = self.reconcile_completion(&run, now)
                && !err.is::<Changed>()
            {
                errors.push(format!("run {}: {err}", run.id));
            }
        }
        for run in self
            .store
            .claim_due(now)
            .and_then(|_| self.store.active())
            .unwrap_or_else(|err| {
                errors.push(err.to_string());
                Vec::new()
            })
        {
            if !reconciled.contains(&run.id)
                && let Err(err) = self.advance(&run, now)
                && !err.is::<Changed>()
            {
                errors.push(format!("run {}: {err}", run.id));
            }
        }
        if !errors.is_empty() {
            return Err(errors.join("\n").into());
        }
        Ok(())
    }

    fn reconcile_completion(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        if run.state != "ready" {
            self.advance(run, now)?;
        }
        let current = self.store.occurrence(&run.id)?;
        if current.state != "ready" {
            return Ok(());
        }
        self.project(&current, now)?;
        let current = self.store.occurrence(&run.id)?;
        if current.spec.calendar.kind == "once"
            || current.state != "ready"
            || current.completed_at == zero_time()
            || current.projected_at == zero_time()
            || current.released_at != zero_time()
            || current
                .completion
                .as_ref()
                .is_none_or(|report| report.summary.trim().is_empty())
        {
            return Ok(());
        }
        if let Some(attempt) = current.attempts.last()
            && attempt.state == "complete"
            && !attempt.session_id.is_empty()
            && matches!(
                self.backend.session(&attempt.session_id, &attempt.id),
                Some(WorkerState::Running | WorkerState::Quota)
            )
        {
            self.backend
                .reap_completed(&attempt.session_id, &attempt.id)?;
            self.project(&current, now)?;
        }
        Ok(())
    }

    pub(crate) fn require_release(&self, session: &str, binding: &Binding) -> Result<()> {
        for run in self.store.active()? {
            if run.id == binding.run_id
                && run.spec.calendar.kind != "once"
                && run.released_at == zero_time()
                && run.reserves()
                && run.attempts.last().is_some_and(|attempt| {
                    attempt.id == binding.attempt_id
                        && (attempt.session_id.is_empty() || attempt.session_id == session)
                })
            {
                return Err("recurring worker still owns its reservation; stop it and let the scheduler record its exit before deleting".into());
            }
        }
        Ok(())
    }

    pub(crate) fn run(&self, job: &str, invocation: &str, now: Timestamp) -> Result<String> {
        let _dispatch = self.store.dispatch_lock()?;
        let run = self.store.claim_manual(job, invocation, now)?;
        self.dispatch_manual(&run, now)?;
        Ok(run.id)
    }

    pub(crate) fn board_run(
        &self,
        job: &str,
        query: super::catalog::Manual,
        now: Timestamp,
    ) -> Result<Option<super::catalog::RunState>> {
        let run = match query {
            super::catalog::Manual::Status => self.store.board_run(job)?,
            super::catalog::Manual::Run { previous } => {
                let _dispatch = self.store.dispatch_lock()?;
                let run = self.store.claim_board_run(job, previous.as_deref(), now)?;
                self.dispatch_manual(&run, now)?;
                self.store.board_run(job)?
            }
        };
        Ok(run.map(|run| super::catalog::RunState {
            pending: run.dispatch_pending(),
            id: run.id,
            state: run.state,
        }))
    }

    fn dispatch_manual(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        if run.state == "queued"
            && run
                .attempts
                .iter()
                .all(|attempt| attempt.state == "rejected")
            && let Err(error) = self.dispatch(run, now)
            && !error.is::<Changed>()
        {
            return Err(error);
        }
        Ok(())
    }

    fn advance(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        match run.state.as_str() {
            "attention" => self.recover(run, now),
            "working" | "needs-input" => self.observe(run, now),
            "queued" | "blocked" => {
                let due = run.due_at.parse::<Timestamp>()?;
                let age = now.as_nanosecond() - due.as_nanosecond();
                let grace = i128::from(run.spec.grace);
                if !run.manual
                    && used_routes(run) == 0
                    && ((grace == 0 && age >= 60_000_000_000) || (grace > 0 && age > grace))
                {
                    return self.mark(&run.id, "missed", "Trigger expired before safe dispatch.");
                }
                self.dispatch(run, now)
            }
            _ => Ok(()),
        }
    }

    fn observe(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        let Some(attempt) = run.attempts.last() else {
            return self.mark(
                &run.id,
                "attention",
                "Worker state is missing its execution attempt.",
            );
        };
        if attempt.state == "dispatching" {
            return if let Some(session) = self.backend.reconcile(&attempt.operation_id) {
                self.transition(run, "working", "running", Some(&session), "", now)
            } else {
                self.transition(
                    run,
                    "attention",
                    "unknown",
                    None,
                    "Launch outcome unknown. Inspect the daemon session before re-running.",
                    now,
                )
            };
        }
        let Some(worker) = self.backend.session(&attempt.session_id, &attempt.id) else {
            return self.transition(
                run,
                "attention",
                "unknown",
                None,
                "Worker session is unavailable. Inspect the saved workspace and session history.",
                now,
            );
        };
        if attempt.state == "stopping" {
            return self.stop(run, worker, now);
        }
        if let Some(report) = &run.completion {
            if self.settled(&attempt.session_id, &attempt.id, report) {
                return self.finalize(run, None, now);
            }
            if stopped(worker) {
                return self.transition(run, "incomplete", "stopped", None,
                    "Completion was received, but the worker exited before its closing chat message could be verified.", now);
            }
            if run.state != "needs-input" && elapsed(now, attempt.updated_at, 5 * 60) {
                return self.transition(run, "needs-input", &attempt.state, None,
                    "Completion was received, but the worker is not verifiably idle. Check its chat, then stop the worker to release the job. Typing in the chat turns off automatic release.", now);
            }
            return Ok(());
        }
        match worker {
            WorkerState::Quota | WorkerState::QuotaStopped => {
                let next = self.change(run, |current, attempt| {
                    attempt.state = "stopping".into();
                    attempt.updated_at = now;
                    current.state = "working".into();
                    current.detail =
                        "Provider usage limit reached. Verifying that the worker stopped.".into();
                    Ok(())
                })?;
                self.stop(&next, worker, now)
            }
            WorkerState::StartupRefused if !attempt.prompt_started => {
                self.fallback(run, STARTUP_REJECTED, now)
            }
            WorkerState::Stopped | WorkerState::StartupRefused => self.transition(
                run,
                "incomplete",
                "stopped",
                None,
                if attempt.prompt_started {
                    "Worker exited without a completion receipt; the workspace was kept."
                } else {
                    "The opening prompt was never delivered, so the worker was stopped; the workspace was kept."
                },
                now,
            ),
            WorkerState::Unknown => self.transition(
                run,
                "attention",
                "unknown",
                None,
                "Worker disappeared without a verified stop or completion receipt.",
                now,
            ),
            WorkerState::Running | WorkerState::NeedsInput
                if !attempt.prompt_started
                    && elapsed(now, attempt.started_at, OPENING_PROMPT_DEADLINE_SECONDS) =>
            {
                let _ = self.backend.stop(&attempt.session_id, &attempt.id);
                Ok(())
            }
            WorkerState::NeedsInput => self.transition(
                run,
                "needs-input",
                &attempt.state,
                None,
                "Open the worker chat to continue.",
                now,
            ),
            WorkerState::Running if !attempt.prompt_delivered => self.deliver(run, now),
            WorkerState::Running if run.state != "working" => {
                self.transition(run, "working", &attempt.state, None, "", now)
            }
            WorkerState::Running => Ok(()),
        }
    }

    fn deliver(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        let attempt = run.attempts.last().ok_or(Changed)?;
        let unknown = |current: &Occurrence| {
            self.transition(current, "attention", "unknown", None,
            "Opening prompt delivery outcome unknown. Inspect the worker chat before sending anything again.", now)
        };
        if attempt.prompt_started {
            return unknown(run);
        }
        let prompt = worker_prompt(run, &self.backend);
        if !super::worker::prompt_fits(&prompt, true) {
            return self.transition(
                run,
                "attention",
                "unknown",
                None,
                "The scheduled opening prompt exceeds the native frame limit.",
                now,
            );
        }
        let mut begun = None;
        let send = self
            .backend
            .send_prompt(&attempt.session_id, &attempt.id, &prompt, &mut || {
                if begun.is_some() {
                    return Err(Changed.into());
                }
                begun = Some(self.change(run, |_, attempt| {
                    attempt.prompt_started = true;
                    Ok(())
                })?);
                Ok(())
            });
        if let Some(begun) = begun {
            if send.is_err() {
                return unknown(&begun);
            }
            self.store.update(&begun.id, |current| {
                let live = current.attempts.last_mut().ok_or(Changed)?;
                if live.id != attempt.id || !live.prompt_started {
                    return Err(Changed.into());
                }
                live.prompt_delivered = true;
                if current.completion.is_none() {
                    current.state = "working".into();
                    current.detail.clear();
                }
                Ok(())
            })?;
        } else if elapsed(now, attempt.started_at, 2 * 60) {
            self.transition(run, "needs-input", &attempt.state, None,
                "The private composer is not available. Open the worker chat and check its login and workspace trust.", now)?;
        }
        Ok(())
    }

    fn recover(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        let Some(a) = run.attempts.last().filter(|a| a.state == "unknown") else {
            return Ok(());
        };
        let recovered;
        let session = if a.session_id.is_empty() {
            let Some(identity) = self.backend.reconcile(&a.operation_id) else {
                return Ok(());
            };
            recovered = identity;
            recovered.as_str()
        } else {
            a.session_id.as_str()
        };
        let Some(worker) = self.backend.session(session, &a.id) else {
            return Ok(());
        };
        if let Some(receipt) = &run.completion
            && self.settled(session, &a.id, receipt)
        {
            return self.finalize(run, Some(session), now);
        }
        if stopped(worker) {
            return self.transition(run, "incomplete", "stopped", Some(session),
                "Worker stop was verified after an uncertain outcome. The workspace and history were kept.", now);
        }
        if a.session_id.is_empty()
            && matches!(
                worker,
                WorkerState::Running | WorkerState::NeedsInput | WorkerState::Quota
            )
        {
            self.transition(run, "working", "running", Some(session), "", now)?;
        }
        Ok(())
    }

    fn stop(&self, run: &Occurrence, state: WorkerState, now: Timestamp) -> Result<()> {
        let a = run.attempts.last().ok_or(Changed)?;
        if stopped(state) {
            return self.fallback(run, QUOTA, now);
        }
        if now.as_nanosecond() - a.updated_at.as_nanosecond() > 120_000_000_000 {
            return self.transition(
                run,
                "attention",
                "unknown",
                None,
                "Could not verify worker stop. Inspect the previous session before continuing.",
                now,
            );
        }
        if !matches!(state, WorkerState::Unknown) {
            let _ = self.backend.stop(&a.session_id, &a.id);
        }
        Ok(())
    }

    fn fallback(&self, run: &Occurrence, reason: &str, now: Timestamp) -> Result<()> {
        self.transition(run, "queued", "stopped", None, reason, now)?;
        self.dispatch(&self.store.occurrence(&run.id)?, now)
    }

    fn dispatch(&self, initial: &Occurrence, now: Timestamp) -> Result<()> {
        let mut run = initial.clone();
        if run.workspace.is_empty() {
            let Some(reserved) = self.reserve_workspace(&run)? else {
                return Ok(());
            };
            run = reserved;
        }
        if run.state == "blocked" && !self.workspace_available(&run)? {
            return Ok(());
        }
        if let Err(e) = workspace::ensure(&self.state, &run) {
            return self.mark(&run.id, "attention", &e.to_string());
        }
        for i in used_routes(&run)..run.spec.agents.len() {
            let mut entropy = [0u8; 32];
            File::open("/dev/urandom")?.read_exact(&mut entropy)?;
            let token: String = entropy.iter().map(|b| format!("{b:02x}")).collect();
            let agent = run.spec.agents[i].clone();
            let attempt = Attempt {
                id: id(now)?,
                operation_id: format!("schedule:{}", id(now)?),
                completion_token_hash: digest(&token),
                dispatch_started: true,
                state: "dispatching".into(),
                agent,
                workspace: run.workspace.clone(),
                started_at: now,
                updated_at: now,
                ..Attempt::default()
            };
            run = self.store.update(&run.id, |current| {
                if current.attempts.len() != run.attempts.len()
                    || !matches!(current.state.as_str(), "queued" | "blocked")
                {
                    return Err(Changed.into());
                }
                current.state = "working".into();
                current.detail.clear();
                current.attempts.push(attempt.clone());
                Ok(())
            })?;
            let prompt = worker_prompt(&run, &self.backend);
            let outcome = self.backend.launch(Launch {
                run_id: &run.id,
                attempt_id: &attempt.id,
                operation_id: &attempt.operation_id,
                token: &token,
                agent: &attempt.agent,
                authority: &run.spec.authority,
                name: &run.spec.name,
                workspace: &run.workspace,
                prompt: &prompt,
            });
            let redact = |error: String| scrub(error, &[&token, &run.spec.prompt]);
            match outcome {
                LaunchOutcome::Started(session) if !session.is_empty() => {
                    return self.transition(&run, "working", "running", Some(&session), "", now);
                }
                LaunchOutcome::Refused(reason) => {
                    self.transition(&run, "queued", "rejected", None, &redact(reason), now)?;
                    run = self.store.occurrence(&run.id)?;
                }
                LaunchOutcome::Busy(reason) => {
                    return self.transition(
                        &run,
                        "blocked",
                        "workspace_busy",
                        None,
                        &redact(reason),
                        now,
                    );
                }
                unknown => {
                    if let Some(session) = self.backend.reconcile(&attempt.operation_id) {
                        return self.transition(
                            &run,
                            "working",
                            "running",
                            Some(&session),
                            "",
                            now,
                        );
                    }
                    let reason = match unknown {
                        LaunchOutcome::Unknown(reason) => redact(reason),
                        _ => String::new(),
                    };
                    return self.transition(&run, "attention", "unknown", None,
                        &format!("Launch outcome unknown. Inspect the daemon session before re-running. {reason}"), now);
                }
            }
        }
        self.mark(
            &run.id,
            "exhausted",
            "All configured agents were refused or reached a verified usage limit.",
        )
    }

    fn reserve_workspace(&self, original: &Occurrence) -> Result<Option<Occurrence>> {
        let isolate = original.spec.workspace == "worktree";
        let (source, work) = match workspace::describe(&self.state, original, isolate) {
            Ok(pair) => pair,
            Err(e) => {
                self.mark(&original.id, "attention", &e.to_string())?;
                return Ok(None);
            }
        };
        let mut run = original.clone();
        run.source_directory = source;
        run.workspace = work;
        let mut available = self.workspace_available(&run)?;
        if !available
            && !isolate
            && run.spec.allow_overlap
            && let Ok((_, isolated)) = workspace::describe(&self.state, &run, true)
        {
            run.workspace = isolated;
            available = self.workspace_available(&run)?;
        }
        if !available {
            self.mark(&run.id, "blocked", &format!(
                "Workspace {} overlaps another Swarm session or occurrence. Choose a dedicated checkout for isolation, or wait until it is free.",
                run.source_directory
            ))?;
            return Ok(None);
        }
        Ok(Some(self.store.update(&run.id, |current| {
            current.workspace = run.workspace;
            current.source_directory = run.source_directory;
            Ok(())
        })?))
    }

    fn workspace_available(&self, run: &Occurrence) -> Result<bool> {
        if !self.backend.workspace_available(&run.workspace)? {
            return Ok(false);
        }
        for other in self.store.active()? {
            if other.id == run.id || other.workspace.is_empty() || !other.reserves() {
                continue;
            }
            let exclusive = other.job_id == run.job_id
                && other.state != "ready"
                && (!run.spec.allow_overlap || !other.spec.allow_overlap);
            if exclusive
                || workspace::overlaps(Path::new(&run.workspace), Path::new(&other.workspace))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn complete(
        &self,
        run_id: &str,
        attempt_id: &str,
        session: &str,
        token: &str,
        mut report: Completion,
        now: Timestamp,
    ) -> Result<()> {
        report.summary = report.summary.trim().to_owned();
        if report.summary.is_empty()
            || report.summary.len() > 4096
            || report.links.len() > 16
            || token.len() != 64
        {
            return Err("invalid completion summary, links, or attempt credential".into());
        }
        if report
            .links
            .iter()
            .any(|link| link.trim().is_empty() || link.len() > 1024)
        {
            return Err("invalid completion artifact link".into());
        }
        let token_hash = digest(token);
        let saved = self.store.update(run_id, |run| {
            let a = run
                .attempts
                .last_mut()
                .ok_or("no active automation attempt")?;
            if a.id != attempt_id
                || !bool::from(
                    a.completion_token_hash
                        .as_bytes()
                        .ct_eq(token_hash.as_bytes()),
                )
            {
                return Err(
                    "completion credential did not match the active automation attempt".into(),
                );
            }
            if a.session_id != session || session.is_empty() {
                return Err("completion came from a different worker session".into());
            }
            if let Some(previous) = &run.completion {
                if previous == &report {
                    return Ok(());
                }
                return Err("a different completion receipt is already recorded".into());
            }
            if a.state != "running" || !a.prompt_started {
                return Err("this automation attempt is no longer eligible to complete".into());
            }
            if self.backend.session(session, attempt_id).is_none() {
                return Err("completion came from an unbound worker session".into());
            }
            a.updated_at = now;
            run.state = "working".into();
            run.completion = Some(report.clone());
            run.detail = "Completion received. Waiting for the closing chat message.".into();
            Ok(())
        })?;
        if saved.state != "ready"
            && self
                .backend
                .closing_matches(session, attempt_id, &report.summary)
            && let Err(err) = self.finalize(&saved, Some(session), now)
            && !err.is::<Changed>()
        {
            return Err(err);
        }
        Ok(())
    }

    /// The receipt is authenticated when saved. It settles once the closing message repeats it, or
    /// once the worker is idle, since that message can arrive in a later turn or be worded freely.
    fn settled(&self, session: &str, attempt: &str, report: &Completion) -> bool {
        self.backend
            .closing_matches(session, attempt, &report.summary)
            || self.backend.completed_idle(session, attempt)
    }

    fn finalize(&self, run: &Occurrence, session: Option<&str>, now: Timestamp) -> Result<()> {
        let saved = self.change(run, |current, a| {
            if current.completion.is_none() {
                return Err(Changed.into());
            }
            if current.state != "ready" {
                if let Some(session) = session {
                    a.session_id = session.into();
                }
                a.state = "complete".into();
                a.updated_at = now;
                current.state = "ready".into();
                current.completed_at = now;
                current.detail.clear();
            }
            Ok(())
        })?;
        let _ = self.project(&saved, now);
        Ok(())
    }

    fn project(&self, run: &Occurrence, now: Timestamp) -> Result<()> {
        let a = run
            .attempts
            .last()
            .ok_or("completion has no worker attempt")?;
        let Some(worker) = self.backend.session(&a.session_id, &a.id) else {
            return Ok(());
        };
        let projected = run.projected_at == zero_time();
        let released = run.released_at == zero_time() && stopped(worker);
        if projected {
            self.backend.project(&a.session_id, &a.id)?;
        }
        if projected || released {
            self.change(run, |current, _| {
                if current.state != "ready" {
                    return Err(Changed.into());
                }
                if projected && current.projected_at == zero_time() {
                    current.projected_at = now;
                }
                if released && current.released_at == zero_time() {
                    current.released_at = now;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn mark(&self, id: &str, state: &str, detail: &str) -> Result<()> {
        self.store.update(id, |current| {
            current.state = state.into();
            current.detail = detail.into();
            Ok(())
        })?;
        Ok(())
    }

    fn change(
        &self,
        run: &Occurrence,
        f: impl FnOnce(&mut Occurrence, &mut Attempt) -> Result<()>,
    ) -> Result<Occurrence> {
        let old = run.attempts.last().ok_or(Changed)?;
        self.store.update(&run.id, |current| {
            let mut a = current.attempts.pop().ok_or(Changed)?;
            if old.id != a.id
                || old.state != a.state
                || (run.completion.is_none() && current.completion.is_some())
            {
                return Err(Changed.into());
            }
            f(current, &mut a)?;
            current.attempts.push(a);
            Ok(())
        })
    }

    fn transition(
        &self,
        run: &Occurrence,
        state: &str,
        attempt_state: &str,
        session: Option<&str>,
        detail: &str,
        now: Timestamp,
    ) -> Result<()> {
        // Repeated polls must not turn an unchanged input request into a new outcome.
        if state == "needs-input" && run.state == state && run.detail == detail {
            return Ok(());
        }
        self.change(run, |current, a| {
            a.state = attempt_state.into();
            a.detail = detail.into();
            a.updated_at = now;
            if let Some(session) = session {
                a.session_id = session.into();
            }
            current.state = state.into();
            current.detail = detail.into();
            Ok(())
        })?;
        Ok(())
    }
}

fn stopped(state: WorkerState) -> bool {
    matches!(
        state,
        WorkerState::Stopped | WorkerState::StartupRefused | WorkerState::QuotaStopped
    )
}

fn elapsed(now: Timestamp, since: Timestamp, seconds: i128) -> bool {
    now.as_nanosecond() - since.as_nanosecond() >= seconds * 1_000_000_000
}

fn used_routes(run: &Occurrence) -> usize {
    run.attempts
        .iter()
        .filter(|a| a.state != "workspace_busy")
        .count()
}

fn scrub(mut text: String, secrets: &[&str]) -> String {
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret, "[redacted]");
    }
    let mut chars = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut output: String = chars.by_ref().take(400).collect();
    if chars.next().is_some() {
        output.push('…');
    }
    output
}

fn worker_prompt(run: &Occurrence, backend: &impl Backend) -> String {
    let mut prompt = format!(
        "Scheduled automation from Swarm\n\n{}\n\nOnce the requested work is complete, record completion with the scheduled completion tool if it is available. Otherwise, call the local completion command from this session: \"$SWARM_SCHEDULE_BIN\" schedule complete --summary 'your summary'. Use --link once per artifact if needed. After the receipt succeeds, send a concise final assistant message with the result, current state, and any artifact links. Include the receipt summary verbatim in that closing message.",
        run.spec.prompt
    );
    if let Some(a) = run
        .attempts
        .iter()
        .rev()
        .skip(1)
        .find(|a| a.state == "stopped" && a.detail != STARTUP_REJECTED)
    {
        prompt.push_str(&format!("\n\nA previous {} worker reached a provider usage limit and was verified stopped. It used this same workspace. Inspect the changes and verify any prior external actions before continuing. Preserve existing work. Previous Swarm session: {}.{}",
            a.agent, a.session_id, backend.handoff(&a.session_id, &a.id)));
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::{Calendar, Spec, Temp};
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        panic::{AssertUnwindSafe, catch_unwind},
        process::Command,
    };

    struct Started {
        agent: String,
        attempt: String,
        operation: String,
        session: String,
        token: String,
        cwd: String,
        state: WorkerState,
    }

    #[derive(Default)]
    struct Fixture {
        launches: RefCell<Vec<Started>>,
        prompts: RefCell<Vec<String>>,
        refused: RefCell<Vec<String>>,
        stops: Cell<usize>,
        reaps: Cell<usize>,
        reap_error: Cell<bool>,
        reap_exits: Cell<bool>,
        prompt_unavailable: Cell<bool>,
        crash_after_start: Cell<bool>,
        crash_after_prompt: Cell<bool>,
        fail_project: Cell<bool>,
        project_calls: Cell<usize>,
        projected: RefCell<BTreeMap<String, String>>,
        closing: RefCell<BTreeMap<String, (String, String)>>,
        idle: RefCell<Option<(String, String)>>,
        turn_after_proof: Cell<bool>,
    }

    impl Backend for &Fixture {
        fn launch(&self, launch: Launch<'_>) -> LaunchOutcome {
            assert!(!launch.run_id.is_empty() && !launch.name.is_empty());
            assert_eq!(launch.authority, "agent-default");
            let mut starts = self.launches.borrow_mut();
            let session = format!("fixture-{}", starts.len());
            starts.push(Started {
                agent: launch.agent.into(),
                attempt: launch.attempt_id.into(),
                operation: launch.operation_id.into(),
                session: session.clone(),
                token: launch.token.into(),
                cwd: launch.workspace.into(),
                state: WorkerState::Running,
            });
            if self.crash_after_start.replace(false) {
                panic!("injected crash after worker start and before catalog reply");
            }
            if self
                .refused
                .borrow()
                .iter()
                .any(|agent| agent == launch.agent)
            {
                starts.pop();
                return LaunchOutcome::Refused(format!(
                    "fixture refused {}\n{}",
                    launch.agent, launch.token
                ));
            }
            LaunchOutcome::Started(session)
        }

        fn reconcile(&self, operation: &str) -> Option<String> {
            self.launches
                .borrow()
                .iter()
                .find(|a| a.operation == operation)
                .map(|a| a.session.clone())
        }

        fn session(&self, session: &str, attempt: &str) -> Option<WorkerState> {
            self.launches
                .borrow()
                .iter()
                .find(|a| a.session == session && a.attempt == attempt)
                .map(|a| a.state)
        }

        fn stop(&self, session: &str, attempt: &str) -> Result<()> {
            assert!(self.session(session, attempt).is_some());
            self.stops.set(self.stops.get() + 1);
            Ok(())
        }

        fn reap_completed(&self, session: &str, attempt: &str) -> Result<()> {
            assert!(self.session(session, attempt).is_some());
            self.reaps.set(self.reaps.get() + 1);
            if self.reap_error.get() {
                return Err("fixture lost termination reply".into());
            }
            // The shim checks idle again before it stops the worker.
            let turn_running = self.turn_after_proof.get() && self.idle.borrow().is_none();
            if self.reap_exits.get() && !turn_running {
                self.launches
                    .borrow_mut()
                    .iter_mut()
                    .find(|a| a.session == session && a.attempt == attempt)
                    .unwrap()
                    .state = WorkerState::Stopped;
            }
            Ok(())
        }

        fn workspace_available(&self, _: &str) -> Result<bool> {
            Ok(true)
        }

        fn send_prompt(
            &self,
            session: &str,
            attempt: &str,
            text: &str,
            begin: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            assert!(self.session(session, attempt).is_some());
            if self.prompt_unavailable.get() {
                return Err("fixture private composer unavailable".into());
            }
            begin()?;
            self.prompts.borrow_mut().push(text.into());
            if self.crash_after_prompt.replace(false) {
                panic!(
                    "injected crash after native prompt and before orchestration acknowledgement"
                );
            }
            Ok(())
        }

        fn closing_matches(&self, session: &str, attempt: &str, summary: &str) -> bool {
            self.closing
                .borrow()
                .get(session)
                .is_some_and(|(a, body)| a == attempt && body.contains(summary))
        }

        fn completed_idle(&self, session: &str, attempt: &str) -> bool {
            let proven = self
                .idle
                .borrow()
                .as_ref()
                .is_some_and(|(s, a)| s == session && a == attempt);
            if proven && self.turn_after_proof.get() {
                *self.idle.borrow_mut() = None;
            }
            proven
        }

        fn project(&self, session: &str, attempt: &str) -> Result<()> {
            self.project_calls.set(self.project_calls.get() + 1);
            self.projected
                .borrow_mut()
                .insert(session.into(), attempt.into());
            if self.fail_project.get() {
                return Err("fixture lost projection reply".into());
            }
            Ok(())
        }

        fn handoff(&self, _: &str, _: &str) -> String {
            " Keep fixture.txt.".into()
        }
    }

    fn scenario(
        dir: &Temp,
        engine: &Engine<&Fixture>,
        now: Timestamp,
        workspace: &str,
    ) -> JobAndId {
        let checkout = dir.0.join("repo");
        fs::create_dir_all(&checkout).unwrap();
        if workspace == "worktree" {
            for args in [
                vec!["init", "--quiet"],
                vec![
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@invalid.example",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "commit",
                    "--allow-empty",
                    "-qm",
                    "fixture",
                ],
            ] {
                let status = Command::new("git")
                    .args(args)
                    .current_dir(&checkout)
                    .status()
                    .unwrap();
                assert!(status.success());
            }
        }
        let job = engine
            .store
            .create(
                Spec {
                    name: "Fixture".into(),
                    prompt: "Retain fixture evidence".into(),
                    directory: checkout.to_str().unwrap().into(),
                    authority: "agent-default".into(),
                    workspace: workspace.into(),
                    agents: vec!["codex".into(), "claude".into()],
                    calendar: Calendar {
                        kind: "cron".into(),
                        time_zone: "UTC".into(),
                        cron: "* * * * *".into(),
                        ..Default::default()
                    },
                    allow_overlap: true,
                    ..Default::default()
                },
                now,
                true,
            )
            .unwrap();
        JobAndId {
            job: job.id,
            invocation: id(now).unwrap(),
        }
    }

    struct JobAndId {
        job: String,
        invocation: String,
    }

    #[test]
    fn quota_fallback_requires_stop_and_first_receipt_requires_final_proof() {
        let dir = Temp::new();
        let state = dir.0.join("state");
        let host = Path::new("/etc/localtime");
        let backend = Fixture::default();
        let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
        let engine = Engine::open(&state, host, &backend).unwrap();
        let ids = scenario(&dir, &engine, now, "worktree");
        let run = engine.run(&ids.job, &ids.invocation, now).unwrap();
        assert_eq!(engine.run(&ids.job, &ids.invocation, now).unwrap(), run);
        engine.tick(now).unwrap();
        {
            let mut calls = backend.launches.borrow_mut();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].agent, "codex");
            fs::write(Path::new(&calls[0].cwd).join("fixture.txt"), "untouched").unwrap();
            calls[0].state = WorkerState::Quota;
        }
        engine.tick(now).unwrap();
        assert_eq!(backend.stops.get(), 1);
        assert_eq!(backend.launches.borrow().len(), 1);
        backend.launches.borrow_mut()[0].state = WorkerState::Stopped;
        engine.tick(now).unwrap();
        engine.tick(now).unwrap();
        let calls = backend.launches.borrow();
        assert_eq!(calls.len(), 2);
        let (first, next) = (&calls[0], &calls[1]);
        assert_eq!(next.agent, "claude");
        assert_eq!(first.cwd, next.cwd);
        assert_eq!(
            fs::read_to_string(Path::new(&next.cwd).join("fixture.txt")).unwrap(),
            "untouched"
        );
        assert!(backend.prompts.borrow()[1].contains("Previous Swarm session: fixture-0."));
        let report = Completion {
            summary: "Artifact ready".into(),
            links: vec!["file:fixture.txt".into()],
        };
        assert!(
            engine
                .complete(
                    &run,
                    &first.attempt,
                    &first.session,
                    &first.token,
                    report.clone(),
                    now
                )
                .is_err()
        );
        assert!(
            engine
                .complete(
                    &run,
                    &next.attempt,
                    &first.session,
                    &next.token,
                    report.clone(),
                    now
                )
                .is_err()
        );
        engine
            .complete(
                &run,
                &next.attempt,
                &next.session,
                &next.token,
                report.clone(),
                now,
            )
            .unwrap();
        assert!(
            engine
                .complete(
                    &run,
                    &next.attempt,
                    &next.session,
                    &next.token,
                    Completion {
                        summary: "Changed".into(),
                        links: vec![]
                    },
                    now
                )
                .is_err()
        );
        assert_eq!(engine.store.occurrence(&run).unwrap().state, "working");
        backend.closing.borrow_mut().insert(
            next.session.clone(),
            (first.attempt.clone(), report.summary.clone()),
        );
        engine.tick(now).unwrap();
        assert_eq!(engine.store.occurrence(&run).unwrap().state, "working");
        backend.closing.borrow_mut().insert(
            next.session.clone(),
            (next.attempt.clone(), report.summary.clone()),
        );
        backend.fail_project.set(true);
        assert!(
            engine
                .tick(now)
                .unwrap_err()
                .to_string()
                .contains("lost projection reply")
        );
        assert_eq!(engine.store.occurrence(&run).unwrap().state, "ready");
        assert_eq!(
            engine.store.occurrence(&run).unwrap().projected_at,
            zero_time()
        );
        assert_eq!(backend.project_calls.get(), 2);
        assert_eq!(backend.reaps.get(), 0);
        assert!(engine.store.active().unwrap()[0].reserves());
        drop(calls);
        drop(engine);

        let engine = Engine::open(&state, host, &backend).unwrap();
        backend.fail_project.set(false);
        backend.launches.borrow_mut()[1].state = WorkerState::Stopped;
        engine.tick(now).unwrap();
        let ready = engine.store.occurrence(&run).unwrap();
        assert_eq!(ready.released_at, now);
        assert_eq!(ready.projected_at, now);
        assert_eq!(backend.project_calls.get(), 3);
        assert_eq!(backend.projected.borrow().len(), 1);
        assert!(engine.store.active().unwrap().is_empty());
        assert_eq!(backend.launches.borrow().len(), 2);
    }

    #[test]
    fn recovered_completion_releases_before_the_next_due_claim() {
        let dir = Temp::new();
        let state = dir.0.join("state");
        let host = Path::new("/etc/localtime");
        let backend = Fixture::default();
        let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
        let due: Timestamp = "2026-01-01T12:01:00Z".parse().unwrap();
        let next: Timestamp = "2026-01-01T12:02:00Z".parse().unwrap();
        let engine = Engine::open(&state, host, &backend).unwrap();
        let ids = scenario(&dir, &engine, now, "directory");
        let mut spec = engine.store.job(&ids.job).unwrap().spec;
        spec.allow_overlap = false;
        engine.store.edit(&ids.job, None, spec, now).unwrap();
        engine.store.set_state(&ids.job, "active", now).unwrap();
        engine.tick(due).unwrap();
        engine.tick(due).unwrap();
        let run = engine.store.active().unwrap().remove(0);
        {
            let launches = backend.launches.borrow();
            let worker = &launches[0];
            engine
                .complete(
                    &run.id,
                    &worker.attempt,
                    &worker.session,
                    &worker.token,
                    Completion {
                        summary: "Artifact ready".into(),
                        links: vec![],
                    },
                    due,
                )
                .unwrap();
            backend.closing.borrow_mut().insert(
                worker.session.clone(),
                (worker.attempt.clone(), "Artifact ready".into()),
            );
        }
        assert_eq!(engine.store.occurrence(&run.id).unwrap().state, "working");
        drop(engine);
        let engine = Engine::open(&state, host, &backend).unwrap();
        backend.reap_exits.set(true);
        engine.tick(next).unwrap();
        assert_eq!(backend.reaps.get(), 1);
        assert_eq!(engine.store.occurrence(&run.id).unwrap().released_at, next);
        assert_eq!(
            backend.launches.borrow().len(),
            2,
            "due successor must dispatch"
        );
    }

    #[test]
    fn saved_receipt_releases_an_idle_worker_without_a_matching_closing_message() {
        // A run already parked by the earlier rule must recover too.
        for parked in ["", "needs-input", "attention"] {
            let dir = Temp::new();
            let backend = Fixture::default();
            let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
            let later = now.checked_add(jiff::Span::new().minutes(6)).unwrap();
            let engine =
                Engine::open(&dir.0.join("state"), Path::new("/etc/localtime"), &backend).unwrap();
            let ids = scenario(&dir, &engine, now, "directory");
            let run = engine.run(&ids.job, &ids.invocation, now).unwrap();
            engine.tick(now).unwrap();
            let (session, attempt, token) = {
                let launches = backend.launches.borrow();
                let worker = &launches[0];
                (
                    worker.session.clone(),
                    worker.attempt.clone(),
                    worker.token.clone(),
                )
            };
            let worker = (session.clone(), attempt.clone());

            // Idle without a receipt is not completion.
            *backend.idle.borrow_mut() = Some(worker.clone());
            engine.tick(now).unwrap();
            assert_eq!(engine.store.occurrence(&run).unwrap().state, "working");
            assert_eq!(backend.reaps.get(), 0);

            // A busy worker, or proof for another attempt, leaves the receipt waiting.
            *backend.idle.borrow_mut() = Some((session.clone(), "another-attempt".into()));
            let report = Completion {
                summary: "Artifact ready".into(),
                links: vec![],
            };
            engine
                .complete(&run, &attempt, &session, &token, report, now)
                .unwrap();
            engine.tick(now).unwrap();
            assert_eq!(engine.store.occurrence(&run).unwrap().state, "working");
            if parked == "needs-input" {
                engine.tick(later).unwrap();
            } else if parked == "attention" {
                let current = engine.store.occurrence(&run).unwrap();
                engine
                    .transition(&current, "attention", "unknown", None, "fixture", now)
                    .unwrap();
                engine.tick(later).unwrap();
            }
            let waiting = engine.store.occurrence(&run).unwrap();
            assert!(parked.is_empty() || waiting.state == parked);
            assert!(waiting.reserves());

            *backend.idle.borrow_mut() = Some(worker);
            backend.closing.borrow_mut().insert(
                session.clone(),
                (attempt.clone(), "Still waiting for the test run.".into()),
            );
            backend.reap_exits.set(true);
            engine.tick(later).unwrap();
            let ready = engine.store.occurrence(&run).unwrap();
            assert_eq!(ready.state, "ready", "parked as {parked:?}");
            assert_eq!(ready.attempts[0].state, "complete");
            assert_eq!(ready.released_at, later);
            assert_eq!(backend.reaps.get(), 1);
            assert!(!ready.reserves());
        }
    }

    #[test]
    fn an_unmatched_receipt_lets_the_next_occurrence_start_after_the_worker_exits() {
        // Codex can save its receipt and then reach its usage limit.
        for (case, worker_state) in [
            ("running", WorkerState::Running),
            ("quota", WorkerState::Quota),
        ] {
            let dir = Temp::new();
            let backend = Fixture::default();
            let at = |minute: i64| {
                "2026-01-01T12:00:00Z"
                    .parse::<Timestamp>()
                    .unwrap()
                    .checked_add(jiff::Span::new().minutes(minute))
                    .unwrap()
            };
            let engine =
                Engine::open(&dir.0.join("state"), Path::new("/etc/localtime"), &backend).unwrap();
            let ids = scenario(&dir, &engine, at(0), "directory");
            let mut spec = engine.store.job(&ids.job).unwrap().spec;
            spec.allow_overlap = false;
            engine.store.edit(&ids.job, None, spec, at(0)).unwrap();
            engine.store.set_state(&ids.job, "active", at(0)).unwrap();
            engine.tick(at(1)).unwrap();
            engine.tick(at(1)).unwrap();
            let run = engine.store.active().unwrap().remove(0).id;
            let (session, attempt, token) = {
                let mut launches = backend.launches.borrow_mut();
                assert_eq!(launches.len(), 1);
                launches[0].state = worker_state;
                (
                    launches[0].session.clone(),
                    launches[0].attempt.clone(),
                    launches[0].token.clone(),
                )
            };
            let report = Completion {
                summary: "Artifact ready".into(),
                links: vec![],
            };
            // A turn starts right after the idle proof, before the completion is saved. It refuses
            // the stop, so the slot stays taken.
            *backend.idle.borrow_mut() = Some((session.clone(), attempt.clone()));
            backend.turn_after_proof.set(true);
            backend.reap_exits.set(true);
            engine
                .complete(&run, &attempt, &session, &token, report, at(1))
                .unwrap();
            engine.tick(at(1)).unwrap();
            assert_eq!(engine.store.occurrence(&run).unwrap().state, "ready");

            engine.tick(at(2)).unwrap();
            let held = engine.store.occurrence(&run).unwrap();
            assert_eq!(held.state, "ready");
            assert!(held.reserves());
            assert_eq!(backend.launches.borrow().len(), 1);
            assert!(backend.reaps.get() > 0, "a {case} worker is never stopped");

            *backend.idle.borrow_mut() = Some((session, attempt));
            engine.tick(at(3)).unwrap();
            assert_eq!(engine.store.occurrence(&run).unwrap().released_at, at(3));
            assert_eq!(backend.launches.borrow().len(), 2);
        }
    }

    #[test]
    fn recurring_reap_requires_projected_completion_and_verified_exit() {
        for once in [false, true] {
            let dir = Temp::new();
            let state = dir.0.join("state");
            let host = Path::new("/etc/localtime");
            let backend = Fixture::default();
            let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
            let engine = Engine::open(&state, host, &backend).unwrap();
            let ids = scenario(&dir, &engine, now, "directory");
            if once {
                let mut spec = engine.store.job(&ids.job).unwrap().spec;
                spec.calendar = Calendar {
                    kind: "once".into(),
                    time_zone: "UTC".into(),
                    date: "2026-01-02".into(),
                    time: "12:00".into(),
                    ..Default::default()
                };
                engine.store.edit(&ids.job, None, spec, now).unwrap();
            }
            let run = engine.run(&ids.job, &ids.invocation, now).unwrap();
            engine.tick(now).unwrap();
            let (binding, session, token) = {
                let launches = backend.launches.borrow();
                let worker = &launches[0];
                (
                    Binding {
                        run_id: run.clone(),
                        attempt_id: worker.attempt.clone(),
                        operation_id: worker.operation.clone(),
                        authority: "agent-default".into(),
                    },
                    worker.session.clone(),
                    worker.token.clone(),
                )
            };
            assert_eq!(engine.require_release(&session, &binding).is_ok(), once);
            engine
                .complete(
                    &run,
                    &binding.attempt_id,
                    &session,
                    &token,
                    Completion {
                        summary: "Artifact ready".into(),
                        links: vec!["report.md".into()],
                    },
                    now,
                )
                .unwrap();
            engine.tick(now).unwrap();
            assert_eq!(backend.reaps.get(), 0);

            backend.closing.borrow_mut().insert(
                session.clone(),
                (binding.attempt_id.clone(), "Artifact ready".into()),
            );
            engine.tick(now).unwrap();
            let before = engine.store.occurrence(&run).unwrap();
            assert_eq!(before.state, "ready");
            assert_eq!(before.completed_at, now);
            assert_eq!(before.projected_at, now);
            assert_eq!(before.released_at, zero_time());
            assert_eq!(engine.require_release(&session, &binding).is_ok(), once);
            assert_eq!(backend.reaps.get(), usize::from(!once));
            if once {
                continue;
            }

            drop(engine);
            backend.closing.borrow_mut().clear();
            let engine = Engine::open(&state, host, &backend).unwrap();
            backend.reap_error.set(true);
            assert!(
                engine
                    .tick(now)
                    .unwrap_err()
                    .to_string()
                    .contains("lost termination reply")
            );
            backend.reap_error.set(false);
            engine.tick(now).unwrap();
            assert_eq!(backend.reaps.get(), 3);
            assert_eq!(
                serde_json::to_value(engine.store.occurrence(&run).unwrap()).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert!(engine.require_release(&session, &binding).is_err());

            backend.reap_exits.set(true);
            engine.tick(now).unwrap();
            assert_eq!(backend.reaps.get(), 4);
            let mut after = engine.store.occurrence(&run).unwrap();
            assert_eq!(after.released_at, now);
            assert!(engine.require_release(&session, &binding).is_ok());
            after.released_at = zero_time();
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                serde_json::to_value(before).unwrap()
            );
        }
    }

    #[test]
    fn undelivered_opening_prompt_stops_only_after_the_deadline() {
        for worker in [WorkerState::Running, WorkerState::NeedsInput] {
            let dir = Temp::new();
            let backend = Fixture::default();
            backend.prompt_unavailable.set(true);
            let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
            let engine =
                Engine::open(&dir.0.join("state"), Path::new("/etc/localtime"), &backend).unwrap();
            let ids = scenario(&dir, &engine, now, "directory");
            let run = engine.run(&ids.job, &ids.invocation, now).unwrap();
            backend.launches.borrow_mut()[0].state = worker;

            let waiting_since = now.checked_add(jiff::Span::new().minutes(2)).unwrap();
            engine.tick(waiting_since).unwrap();
            assert_eq!(engine.store.occurrence(&run).unwrap().state, "needs-input");
            engine
                .tick(now.checked_add(jiff::Span::new().seconds(599)).unwrap())
                .unwrap();
            assert_eq!(
                engine.store.occurrence(&run).unwrap().outcome_at().unwrap(),
                waiting_since
            );
            assert_eq!(backend.stops.get(), 0);
            engine
                .tick(now.checked_add(jiff::Span::new().minutes(10)).unwrap())
                .unwrap();
            assert_eq!(backend.stops.get(), 1);
            let waiting = engine.store.occurrence(&run).unwrap();
            assert!(waiting.reserves());
            assert!(!waiting.attempts[0].prompt_started);
            assert!(backend.prompts.borrow().is_empty());

            backend.launches.borrow_mut()[0].state = WorkerState::Stopped;
            engine
                .tick(now.checked_add(jiff::Span::new().seconds(601)).unwrap())
                .unwrap();
            let stopped = engine.store.occurrence(&run).unwrap();
            assert_eq!(stopped.state, "incomplete");
            assert_eq!(stopped.attempts[0].state, "stopped");
            assert!(
                stopped
                    .detail
                    .contains("opening prompt was never delivered")
            );
            assert!(!stopped.reserves());
            assert!(Path::new(&stopped.workspace).is_dir());
            assert_eq!(backend.launches.borrow().len(), 1);
        }
    }

    #[test]
    fn restart_reconciles_started_worker_and_never_replays_uncertain_prompt() {
        let dir = Temp::new();
        let state = dir.0.join("state");
        let host = Path::new("/etc/localtime");
        let backend = Fixture::default();
        let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
        let engine = Engine::open(&state, host, &backend).unwrap();
        let ids = scenario(&dir, &engine, now, "directory");
        backend.crash_after_start.set(true);
        assert!(
            catch_unwind(AssertUnwindSafe(|| engine.run(
                &ids.job,
                &ids.invocation,
                now
            )))
            .is_err()
        );
        let before = engine.store.occurrence(&ids.invocation).unwrap();
        assert_eq!(before.attempts[0].state, "dispatching");
        assert!(before.attempts[0].session_id.is_empty());
        drop(engine);

        let engine = Engine::open(&state, host, &backend).unwrap();
        engine.tick(now).unwrap();
        assert_eq!(
            engine.store.occurrence(&ids.invocation).unwrap().attempts[0].session_id,
            "fixture-0"
        );
        backend.crash_after_prompt.set(true);
        assert!(catch_unwind(AssertUnwindSafe(|| engine.tick(now))).is_err());
        assert!(engine.store.occurrence(&ids.invocation).unwrap().attempts[0].prompt_started);
        drop(engine);

        let engine = Engine::open(&state, host, &backend).unwrap();
        for _ in 0..3 {
            engine
                .tick(now.checked_add(jiff::Span::new().minutes(11)).unwrap())
                .unwrap();
        }
        let uncertain = engine.store.occurrence(&ids.invocation).unwrap();
        assert_eq!(uncertain.state, "attention");
        assert!(uncertain.reserves());
        assert_eq!(uncertain.attempts[0].id, before.attempts[0].id);
        assert_eq!(backend.stops.get(), 0);
        assert_eq!(backend.prompts.borrow().len(), 1);
        assert_eq!(backend.launches.borrow().len(), 1);
    }

    #[test]
    fn manual_restart_advances_only_past_definitively_rejected_routes() {
        use crate::schedule::catalog::Manual;

        for (attempt_state, exhaust) in [
            ("rejected", false),
            ("rejected", true),
            ("dispatching", false),
            ("unknown", false),
        ] {
            let dir = Temp::new();
            let state = dir.0.join("state");
            let host = Path::new("/etc/localtime");
            let backend = Fixture::default();
            let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
            let engine = Engine::open(&state, host, &backend).unwrap();
            let ids = scenario(&dir, &engine, now, "directory");
            if exhaust {
                let mut spec = engine.store.job(&ids.job).unwrap().spec;
                spec.agents.truncate(1);
                engine.store.edit(&ids.job, None, spec, now).unwrap();
            }
            let run = engine.store.claim_board_run(&ids.job, None, now).unwrap();
            let first = Attempt {
                id: id(now).unwrap(),
                operation_id: format!("schedule:{}", id(now).unwrap()),
                agent: "codex".into(),
                completion_token_hash: digest("synthetic-completion-token"),
                state: attempt_state.into(),
                dispatch_started: true,
                workspace: run.spec.directory.clone(),
                started_at: now,
                updated_at: now,
                ..Attempt::default()
            };
            engine
                .store
                .update(&run.id, |saved| {
                    saved.workspace.clone_from(&first.workspace);
                    saved.source_directory.clone_from(&first.workspace);
                    saved.attempts.push(first.clone());
                    Ok(())
                })
                .unwrap();
            drop(engine);

            let reopened = Engine::open(&state, host, &backend).unwrap();
            let observed = reopened
                .board_run(&ids.job, Manual::Status, now)
                .unwrap()
                .unwrap();
            assert_eq!(observed.id, run.id);
            assert!(observed.pending);
            assert!(backend.launches.borrow().is_empty());
            let reconcile = || {
                reopened
                    .board_run(&ids.job, Manual::Run { previous: None }, now)
                    .unwrap()
                    .unwrap()
            };
            let receipt = reconcile();
            assert_eq!(receipt.id, run.id);
            let recovered = reopened.store.occurrence(&receipt.id).unwrap();
            assert_eq!(
                serde_json::to_value(&recovered.attempts[0]).unwrap(),
                serde_json::to_value(&first).unwrap()
            );
            if attempt_state != "rejected" {
                assert!(receipt.pending);
                assert_eq!(recovered.attempts.len(), 1);
                assert!(backend.launches.borrow().is_empty());
            } else if exhaust {
                assert_eq!(receipt.state, "exhausted");
                assert!(!receipt.pending);
                assert!(backend.launches.borrow().is_empty());
            } else {
                assert_eq!(receipt.state, "working");
                assert_eq!(recovered.attempts.len(), 2);
                assert_eq!(recovered.attempts[1].agent, "claude");
                assert_ne!(recovered.attempts[1].operation_id, first.operation_id);
                assert_eq!(recovered.attempts[1].workspace, first.workspace);
                assert_eq!(reconcile().id, run.id);
                assert_eq!(backend.launches.borrow().len(), 1);
            }
        }
    }

    #[test]
    fn refusal_redacts_token_and_launches_next_route_in_separate_overlap_workspace() {
        let dir = Temp::new();
        let state = dir.0.join("state");
        let backend = Fixture::default();
        backend.refused.borrow_mut().push("codex".into());
        let now: Timestamp = "2026-01-01T12:00:00Z".parse().unwrap();
        let engine = Engine::open(&state, Path::new("/etc/localtime"), &backend).unwrap();
        let ids = scenario(&dir, &engine, now, "worktree");
        let run = engine.run(&ids.job, &ids.invocation, now).unwrap();
        let first = engine.store.occurrence(&run).unwrap();
        assert_eq!(first.attempts[0].detail, "fixture refused codex [redacted]");
        let second = engine.run(&ids.job, &id(now).unwrap(), now).unwrap();
        let second = engine.store.occurrence(&second).unwrap();
        assert_ne!(first.workspace, second.workspace);
        fs::write(Path::new(&first.workspace).join("fixture.txt"), "first").unwrap();
        assert!(!Path::new(&second.workspace).join("fixture.txt").exists());
    }
}
