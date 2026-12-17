//! Carry running sessions through an activation or rollback.
//!
//! The manifest is written before anything stops. Each step records its result, so a
//! rerun finishes from the manifest without stopping or launching a session twice.
mod live;

use super::super::{invalid, live_journal};
use super::{Options, exists, owner_file, precheck_carry, route, save, secure_lock, value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, io, path::Path};

pub(super) const MANIFEST: &str = "carry.json";
const NUDGE: &str = "The Swarm host was upgraded and this session was restarted while you were working. Please continue where you left off.";
const CALLER_NUDGE: &str = "The Swarm upgrade you started has finished and this session was restarted. Run `swarm upgrade status` to read the carry report, then continue.";
/// Outcomes a rerun of the carry reconsiders.
const PENDING: [&str; 3] = ["", "failed", "launching"];

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub(super) struct Entry {
    pub id: String,
    pub agent: String,
    pub name: String,
    pub tag: String,
    pub cwd: String,
    pub env: Vec<String>,
    pub cols: u64,
    pub rows: u64,
    pub conversation: String,
    pub sandbox: String,
    /// The provider conversation has no transcript yet, so it cannot be resumed.
    pub fresh: bool,
    pub manager: bool,
    /// The session that started the upgrade.
    pub caller: bool,
    pub stopped: bool,
    /// The session was mid-turn when it was stopped.
    pub busy: bool,
    /// Empty until relaunched: resumed, resumed-external, fresh, connector or failed.
    pub outcome: String,
    pub session: String,
    pub detail: String,
    pub nudged: bool,
}

#[derive(Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub(super) struct Manifest {
    pub step: String,
    /// stopping, switched or done.
    pub phase: String,
    pub connector: bool,
    /// Why the release switch did not happen; empty after a successful switch.
    pub activation: String,
    pub recorded_at: String,
    /// The active release when the manifest was recorded.
    pub release: String,
    /// The intended target release when the manifest was recorded.
    pub target: String,
    pub connector_error: String,
    pub sessions: Vec<Entry>,
}

/// Process control used by the carry. Tests substitute a recording fake.
pub(super) trait Host {
    /// Whether this installation's Discord connector runs.
    fn connector(&mut self) -> io::Result<bool>;
    fn stop_connector(&mut self) -> io::Result<()>;
    /// Stops every session not yet stopped, waiting a bounded time for idle turns, and
    /// adds sessions launched meanwhile.
    fn stop(&mut self, sessions: &mut Vec<Entry>) -> io::Result<()>;
    /// Closes the remaining writers, stops the daemon and switches away from `from`,
    /// unless that already happened.
    fn switch(&mut self, step: &str, from: &str) -> io::Result<()>;
    /// Starts the daemon detached from the upgrader.
    fn start(&mut self) -> io::Result<()>;
    fn start_connector(&mut self) -> io::Result<()>;
    fn launch(&mut self, entry: &Entry, options: Value) -> io::Result<String>;
    fn set_tag(&mut self, session: &str, tag: &str) -> io::Result<()>;
    fn nudge(&mut self, session: &str, text: &str) -> io::Result<()>;
    /// A running session of this agent: its recorded session, conversation or successor.
    fn running(&mut self, entry: &Entry) -> io::Result<Option<String>>;
    /// Why the owner ended this session, if the daemon records it as stopped or deleted.
    fn ended(&mut self, session: &str) -> io::Result<Option<String>>;
}

