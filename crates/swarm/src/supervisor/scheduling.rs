use super::{State, runtime, session::Session};
use crate::ipc::field;
use crate::schedule::{
    Backend, Engine, Launch, LaunchOutcome, Result, WorkerState, reclaim, worker,
};
use jiff::Timestamp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    io,
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

pub(super) const CAPS: &[&str] = &[
    "schedule",
    "schedule-run-id",
    "schedule-workspace-check",
    "schedule-route-check",
    "schedule-host-time",
    "schedule-native",
    crate::schedule::catalog::MANUAL_CAP,
];

pub(super) fn socket(owner: &Path) -> Result<(PathBuf, UnixListener)> {
    let digest = format!("{:x}", Sha256::digest(owner.as_os_str().as_encoded_bytes()));
    let path = owner.with_file_name(format!("sc-{}.sock", &digest[..6]));
    runtime::reclaim_socket(&path)?;
    let socket = runtime::bind(&path)?;
    Ok((path, socket))
}

pub(super) fn receipts(listener: UnixListener, state: Arc<State>) {
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let state = state.clone();
            thread::spawn(move || {
                let _ = worker::handle_receipt(
                    stream,
                    &state.endpoint,
                    |run, attempt, session, proof, report| {
                        let _transaction = state.transactions.read().unwrap();
                        engine(&state)?.complete(
                            run,
                            attempt,
                            session,
                            proof,
                            report,
                            Timestamp::now(),
                        )
                    },
                );
            });
        }
    });
}

fn engine(state: &State) -> Result<Engine<Scheduled<'_>>> {
    Engine::open(
        state.root.parent().ok_or("missing scheduler state path")?,
        Path::new("/etc/localtime"),
        Scheduled { state },
    )
}

pub(super) fn handle(state: &Arc<State>, request: &Value, caps: &[&str]) -> Result<Value> {
    let op = field(request, "op");
    match op {
        "schedule_native_status" if caps.contains(&"schedule-native") => {
            let path = Path::new(field(request, "state_dir"));
            if Some(path) != state.root.parent() {
                return Err("timer and supervisor use different schedule catalogs".into());
            }
            Ok(json!({"op":op}))
        }
        "schedule_tick" if caps.contains(&"schedule") => {
            let ticked = engine(state)?.tick(Timestamp::now());
            reclaim_worktrees(state);
            ticked?;
            Ok(json!({"op":op}))
        }
        crate::schedule::catalog::MANUAL_OP
            if caps.contains(&crate::schedule::catalog::MANUAL_CAP) =>
        {
            let job = field(request, "schedule_id");
            if !crate::schedule::valid_id(job) {
                return Err("invalid schedule job ID".into());
            }
            let intent: crate::schedule::catalog::Manual =
                serde_json::from_value(request["intent"].clone())?;
            if matches!(&intent, crate::schedule::catalog::Manual::Run { previous: Some(id) } if !crate::schedule::valid_id(id))
            {
                return Err("invalid previous board run ID".into());
            }
            let run = engine(state)?.board_run(job, intent, Timestamp::now())?;
            Ok(json!({"op":op,"schedule_id":job,"run":run}))
        }
        "schedule_run" if caps.contains(&"schedule") && caps.contains(&"schedule-run-id") => {
            let invocation = field(request, "operation_id");
            let run =
                engine(state)?.run(field(request, "schedule_id"), invocation, Timestamp::now())?;
            Ok(json!({"op":op,"operation_id":invocation,"schedule_id":run}))
        }
        "schedule_workspace_check" if caps.contains(&"schedule-workspace-check") => {
            let path = Path::new(field(request, "schedule_workspace"));
            if !path.is_absolute() {
                return Err("workspace check requires an absolute path".into());
            }
            let conflict = conflict(state, path, true).unwrap_or_default();
            Ok(json!({"op":op,"schedule_workspace":conflict}))
        }
        "schedule_route_check" if caps.contains(&"schedule-route-check") => {
            let agent = field(request, "schedule_agent");
            let unavailable = match agent {
                "codex" | "agy" | "claude" => Session::scheduled_provider_available(
                    agent,
                    state.root.parent().ok_or("missing scheduler state path")?,
                )
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default(),
                _ => return Err("unknown scheduled agent".into()),
            };
            Ok(json!({"op":op,"schedule_agent":agent,"schedule_unavailable":unavailable}))
        }
        _ => Err("scheduled operation requires a capable local owner socket".into()),
    }
}

