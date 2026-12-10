//! Carry running sessions through an activation or rollback.
//!
//! The manifest is written before anything stops. Each step records its result, so a
//! rerun finishes from the manifest without stopping or launching a session twice.
mod live;

use super::{Options, owner_file, precheck, save, secure_lock, value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{fs, io, path::Path};

pub(super) const MANIFEST: &str = "carry.json";
const NUDGE: &str = "The Swarm host was upgraded and this session was restarted while you were working. Please continue where you left off.";
const CALLER_NUDGE: &str = "The Swarm upgrade you started has finished and this session was restarted. Run `swarm upgrade status` to read the carry report, then continue.";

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
    pub sessions: Vec<Entry>,
}

/// Process control used by the carry. Tests substitute a recording fake.
pub(super) trait Host {
    /// Stops the Discord connector and reports whether it was running.
    fn stop_connector(&mut self) -> io::Result<bool>;
    /// Stops every session not yet stopped, waiting a bounded time for idle turns.
    fn stop(&mut self, sessions: &mut [Entry]) -> io::Result<()>;
    /// Closes the remaining writers, stops the daemon and switches the release.
    fn switch(&mut self, step: &str) -> io::Result<()>;
    /// Starts the daemon detached from the upgrader, then the connector if it ran.
    fn start(&mut self, connector: bool) -> io::Result<()>;
    fn launch(&mut self, entry: &Entry, options: Value) -> io::Result<String>;
    fn set_tag(&mut self, session: &str, tag: &str) -> io::Result<()>;
    fn nudge(&mut self, session: &str, text: &str) -> io::Result<()>;
    /// A running session of this agent: its recorded session or its conversation.
    fn running(&mut self, entry: &Entry) -> io::Result<Option<String>>;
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

pub(super) fn record(path: &Path, step: &str, mut sessions: Vec<Entry>) -> io::Result<()> {
    // The caller is stopped and relaunched last, after every other outcome is durable.
    sessions.sort_by_key(|entry| entry.caller);
    save(
        path,
        &Manifest {
            step: step.into(),
            phase: "stopping".into(),
            sessions,
            ..Manifest::default()
        },
    )
}

/// Activation and rollback carry the running sessions. `None` means no daemon runs, so
/// the plain transaction applies.
pub(super) fn begin(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<Option<u8>> {
    let path = root.join(MANIFEST);
    if pending(&path)? {
        eprintln!("upgrade: finishing the unfinished session carry");
    } else {
        let Some(sessions) = live::snapshot()? else {
            return Ok(None);
        };
        precheck(root, opts.step)?;
        record(&path, opts.step, sessions)?;
    }
    // If this process belongs to a carried session it ends here; the worker goes on.
    let status = live::spawn_worker(root, exe)?.wait()?;
    let manifest = load(&path)?;
    if opts.json {
        let receipt = value(&root.join("upgrade.json")).unwrap_or(Value::Null);
        println!("{}", json!({"upgrade": receipt, "carry": manifest}));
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

/// The detached `swarm upgrade carry` worker.
pub(super) fn work(root: &Path, exe: &Path) -> io::Result<u8> {
    let _lock = carry_lock(root)?;
    let manifest = carry(&root.join(MANIFEST), &mut live(root, exe))?;
    eprintln!("{}", summary(&manifest));
    Ok(u8::from(failed(&manifest)))
}

/// `swarm restore`: finishes an unfinished carry, else reopens every recorded agent that
/// is not running, for example after a crash or a reboot.
pub(super) fn restore(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<u8> {
    let path = root.join(MANIFEST);
    let mut host = live(root, exe);
    if opts.dry_run {
        for entry in load(&path)?.sessions {
            let running = host.running(&entry)?;
            println!("{}", plan(&entry, running));
        }
        return Ok(0);
    }
    if pending(&path)? {
        return begin(root, exe, opts).map(Option::unwrap_or_default);
    }
    let manifest = {
        let _lock = carry_lock(root)?;
        restore_with(&path, &mut host)?
    };
    println!("{}", summary(&manifest));
    Ok(u8::from(failed(&manifest)))
}

pub(super) fn carry(path: &Path, host: &mut impl Host) -> io::Result<Manifest> {
    let mut manifest = load(path)?;
    if manifest.phase == "stopping" {
        // Whatever stops the switch, every stopped session is relaunched on the active release.
        let switched = host
            .stop_connector()
            .and_then(|running| {
                manifest.connector |= running;
                save(path, &manifest)?;
                let stopped = host.stop(&mut manifest.sessions);
                save(path, &manifest)?;
                stopped
            })
            .and_then(|()| host.switch(&manifest.step));
        if let Err(error) = switched {
            manifest.activation = error.to_string();
        }
        manifest.phase = "switched".into();
        save(path, &manifest)?;
    }
    if manifest.phase != "switched" {
        return Ok(manifest);
    }
    host.start(manifest.connector)?;
    for _ in 0..2 {
        for index in 0..manifest.sessions.len() {
            if matches!(manifest.sessions[index].outcome.as_str(), "" | "failed") {
                reopen(host, &mut manifest.sessions[index])?;
                save(path, &manifest)?;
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
    host.start(false)?;
    for index in 0..manifest.sessions.len() {
        reopen(host, &mut manifest.sessions[index])?;
        save(path, &manifest)?;
    }
    Ok(manifest)
}

/// What `swarm restore --dry-run` would do for one agent.
pub(super) fn plan(entry: &Entry, running: Option<String>) -> String {
    let name = &entry.name;
    if let Some(id) = running {
        format!("running  {name}: already running as {id}")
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

pub(super) fn failed(manifest: &Manifest) -> bool {
    !manifest.activation.is_empty() || manifest.sessions.iter().any(|e| e.outcome == "failed")
}

pub(super) fn summary(manifest: &Manifest) -> String {
    let mut lines = vec![if manifest.activation.is_empty() {
        format!("carry: {} switched", manifest.step)
    } else {
        format!("carry: {} failed: {}", manifest.step, manifest.activation)
    }];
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
        running: Vec<String>,
    }

    impl Host for Fake {
        fn stop_connector(&mut self) -> io::Result<bool> {
            assert_eq!(load(&self.manifest).unwrap().phase, "stopping");
            self.calls.push("stop-connector".into());
            Ok(true)
        }
        fn stop(&mut self, sessions: &mut [Entry]) -> io::Result<()> {
            for entry in sessions.iter_mut().filter(|entry| !entry.stopped) {
                self.calls.push(format!("stop {}", entry.id));
                entry.stopped = true;
                entry.busy = entry.name.starts_with("busy");
            }
            Ok(())
        }
        fn switch(&mut self, step: &str) -> io::Result<()> {
            self.calls.push(format!("switch {step}"));
            self.switch_error
                .take()
                .map_or(Ok(()), |e| Err(io::Error::other(e)))
        }
        fn start(&mut self, connector: bool) -> io::Result<()> {
            self.calls.push(format!("start connector={connector}"));
            Ok(())
        }
        fn launch(&mut self, entry: &Entry, options: Value) -> io::Result<String> {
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
        record(&manifest, "activate", sessions).unwrap();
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
                "start connector=true",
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
        assert!(fake.calls.contains(&"start connector=true".into()));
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
        assert_eq!(
            fake.calls,
            ["start connector=false", r#"launch b {"resume_from":"b"}"#]
        );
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
        assert!(fake.calls.contains(&"start connector=true".into()));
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
        assert_eq!(
            fake.calls,
            [
                "start connector=false",
                r#"launch a {"resume_from":"new-a"}"#
            ]
        );
        assert_eq!(manifest.sessions[1].outcome, "running");
        assert_eq!(manifest.sessions[1].session, "new-b");
        fake.calls.clear();
        fake.running = vec!["new-a".into(), "new-b".into()];
        restore_with(&path, &mut fake).unwrap();
        assert_eq!(fake.calls, ["start connector=false"]);
    }

    #[test]
    fn dry_run_names_the_action_for_each_agent() {
        let resumable = entry("a", "codex");
        assert_eq!(
            plan(&resumable, Some("x".into())),
            "running  a: already running as x"
        );
        assert_eq!(plan(&resumable, None), "resume   a from a");
        let mut never_ran = entry("b", "claude");
        never_ran.fresh = true;
        assert_eq!(plan(&never_ran, None), "fresh    b in /");
        never_ran.cwd = "/nonexistent/x".into();
        assert_eq!(
            plan(&never_ran, None),
            "failed   b: directory missing: /nonexistent/x"
        );
    }
}