pub(super) fn load(path: &Path) -> io::Result<Manifest> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// An unfinished carry must complete before another one starts.
pub(super) fn pending(path: &Path) -> io::Result<bool> {
    match load(path) {
        Ok(manifest) => Ok(manifest.phase != "done"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(super) fn record(
    path: &Path,
    step: &str,
    release: &str,
    target: &str,
    mut sessions: Vec<Entry>,
) -> io::Result<()> {
    // The caller is stopped and relaunched last, after every other outcome is durable.
    sessions.sort_by_key(|entry| entry.caller);
    save(
        path,
        &Manifest {
            step: step.into(),
            phase: "stopping".into(),
            recorded_at: crate::supervisor::runtime::timestamp_now(),
            release: release.into(),
            target: target.into(),
            sessions,
            ..Manifest::default()
        },
    )
}

/// Explicit `--carry` activation: validates slots and records manifest under
/// `carry.lock` -> `admin.lock`, then releases both locks before spawning the detached worker.
pub(super) fn begin(
    root: &Path,
    exe: &Path,
    opts: &Options<'_>,
    expected_target: Option<&str>,
    expected_route: Option<&Path>,
) -> io::Result<Option<u8>> {
    let path = root.join(MANIFEST);
    {
        let _carry = carry_lock(root)?;
        let _admin = secure_lock(&root.join("admin.lock"))?;
        if live_journal::is_pending(root)? {
            return Err(invalid(
                "interrupted live switch is pending; run `swarm upgrade --activate` to recover",
            ));
        }
        if pending(&path)? {
            eprintln!("upgrade: finishing the unfinished session carry");
        } else {
            let Some(sessions) = live::snapshot()? else {
                return Ok(None);
            };
            let target = precheck_carry(root, opts.step, expected_target, expected_route)?;
            live::refuse_blockers(&root.join("writers.lock"))?;
            record(&path, opts.step, &route(root)?.active, &target, sessions)?;
        }
    }
    finish(root, exe, "carry", opts.json)
}

/// Runs the detached worker and prints its report. If this process belongs to a carried
/// session it ends while the worker goes on.
fn finish(root: &Path, exe: &Path, op: &str, as_json: bool) -> io::Result<Option<u8>> {
    let path = root.join(MANIFEST);
    let status = live::spawn_worker(root, exe, op)?.wait()?;
    let manifest = load(&path)?;
    if as_json {
        let receipt = value(&root.join("upgrade.json")).unwrap_or(Value::Null);
        println!("{}", json!({"upgrade": receipt, "carry": shown(&manifest)}));
    } else {
        println!("{}", summary(&manifest));
    }
    Ok(Some(u8::from(!status.success() || failed(&manifest))))
}

fn carry_lock(root: &Path) -> io::Result<fs::File> {
    let lock = root.join("carry.lock");
    owner_file(&lock, true)?;
    secure_lock(&lock)
}

fn live(root: &Path, exe: &Path) -> live::Live {
    live::Live {
        root: root.into(),
        exe: exe.into(),
    }
}

/// The detached worker: `carry` finishes the carry, `carry-restore` restores.
pub(super) fn work(root: &Path, exe: &Path, restore: bool) -> io::Result<u8> {
    let _lock = carry_lock(root)?;
    if live_journal::is_pending(root)? {
        return Err(invalid(
            "interrupted live switch is pending; run `swarm upgrade --activate` to recover",
        ));
    }
    let path = root.join(MANIFEST);
    let mut host = live(root, exe);
    let manifest = if restore {
        restore_with(&path, &mut host)?
    } else {
        carry(&path, &mut host)?
    };
    eprintln!("{}", summary(&manifest));
    Ok(u8::from(failed(&manifest)))
}

/// `swarm restore`: reopens the recorded agents that are not running, for example after
/// an interrupted carry, a crash or a reboot. It never stops a session or switches.
pub(super) fn restore(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<u8> {
    let path = root.join(MANIFEST);
    if !exists(&path)? {
        return Err(io::Error::other("no carry manifest to restore from"));
    }
    if opts.dry_run {
        let manifest = load(&path)?;
        let mut host = live(root, exe);
        println!("carry manifest recorded {}", manifest.recorded_at);
        for entry in &manifest.sessions {
            let running = host.running(entry)?;
            let ended = match (&running, entry.session.is_empty()) {
                (None, false) => host.ended(&entry.session)?,
                _ => None,
            };
            println!("{}", plan(entry, running, ended));
        }
        return Ok(0);
    }
    {
        let _carry = carry_lock(root)?;
        let _admin = secure_lock(&root.join("admin.lock"))?;
        if live_journal::is_pending(root)? {
            return Err(invalid(
                "interrupted live switch is pending; run `swarm upgrade --activate` to recover",
            ));
        }
        if !exists(&path)? {
            return Err(io::Error::other("no carry manifest to restore from"));
        }
    }
    finish(root, exe, "carry-restore", false).map(Option::unwrap_or_default)
}

pub(super) fn carry(path: &Path, host: &mut impl Host) -> io::Result<Manifest> {
    let mut manifest = load(path)?;
    if manifest.phase == "stopping" {
        // Whatever stops the switch, every stopped session is relaunched on the active release.
        let mut switched = || -> io::Result<()> {
            if !manifest.connector && host.connector()? {
                // Recorded first, so an interruption never leaves the connector stopped.
                manifest.connector = true;
                save(path, &manifest)?;
            }
            if manifest.connector {
                host.stop_connector()?;
            }
            let stopped = host.stop(&mut manifest.sessions);
            save(path, &manifest)?;
            stopped?;
            host.switch(&manifest.step, &manifest.release)
        };
        if let Err(error) = switched() {
            manifest.activation = error.to_string();
        }
        manifest.phase = "switched".into();
        save(path, &manifest)?;
    }
    if manifest.phase != "switched" {
        return Ok(manifest);
    }
    restart(path, host, &mut manifest)?;
    for _ in 0..2 {
        for index in 0..manifest.sessions.len() {
            if PENDING.contains(&manifest.sessions[index].outcome.as_str()) {
                reopen_saved(path, host, &mut manifest, index)?;
            }
        }
    }
    for entry in &mut manifest.sessions {
        if (entry.busy || entry.caller) && !entry.session.is_empty() && !entry.nudged {
            let text = if entry.caller { CALLER_NUDGE } else { NUDGE };
            entry.nudged = host.nudge(&entry.session, text).is_ok();
        }
    }
    manifest.phase = "done".into();
    save(path, &manifest)?;
    Ok(manifest)
}

/// Starts the daemon, then the connector the carry stopped; a connector failure is
/// reported without holding back the sessions.
fn restart(path: &Path, host: &mut impl Host, manifest: &mut Manifest) -> io::Result<()> {
    host.start()?;
    if manifest.connector
        && manifest.phase != "done"
        && let Err(error) = host.start_connector()
    {
        manifest.connector_error = error.to_string();
        save(path, manifest)?;
    }
    Ok(())
}

/// Marks the attempt durable before launching, so a rerun checks for its successor.
fn reopen_saved(
    path: &Path,
    host: &mut impl Host,
    manifest: &mut Manifest,
    index: usize,
) -> io::Result<()> {
    manifest.sessions[index].outcome = "launching".into();
    save(path, manifest)?;
    reopen(host, &mut manifest.sessions[index])?;
    save(path, manifest)
}

/// The session to resume from: the latest successor, else the original.
fn source(entry: &Entry) -> &str {
    if entry.session.is_empty() {
        &entry.id
    } else {
        &entry.session
    }
}

fn reopen(host: &mut impl Host, entry: &mut Entry) -> io::Result<()> {
    if let Some(id) = host.running(entry)? {
        entry.outcome = "running".into();
        entry.detail = format!("already running as {id}");
        entry.session = id;
        return Ok(());
    }
    if entry.manager {
        entry.outcome = "connector".into();
        return Ok(());
    }
    // Never relocate: a missing checkout is reported and retried after it is restored.
    if !Path::new(&entry.cwd).is_dir() {
        entry.outcome = "failed".into();
        entry.detail = format!("directory missing: {}", entry.cwd);
        return Ok(());
    }
    let mut attempts = Vec::new();
    if !entry.fresh {
        // resume_from keeps name, tag and lineage; external resume keeps the conversation.
        attempts.push(("resumed", json!({"resume_from": source(entry)})));
        if matches!(entry.agent.as_str(), "codex" | "claude") && !entry.conversation.is_empty() {
            let mut options = if entry.agent == "codex" {
                json!({"resume_app_server": "true"})
            } else {
                json!({})
            };
            options["resume_conversation_id"] = json!(entry.conversation);
            if entry.agent == "codex" && !entry.sandbox.is_empty() {
                options["sandbox"] = json!(entry.sandbox);
            }
            attempts.push(("resumed-external", options));
        }
    }
    attempts.push(("fresh", json!({})));
    let mut errors = Vec::new();
    for (outcome, options) in attempts {
        match host.launch(entry, options) {
            Ok(session) => {
                entry.outcome = outcome.into();
                entry.session = session;
                if outcome != "resumed"
                    && !entry.tag.is_empty()
                    && let Err(error) = host.set_tag(&entry.session, &entry.tag)
                {
                    errors.push(format!("tag not restored: {error}"));
                }
                entry.detail = errors.join("; ");
                return Ok(());
            }
            Err(error) => errors.push(format!("{outcome}: {error}")),
        }
    }
    entry.outcome = "failed".into();
    entry.detail = errors.join("; ");
    Ok(())
}

/// Reopens every recorded agent that is not running; the core of `swarm restore`.
pub(super) fn restore_with(path: &Path, host: &mut impl Host) -> io::Result<Manifest> {
    let mut manifest = load(path)?;
    if manifest.phase == "stopping" {
        // The worker died while stopping: reopen only, never stop or switch again.
        manifest.phase = "switched".into();
        manifest.activation = "interrupted".into();
        save(path, &manifest)?;
    }
    restart(path, host, &mut manifest)?;
    for index in 0..manifest.sessions.len() {
        let entry = &manifest.sessions[index];
        if !entry.session.is_empty()
            && host.running(entry)?.is_none()
            && let Some(reason) = host.ended(&entry.session)?
        {
            let entry = &mut manifest.sessions[index];
            entry.outcome = "skipped".into();
            entry.detail = reason;
            save(path, &manifest)?;
            continue;
        }
        reopen_saved(path, host, &mut manifest, index)?;
    }
    manifest.phase = "done".into();
    save(path, &manifest)?;
    Ok(manifest)
}

/// What `swarm restore --dry-run` would do for one agent.
pub(super) fn plan(entry: &Entry, running: Option<String>, ended: Option<String>) -> String {
    let name = &entry.name;
    if let Some(id) = running {
        format!("running  {name}: already running as {id}")
    } else if let Some(reason) = ended {
        format!("skip     {name}: {reason}")
    } else if entry.manager {
        format!("connector {name}: left to the Discord connector")
    } else if !Path::new(&entry.cwd).is_dir() {
        format!("failed   {name}: directory missing: {}", entry.cwd)
    } else if entry.fresh {
        format!("fresh    {name} in {}", entry.cwd)
    } else {
        format!("resume   {name} from {}", source(entry))
    }
}

/// The manifest as printed: never the session environment, which may hold API keys.
pub(super) fn shown(manifest: &Manifest) -> Value {
    let mut value = json!(manifest);
    for entry in value["sessions"].as_array_mut().into_iter().flatten() {
        entry.as_object_mut().map(|fields| fields.remove("env"));
    }
    value
}

pub(super) fn failed(manifest: &Manifest) -> bool {
    !manifest.activation.is_empty()
        || !manifest.connector_error.is_empty()
        || manifest.sessions.iter().any(|e| e.outcome == "failed")
}

pub(super) fn summary(manifest: &Manifest) -> String {
    let mut lines = vec![if manifest.activation.is_empty() {
        format!(
            "carry: {} switched (manifest recorded {})",
            manifest.step, manifest.recorded_at
        )
    } else {
        format!(
            "carry: {} failed: {} (manifest recorded {})",
            manifest.step, manifest.activation, manifest.recorded_at
        )
    }];
    if !manifest.connector_error.is_empty() {
        lines.push(format!(
            "connector not restarted: {}",
            manifest.connector_error
        ));
    }
    for entry in &manifest.sessions {
        let outcome = if entry.outcome.is_empty() {
            "pending"
        } else {
            &entry.outcome
        };
        let mut line = format!("{outcome:<16} {} ({})", entry.name, entry.id);
        if !entry.session.is_empty() {
            line += &format!(" -> {}", entry.session);
        }
        if !entry.detail.is_empty() {
            line += &format!(": {}", entry.detail);
        }
        lines.push(line);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[derive(Default)]
    struct Fake {
        manifest: PathBuf,
        calls: Vec<String>,
        refuse: Vec<String>,
        switch_error: Option<String>,
        connector_error: Option<String>,
        no_connector: bool,
        running: Vec<String>,
        ended: Vec<(String, String)>,
    }

    impl Host for Fake {
        fn connector(&mut self) -> io::Result<bool> {
            Ok(!self.no_connector)
        }
        fn stop_connector(&mut self) -> io::Result<()> {
            let on_disk = load(&self.manifest).unwrap();
            assert_eq!(on_disk.phase, "stopping");
            assert!(on_disk.connector, "recorded before it is stopped");
            self.calls.push("stop-connector".into());
            Ok(())
        }
        fn stop(&mut self, sessions: &mut Vec<Entry>) -> io::Result<()> {
            for entry in sessions.iter_mut().filter(|entry| !entry.stopped) {
                self.calls.push(format!("stop {}", entry.id));
                entry.stopped = true;
                entry.busy = entry.name.starts_with("busy");
            }
            Ok(())
        }
        fn switch(&mut self, step: &str, from: &str) -> io::Result<()> {
            assert_eq!(from, "old-release");
            self.calls.push(format!("switch {step}"));
            self.switch_error
                .take()
                .map_or(Ok(()), |e| Err(io::Error::other(e)))
        }
        fn start(&mut self) -> io::Result<()> {
            self.calls.push("start".into());
            Ok(())
        }
        fn start_connector(&mut self) -> io::Result<()> {
            self.calls.push("start-connector".into());
            self.connector_error
                .take()
                .map_or(Ok(()), |e| Err(io::Error::other(e)))
        }
        fn launch(&mut self, entry: &Entry, options: Value) -> io::Result<String> {
            let on_disk = load(&self.manifest).unwrap();
            let saved = on_disk.sessions.iter().find(|e| e.id == entry.id).unwrap();
            assert_eq!(saved.outcome, "launching", "the attempt is durable first");
            let call = format!("launch {} {options}", entry.id);
            self.calls.push(call.clone());
            if self
                .refuse
                .iter()
                .any(|needle| call.contains(needle.as_str()))
            {
                return Err(io::Error::other("refused"));
            }
            Ok(format!("new-{}", entry.id))
        }
        fn set_tag(&mut self, session: &str, tag: &str) -> io::Result<()> {
            self.calls.push(format!("tag {session} {tag}"));
            Ok(())
        }
        fn nudge(&mut self, session: &str, text: &str) -> io::Result<()> {
            let kind = if text == CALLER_NUDGE {
                "caller"
            } else {
                "work"
            };
            self.calls.push(format!("nudge {session} {kind}"));
            Ok(())
        }
        fn running(&mut self, entry: &Entry) -> io::Result<Option<String>> {
            Ok([&entry.session, &entry.id]
                .into_iter()
                .find(|id| self.running.contains(id))
                .cloned())
        }
        fn ended(&mut self, session: &str) -> io::Result<Option<String>> {
            Ok(self
                .ended
                .iter()
                .find(|(id, _)| id == session)
                .map(|(_, reason)| reason.clone()))
        }
    }

    fn entry(id: &str, agent: &str) -> Entry {
        Entry {
            id: id.into(),
            agent: agent.into(),
            name: id.into(),
            tag: "WIP".into(),
            cwd: "/".into(),
            conversation: format!("conversation-{id}"),
            ..Entry::default()
        }
    }

    fn fixture(sessions: Vec<Entry>) -> Fake {
        let dir = crate::test_temp::root().join(format!(
            "swarm-carry-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join(MANIFEST);
        record(
            &manifest,
            "activate",
            "old-release",
            "new-release",
            sessions,
        )
        .unwrap();
        Fake {
            manifest,
            ..Fake::default()
        }
    }

    fn run(fake: &mut Fake) -> Manifest {
        let path = fake.manifest.clone();
        let manifest = carry(&path, fake).unwrap();
        assert_eq!(load(&path).unwrap().phase, "done");
        manifest
    }

    #[test]
    fn carry_stops_switches_and_resumes_every_session_with_the_caller_last() {
        let mut caller = entry("me", "claude");
        caller.caller = true;
        let mut fake = fixture(vec![caller, entry("a", "codex"), entry("b", "claude")]);
        let manifest = run(&mut fake);
        assert_eq!(
            fake.calls,
            [
                "stop-connector",
                "stop a",
                "stop b",
                "stop me",
                "switch activate",
                "start",
                "start-connector",
                r#"launch a {"resume_from":"a"}"#,
                r#"launch b {"resume_from":"b"}"#,
                r#"launch me {"resume_from":"me"}"#,
                "nudge new-me caller",
            ]
        );
        assert!(manifest.sessions.iter().all(|e| e.outcome == "resumed"));
        assert!(!failed(&manifest));
    }

    #[test]
    fn refused_resume_falls_back_to_external_resume_and_restores_the_tag() {
        let mut codex = entry("a", "codex");
        codex.sandbox = "workspace-write".into();
        let mut fake = fixture(vec![codex, entry("b", "claude")]);
        fake.refuse = vec!["resume_from".into()];
        let manifest = run(&mut fake);
        assert!(fake.calls.contains(
            &r#"launch a {"resume_app_server":"true","resume_conversation_id":"conversation-a","sandbox":"workspace-write"}"#.into()
        ));
        assert!(
            fake.calls
                .contains(&r#"launch b {"resume_conversation_id":"conversation-b"}"#.into())
        );
        assert!(fake.calls.contains(&"tag new-a WIP".into()));
        assert!(fake.calls.contains(&"tag new-b WIP".into()));
        assert!(
            manifest
                .sessions
                .iter()
                .all(|e| e.outcome == "resumed-external")
        );
    }

    #[test]
    fn a_conversation_without_transcript_is_relaunched_fresh_with_its_name_and_tag() {
        let mut never_ran = entry("a", "claude");
        never_ran.fresh = true;
        let mut fake = fixture(vec![never_ran]);
        let manifest = run(&mut fake);
        assert!(fake.calls.contains(&"launch a {}".into()));
        assert!(fake.calls.contains(&"tag new-a WIP".into()));
        assert_eq!(manifest.sessions[0].outcome, "fresh");
    }

    #[test]
    fn dispatcher_sessions_are_stopped_but_left_to_the_connector() {
        let mut dispatcher = entry("d", "claude");
        dispatcher.manager = true;
        let mut fake = fixture(vec![dispatcher]);
        let manifest = run(&mut fake);
        assert!(fake.calls.contains(&"stop d".into()));
        assert!(!fake.calls.iter().any(|call| call.starts_with("launch")));
        assert!(fake.calls.contains(&"start-connector".into()));
        assert_eq!(manifest.sessions[0].outcome, "connector");
        assert!(!failed(&manifest));
    }

    #[test]
    fn sessions_stopped_mid_turn_are_nudged_after_relaunch() {
        let mut busy = entry("a", "codex");
        busy.name = "busy worker".into();
        let mut fake = fixture(vec![busy, entry("b", "codex")]);
        run(&mut fake);
        assert!(fake.calls.contains(&"nudge new-a work".into()));
        assert!(!fake.calls.contains(&"nudge new-b work".into()));
    }

    #[test]
    fn rerun_after_interruption_finishes_from_the_manifest_without_duplicates() {
        let mut fake = fixture(vec![entry("a", "codex"), entry("b", "codex")]);
        let mut manifest = load(&fake.manifest).unwrap();
        manifest.phase = "switched".into();
        for entry in &mut manifest.sessions {
            entry.stopped = true;
        }
        manifest.sessions[0].outcome = "resumed".into();
        manifest.sessions[0].session = "new-a".into();
        save(&fake.manifest, &manifest).unwrap();
        run(&mut fake);
        assert_eq!(fake.calls, ["start", r#"launch b {"resume_from":"b"}"#]);
        fake.calls.clear();
        let path = fake.manifest.clone();
        carry(&path, &mut fake).unwrap();
        assert!(fake.calls.is_empty());
    }

    #[test]
    fn failed_switch_still_restarts_and_relaunches_on_the_current_release() {
        let mut fake = fixture(vec![entry("a", "codex")]);
        fake.switch_error = Some("a board holds the lease".into());
        let manifest = run(&mut fake);
        assert!(fake.calls.contains(&"start-connector".into()));
        assert_eq!(manifest.sessions[0].outcome, "resumed");
        assert_eq!(manifest.activation, "a board holds the lease");
        assert!(failed(&manifest));
        assert!(summary(&manifest).contains("a board holds the lease"));
    }

    #[test]
    fn a_session_that_cannot_reopen_is_retried_once_then_reported() {
        let mut fake = fixture(vec![entry("a", "agy")]);
        fake.refuse = vec!["launch a".into()];
        let manifest = run(&mut fake);
        let launches = fake
            .calls
            .iter()
            .filter(|c| c.starts_with("launch a"))
            .count();
        assert_eq!(
            launches, 4,
            "agy: resume_from then fresh, in each of two passes"
        );
        assert_eq!(manifest.sessions[0].outcome, "failed");
        assert!(manifest.sessions[0].detail.contains("refused"));
        assert!(failed(&manifest));
        assert!(summary(&manifest).contains("failed"));
    }

    #[test]
    fn a_missing_directory_fails_with_its_path_and_is_never_relocated() {
        let mut moved = entry("a", "codex");
        moved.cwd = "/nonexistent/swarm-carry-checkout".into();
        let mut fake = fixture(vec![moved]);
        let manifest = run(&mut fake);
        assert!(!fake.calls.iter().any(|call| call.starts_with("launch")));
        assert_eq!(manifest.sessions[0].outcome, "failed");
        assert_eq!(
            manifest.sessions[0].detail,
            "directory missing: /nonexistent/swarm-carry-checkout"
        );
    }

    #[test]
    fn refused_resumes_fall_back_to_a_fresh_launch_in_the_recorded_directory() {
        let mut fake = fixture(vec![entry("a", "claude")]);
        fake.refuse = vec!["resume_".into()];
        let manifest = run(&mut fake);
        assert!(fake.calls.contains(&"launch a {}".into()));
        assert!(fake.calls.contains(&"tag new-a WIP".into()));
        let carried = &manifest.sessions[0];
        assert_eq!(carried.outcome, "fresh");
        assert!(
            carried.detail.contains("resumed: refused"),
            "{}",
            carried.detail
        );
        assert!(carried.detail.contains("resumed-external: refused"));
    }

    #[test]
    fn restore_skips_running_agents_and_reopens_the_rest_from_their_latest_session() {
        let mut fake = fixture(vec![entry("a", "codex"), entry("b", "claude")]);
        run(&mut fake);
        fake.calls.clear();
        // After a reboot only b's successor runs again.
        fake.running = vec!["new-b".into()];
        let path = fake.manifest.clone();
        let manifest = restore_with(&path, &mut fake).unwrap();
        assert_eq!(fake.calls, ["start", r#"launch a {"resume_from":"new-a"}"#]);
        assert_eq!(manifest.sessions[1].outcome, "running");
        assert_eq!(manifest.sessions[1].session, "new-b");
        fake.calls.clear();
        fake.running = vec!["new-a".into(), "new-b".into()];
        restore_with(&path, &mut fake).unwrap();
        assert_eq!(fake.calls, ["start"]);
    }

    #[test]
    fn dry_run_names_the_action_for_each_agent() {
        let resumable = entry("a", "codex");
        assert_eq!(
            plan(&resumable, Some("x".into()), None),
            "running  a: already running as x"
        );
        assert_eq!(plan(&resumable, None, None), "resume   a from a");
        let mut never_ran = entry("b", "claude");
        never_ran.fresh = true;
        assert_eq!(plan(&never_ran, None, None), "fresh    b in /");
        never_ran.cwd = "/nonexistent/x".into();
        assert_eq!(
            plan(&never_ran, None, None),
            "failed   b: directory missing: /nonexistent/x"
        );
    }

    #[test]
    fn a_connector_that_fails_to_start_is_reported_and_sessions_still_reopen() {
        let mut fake = fixture(vec![entry("a", "codex")]);
        fake.connector_error = Some("unit failed".into());
        let manifest = run(&mut fake);
        assert_eq!(manifest.sessions[0].outcome, "resumed");
        assert_eq!(manifest.connector_error, "unit failed");
        assert!(failed(&manifest));
        assert!(summary(&manifest).contains("unit failed"));
    }

    #[test]
    fn printed_views_never_include_the_session_environment() {
        let mut secret = entry("a", "claude");
        secret.env = vec!["ANTHROPIC_API_KEY=sk-secret".into()];
        let mut fake = fixture(vec![secret]);
        let manifest = run(&mut fake);
        assert!(!shown(&manifest).to_string().contains("sk-secret"));
        assert!(!summary(&manifest).contains("sk-secret"));
        let on_disk = load(&fake.manifest).unwrap();
        assert_eq!(on_disk.sessions[0].env, ["ANTHROPIC_API_KEY=sk-secret"]);
    }

    #[test]
    fn restore_after_an_interrupted_stop_never_stops_or_switches() {
        let mut fake = fixture(vec![entry("a", "codex"), entry("b", "codex")]);
        fake.running = vec!["b".into()];
        let path = fake.manifest.clone();
        let manifest = restore_with(&path, &mut fake).unwrap();
        assert_eq!(fake.calls, ["start", r#"launch a {"resume_from":"a"}"#]);
        assert_eq!(manifest.activation, "interrupted");
        assert_eq!(manifest.sessions[1].outcome, "running");
        assert_eq!(load(&path).unwrap().phase, "done");
    }

    #[test]
    fn restore_leaves_successors_the_owner_stopped_or_deleted_and_names_the_manifest_age() {
        let mut fake = fixture(vec![entry("a", "codex"), entry("b", "codex")]);
        fake.no_connector = true;
        run(&mut fake);
        fake.calls.clear();
        fake.ended = vec![("new-a".into(), "stopped after the carry".into())];
        let path = fake.manifest.clone();
        let manifest = restore_with(&path, &mut fake).unwrap();
        assert_eq!(fake.calls, ["start", r#"launch b {"resume_from":"new-b"}"#]);
        assert_eq!(manifest.sessions[0].outcome, "skipped");
        assert_eq!(manifest.sessions[0].detail, "stopped after the carry");
        assert!(!failed(&manifest));
        assert!(!manifest.recorded_at.is_empty());
        assert!(summary(&manifest).contains(&manifest.recorded_at));
        assert_eq!(
            plan(
                &manifest.sessions[0],
                None,
                Some("stopped after the carry".into())
            ),
            "skip     a: stopped after the carry"
        );
    }

    #[test]
    fn an_interrupted_launch_is_reconsidered_before_launching_again() {
        let mut fake = fixture(vec![entry("a", "agy")]);
        let mut manifest = load(&fake.manifest).unwrap();
        manifest.phase = "switched".into();
        manifest.sessions[0].outcome = "launching".into();
        save(&fake.manifest, &manifest).unwrap();
        fake.running = vec!["a".into()];
        let manifest = run(&mut fake);
        assert!(!fake.calls.iter().any(|call| call.starts_with("launch")));
        assert_eq!(manifest.sessions[0].outcome, "running");
    }

    #[test]
    fn no_running_connector_is_neither_stopped_nor_started() {
        let mut fake = fixture(vec![entry("a", "codex")]);
        fake.no_connector = true;
        run(&mut fake);
        assert!(!fake.calls.iter().any(|call| call.contains("connector")));
    }
}