/// Removes at most one finished worktree on its own thread, so a slow removal or a damaged setting
/// never delays or fails a scheduled run. A pass that removes nothing rests for an hour.
fn reclaim_worktrees(state: &Arc<State>) {
    let state = state.clone();
    thread::spawn(move || {
        let Ok(mut after) = state.reclaim_after.try_lock() else {
            return;
        };
        if after.is_some_and(|after| Instant::now() < after) {
            return;
        }
        let pass = (|| {
            let root = state.root.parent().ok_or("missing scheduler state path")?;
            if !reclaim::enabled(root)? {
                return Ok(true);
            }
            let in_use = |path: &Path| Ok(crate::checkout::in_use(root, path)?);
            let removed = reclaim::sweep(root, Timestamp::now(), &in_use, &|path| {
                hold_worktree(&state, path)
            });
            *state.reclaiming.lock().unwrap() = None;
            if let Some(run) = &removed? {
                eprintln!("daemon: reclaimed the finished worktree of scheduled run {run}");
                return Ok(true);
            }
            Result::Ok(false)
        })();
        if let Err(err) = &pass {
            eprintln!("daemon: scheduled worktree cleanup: {err}");
        }
        if !pass.unwrap_or(false) {
            *after = Some(Instant::now() + Duration::from_secs(60 * 60));
        }
    });
}

/// Refuses new sessions in the path once every launch already under way has been recorded.
fn hold_worktree(state: &State, path: &Path) -> bool {
    for _ in 0..200 {
        if let Ok(_drained) = state.transactions.try_write() {
            let switching = state.live_switch.lock().unwrap().is_some();
            if !switching {
                *state.reclaiming.lock().unwrap() = Some(path.to_owned());
            }
            return !switching;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

pub(super) fn require_release(state: &State, worker: &Session) -> io::Result<()> {
    if let Some(binding) = &worker.schedule {
        let session = format!("{}/{}", state.endpoint, worker.id);
        engine(state)
            .and_then(|engine| engine.require_release(&session, binding))
            .map_err(|err| io::Error::other(err.to_string()))?;
    }
    Ok(())
}

pub(super) fn activation_readiness(state: &State, spec: &crate::schedule::Spec) -> Result<()> {
    let cwd = state.root.parent().ok_or("missing scheduler state path")?;
    let mut refused = Vec::new();
    for agent in &spec.agents {
        match Session::scheduled_provider_available(agent, cwd) {
            Ok(()) => return Ok(()),
            Err(error) => refused.push(format!("{agent} · {error}")),
        }
    }
    Err(refused.join(" · ").into())
}

pub(super) fn conflict(state: &State, path: &Path, scheduled: bool) -> Option<String> {
    if let Some(tree) = state.reclaiming.lock().unwrap().as_deref()
        && (path.starts_with(tree) || tree.starts_with(path))
    {
        return Some(tree.display().to_string());
    }
    let sessions: Vec<_> = state.sessions.read().unwrap().values().cloned().collect();
    sessions.iter().find_map(|session| {
        let occupied = (scheduled || session.schedule.is_some()) && session.workspace_unconfirmed();
        let directory = session.provider_directory();
        (occupied && (path.starts_with(directory) || directory.starts_with(path)))
            .then(|| directory.display().to_string())
    })
}

struct Scheduled<'a> {
    state: &'a State,
}

impl Scheduled<'_> {
    fn exact(&self, session: &str, attempt: &str) -> Option<Arc<Session>> {
        let session = self.state.session(&json!({"session_id":session})).ok()?;
        session
            .schedule
            .as_ref()
            .filter(|binding| binding.attempt_id == attempt)?;
        Some(session)
    }

    fn by_operation(&self, operation: &str) -> Option<Arc<Session>> {
        self.state
            .sessions
            .read()
            .unwrap()
            .values()
            .find(|s| {
                s.schedule
                    .as_ref()
                    .is_some_and(|binding| binding.operation_id == operation)
            })
            .cloned()
    }

    fn public_id(&self, session: &Session) -> String {
        format!("{}/{}", self.state.endpoint, session.id)
    }
}

impl Backend for Scheduled<'_> {
    fn launch(&self, launch: Launch<'_>) -> LaunchOutcome {
        let Some(socket) = self.state.schedule_socket.as_ref() else {
            return LaunchOutcome::Refused("scheduled worker receipt socket is unavailable".into());
        };
        if !matches!(launch.agent, "codex" | "agy" | "claude") {
            return LaunchOutcome::Refused(format!(
                "{} has no qualified native scheduling route in this build",
                launch.agent
            ));
        }
        let (Some(root), workspace) = (self.state.root.parent(), Path::new(launch.workspace))
        else {
            return LaunchOutcome::Refused("missing scheduler state path".into());
        };
        if workspace.starts_with(root) || root.starts_with(workspace) {
            return LaunchOutcome::Refused(
                "choose a directory outside the Swarm state and its ancestors".into(),
            );
        }
        let prepared = match Session::prepare_scheduled(&launch, socket) {
            Ok(plan) => plan,
            Err(e) => return LaunchOutcome::Refused(e.to_string()),
        };
        let session = match self.state.reserve_prepared(prepared, true, None, None) {
            Ok(session) => session,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                return LaunchOutcome::Busy(e.to_string());
            }
            Err(e) => return LaunchOutcome::Refused(e.to_string()),
        };
        // The attempt and operation are persisted in the reservation before the shim receives its launch pipe.
        match self.state.start(&session) {
            Ok(_) => LaunchOutcome::Started(self.public_id(&session)),
            Err(e) if matches!(session.scheduled_state(), WorkerState::StartupRefused) => {
                LaunchOutcome::Refused(e.to_string())
            }
            Err(e) => LaunchOutcome::Unknown(e.to_string()),
        }
    }

    fn reconcile(&self, operation: &str) -> Option<String> {
        let session = self.by_operation(operation)?;
        // A durable reservation fences a second dispatch. A live handshake or verified exit can resolve it.
        if matches!(session.scheduled_state(), WorkerState::Unknown) {
            return None;
        }
        Some(self.public_id(&session))
    }

    fn session(&self, session: &str, attempt: &str) -> Option<WorkerState> {
        Some(self.exact(session, attempt)?.scheduled_state())
    }

    fn stop(&self, session: &str, attempt: &str) -> Result<()> {
        self.exact(session, attempt)
            .ok_or("scheduled worker binding changed")?
            .kill()?;
        Ok(())
    }

    fn reap_completed(&self, session: &str, attempt: &str) -> Result<()> {
        let worker = self
            .exact(session, attempt)
            .ok_or("scheduled worker binding changed")?;
        if !worker.workspace_unconfirmed() {
            return Ok(());
        }
        match worker
            .status_exchange(&json!({"type":"schedule_reap","attempt":attempt,"session":session}))
        {
            Ok(reply) if reply["type"] == "busy" => return Ok(()),
            Ok(reply) if reply["type"] == "ok" => {}
            _ if !worker.workspace_unconfirmed() => return Ok(()),
            Ok(reply) => return Err(field(&reply, "error").to_owned().into()),
            Err(err) => return Err(err.into()),
        }
        worker.wait_verified_exit()?;
        Ok(())
    }

    fn workspace_available(&self, path: &str) -> Result<bool> {
        Ok(conflict(self.state, Path::new(path), true).is_none())
    }

    fn send_prompt(
        &self,
        session: &str,
        attempt: &str,
        text: &str,
        begin: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.exact(session, attempt)
            .ok_or("scheduled worker binding changed")?
            .send_scheduled(self.state, session, attempt, text, begin)
    }

    fn closing_matches(&self, session: &str, attempt: &str, summary: &str) -> bool {
        self.exact(session, attempt)
            .is_some_and(|worker| worker.scheduled_closing(session, attempt, summary))
    }

    fn completed_idle(&self, session: &str, attempt: &str) -> bool {
        self.exact(session, attempt).is_some_and(|worker| {
            worker
                .status_exchange(
                    &json!({"type":"schedule_idle","attempt":attempt,"session":session}),
                )
                .is_ok_and(|reply| reply["type"] == "ok")
        })
    }

    fn project(&self, session: &str, attempt: &str) -> Result<()> {
        let session = self
            .exact(session, attempt)
            .ok_or("scheduled worker binding changed")?;
        if session.project_schedule()? {
            self.state.publish(&session);
        }
        Ok(())
    }

    fn handoff(&self, session: &str, attempt: &str) -> String {
        self.exact(session, attempt)
            .and_then(|worker| worker.scheduled_handoff(session, attempt))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::reclaim::tests::Fixture;
    use std::{collections::BTreeMap, process::Command};

    const CASE: &str =
        "supervisor::scheduling::tests::a_tick_reclaims_in_the_background_only_when_enabled";

    fn supervisor(root: &Path) -> Arc<State> {
        let sessions = root.join("rust-v1");
        runtime::private_dir(&sessions).unwrap();
        Arc::new(super::super::manager_reservation_tests::fixture(
            &sessions,
            BTreeMap::new(),
        ))
    }

    fn tick(state: &Arc<State>) {
        handle(state, &json!({"op":"schedule_tick"}), &["schedule"]).unwrap();
    }

    #[test]
    fn a_tick_reclaims_in_the_background_only_when_enabled() {
        // The ownership inventory reads the account's own configuration, so isolate it.
        let Some(home) = std::env::var_os("SWARM_TEST_RECLAIM_HOME") else {
            let home =
                crate::test_temp::root().join(format!("rc-{}", runtime::random_id().unwrap()));
            runtime::private_dir(&home).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", CASE])
                .env("SWARM_TEST_RECLAIM_HOME", &home)
                .env("SWARM_DAEMON_STATE", home.join("unused"))
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .status()
                .unwrap();
            std::fs::remove_dir_all(&home).unwrap();
            assert!(status.success());
            return;
        };
        assert!(Path::new(&home).is_dir());
        let fixture = Fixture::new();
        let (_, tree) = fixture.oldest();
        let state = supervisor(&fixture.state);
        let reclaimed = |within: Duration| {
            let end = Instant::now() + within;
            while tree.exists() && Instant::now() < end {
                thread::sleep(Duration::from_millis(20));
            }
            !tree.exists()
        };

        tick(&state);
        assert!(!reclaimed(Duration::from_secs(1)), "off by default");
        reclaim::set_enabled(&fixture.state, true).unwrap();

        // A session without a verified exit keeps the worktree and the pass rests.
        let (id, token) = ("0123456789abcdef01234567", "fedcba9876543210fedcba98");
        let session = state.root.join(id);
        runtime::private_dir(&session).unwrap();
        let record =
            json!({"schema":1,"id":id,"token":token,"cwd":tree,"provider":{"name":"codex"}});
        runtime::write_json(&session.join("session.json"), &record).unwrap();
        tick(&state);
        let end = Instant::now() + Duration::from_secs(20);
        while Instant::now() < end
            && state
                .reclaim_after
                .try_lock()
                .is_ok_and(|after| after.is_none())
        {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(state.reclaim_after.lock().unwrap().take().is_some());
        assert!(tree.exists());

        let exit = json!({"token":token,"error":"refused before launch"});
        runtime::write_json(&session.join("exit.json"), &exit).unwrap();
        tick(&state);
        assert!(reclaimed(Duration::from_secs(20)));
        let end = Instant::now() + Duration::from_secs(5);
        while state.reclaiming.lock().unwrap().is_some() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(*state.reclaiming.lock().unwrap(), None);
    }

    #[test]
    fn no_session_can_start_in_a_worktree_being_removed() {
        let root = crate::test_temp::root().join(format!("rh-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let state = supervisor(&root);
        let tree = Path::new("/scheduled/run");
        *state.reclaiming.lock().unwrap() = Some(tree.into());
        for scheduled in [false, true] {
            assert!(conflict(&state, &tree.join("sub"), scheduled).is_some());
            assert!(conflict(&state, Path::new("/scheduled/other"), scheduled).is_none());
        }
        *state.reclaiming.lock().unwrap() = None;
        assert!(conflict(&state, tree, true).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_damaged_setting_or_catalog_never_fails_the_tick() {
        let fixture = Fixture::new();
        let (_, tree) = fixture.oldest();
        let state = supervisor(&fixture.state);
        std::fs::write(fixture.state.join("worktree-cleanup.json"), "broken").unwrap();
        tick(&state);
        thread::sleep(Duration::from_millis(300));
        assert!(tree.exists());
    }
}
