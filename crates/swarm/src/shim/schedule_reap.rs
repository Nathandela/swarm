//! Claim an idle scheduled worker's stop under the same lock as its inputs.
use super::{ProviderObservation, State, codex_backend, codex_receipt, field, runtime, terminate};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

const INTENT: &str = "schedule-reap.json";

pub(super) fn require_open(state: &State) -> io::Result<()> {
    if state.schedule.is_none() {
        return Ok(());
    }
    match fs::symlink_metadata(state.dir.join(INTENT)) {
        Ok(_) => Err(io::Error::other("scheduled worker is stopping")),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(super) fn request(state: &State, request: &Value) -> io::Result<()> {
    if let Some(sender) = &state.semantic {
        let (answer, reply) = mpsc::sync_channel(1);
        sender
            .try_send(codex_backend::Action::ReapSchedule {
                request: request.clone(),
                not_after: Instant::now() + Duration::from_secs(1),
                answer,
            })
            .map_err(io::Error::other)?;
        return reply
            .recv_timeout(Duration::from_millis(1500))
            .map_err(io::Error::other)?;
    }
    claim(state, request, true)
}

fn idle_status(status: &Value) -> bool {
    status["Process"] == "running"
        && status["Turn"] == "idle"
        && status["Interaction"] == "none"
        && ["Attention", "ObservationGap", "NativeWorkUnknown"]
            .iter()
            .all(|flag| status.get(flag).is_none_or(|value| value == false))
}

fn claude_observation_matches(observed: &ProviderObservation, saved: &Value) -> bool {
    observed.conversation.as_deref() == saved["conversation_id"].as_str()
        && observed.state.status() == saved["status"]
}

/// A `schedule_idle` request runs the same checks without claiming the stop. It precedes the
/// projection of the completion, which only an actual stop requires.
pub(super) fn claim(state: &State, request: &Value, native_idle: bool) -> io::Result<()> {
    let busy = || {
        io::Error::new(
            ErrorKind::WouldBlock,
            "scheduled worker is not verifiably idle",
        )
    };
    let probe = request["type"] == "schedule_idle";
    let _control = state.control.try_lock().map_err(|_| busy())?;
    let binding = state
        .schedule
        .as_ref()
        .filter(|b| request["attempt"] == b.attempt_id)
        .ok_or_else(|| io::Error::other("scheduled worker binding changed"))?;
    if !native_idle
        || *_control != 0
        || state.terminal_input.load(Ordering::Acquire)
        || state.context_guard_busy.load(Ordering::Acquire)
    {
        return Err(busy());
    }
    // A failed observation write can leave an older idle row on disk.
    let claude = (state.provider == "claude").then(|| state.observations.lock().unwrap());
    let meta = runtime::read_json(&state.dir.join("session.json"))?;
    let prompt = runtime::read_json(&state.dir.join("schedule-prompt.json"))?;
    let observation = runtime::read_json(&state.dir.join("observation.json"))?;
    let conversation = field(&observation, "conversation_id");
    let session = field(request, "session");
    let status = &observation["status"];
    if meta["token"] != state.token
        || meta["schedule"]["run_id"] != binding.run_id
        || meta["schedule"]["attempt_id"] != binding.attempt_id
        || !probe && meta["schedule_projected"] != true
        || state.manager
        || meta["role"] == "manager"
        || !meta["lineage"]["worker_discussion"].is_null()
        || !meta["worker_discussion"].is_null()
        || prompt["attempt"] != binding.attempt_id
        || prompt["session"] != session
        || prompt["conversation_id"] != conversation
        || !codex_receipt::canonical_thread(conversation)
        || state.provider == "claude"
            && state.dir.join("claude-thread-changed.json").try_exists()?
        || observation["token"] != state.token
        || !idle_status(status)
        || claude
            .as_deref()
            .is_some_and(|live| !claude_observation_matches(live, &observation))
        || state.provider == "agy"
            && (observation["phase"] != "finished"
                || observation["attempt"] != binding.attempt_id
                || field(&prompt, "operation").is_empty()
                || observation["operation"] != prompt["operation"]
                || state.screen.lock().unwrap().agy_pending.is_some())
    {
        return Err(busy());
    }
    if codex_receipt::require_resolved(
        &state.dir,
        session,
        &state.token,
        conversation,
        &state.provider,
    )
    .is_err()
    {
        return Err(busy());
    }
    if probe {
        // An exiting worker keeps its last idle observation until the shim reports the exit.
        return super::worker_live(state).map_err(|_| busy());
    }
    let intent = json!({
        "token":state.token, "run":binding.run_id, "attempt":binding.attempt_id,
        "conversation_id":conversation,
    });
    let path = state.dir.join(INTENT);
    match runtime::read_json(&path) {
        Ok(saved) if saved == intent => File::open(&state.dir)?.sync_all()?,
        Err(err) if err.kind() == ErrorKind::NotFound => runtime::write_json(&path, &intent)?,
        _ => return Err(io::Error::other("conflicting scheduled worker stop intent")),
    }
    terminate(state)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    #[test]
    fn stale_idle_hook_records_do_not_authorize_reaping() {
        let mut observed = ProviderObservation {
            conversation: Some("conversation".into()),
            ..ProviderObservation::default()
        };
        observed.state.apply("Stop", &json!({}));
        let saved = json!({"conversation_id":"conversation", "status":observed.state.status()});
        assert!(idle_status(&saved["status"]));
        assert!(claude_observation_matches(&observed, &saved));
        observed.state.apply("UserPromptSubmit", &json!({}));
        assert!(!claude_observation_matches(&observed, &saved));

        for flag in ["Attention", "ObservationGap", "NativeWorkUnknown"] {
            let mut status = saved["status"].clone();
            status[flag] = Value::Null;
            assert!(!idle_status(&status));
        }
    }

    const CONVERSATION: &str = "11111111-1111-4111-8111-111111111111";

    pub(in crate::shim) fn worker(dir: &std::path::Path) -> State {
        let binding = crate::schedule::worker::Binding {
            run_id: "run".into(),
            attempt_id: "attempt".into(),
            operation_id: "schedule:operation".into(),
            authority: "agent-default".into(),
        };
        runtime::write_json(
            &dir.join("session.json"),
            &json!({"token":"token","schedule":{"run_id":"run","attempt_id":"attempt"}}),
        )
        .unwrap();
        runtime::write_json(
            &dir.join("schedule-prompt.json"),
            &json!({"token":"token","operation":"prompt","session":"ep/worker",
                "attempt":"attempt","conversation_id":CONVERSATION}),
        )
        .unwrap();
        State {
            token: "token".into(),
            hook_token: "hook".into(),
            provider: "claude".into(),
            semantic: None,
            agy_broker: None,
            claude_broker: None,
            schedule: Some(binding),
            claude_go_resume_path: None,
            claude_schedule: Some(CONVERSATION.into()),
            manager: false,
            manager_terminal: Default::default(),
            terminal_input: false.into(),
            context_guard_busy: false.into(),
            context_guard_activity: 0.into(),
            opencode: None,
            dir: dir.to_owned(),
            working_dir: dir.to_owned(),
            observations: std::sync::Mutex::new(ProviderObservation {
                claude_dispatch: Some(("prompt".into(), "paste-hash".into())),
                ..ProviderObservation::default()
            }),
            master: File::open("/dev/null").unwrap(),
            screen: std::sync::Mutex::new(super::super::ScreenState {
                parser: vt100::Parser::new(24.try_into().unwrap(), 80.try_into().unwrap(), 0),
                mouse: crate::terminal_mouse::Tracker::new(crate::terminal_mouse::Modes::at_reset()),
                subscriber: None,
                agy_pending: None,
                output_at: std::time::Instant::now(),
            }),
            control: std::sync::Mutex::new(0),
            generation: 1.into(),
            child: std::sync::Mutex::new(Some(
                std::process::Command::new("sleep")
                    .arg("60")
                    .spawn()
                    .unwrap(),
            )),
            terminate_at: std::sync::Mutex::new(None),
        }
    }

    fn hook(state: &State, event: &str, conversation: &str, mut payload: Value) {
        payload["hook_event_name"] = json!(event);
        payload["session_id"] = json!(conversation);
        payload["cwd"] = json!(state.dir.canonicalize().unwrap());
        let (mut stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        super::super::hook_observation(
            &mut stream,
            state,
            &json!({"event":event,"token":"hook","payload":payload}),
        )
        .unwrap();
    }

    fn idle(state: &State) -> io::Result<()> {
        request(
            state,
            &json!({"type":"schedule_idle","attempt":"attempt","session":"ep/worker"}),
        )
    }

    #[test]
    fn a_later_claude_turn_proves_idle_without_replacing_the_opening_reply() {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("swarm-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let mut state = worker(&root);
        state.working_dir = root.canonicalize().unwrap();
        let first = "22222222-2222-4222-8222-222222222222";
        let later = "33333333-3333-4333-8333-333333333333";
        let refused = |state: &State| {
            assert_eq!(idle(state).unwrap_err().kind(), ErrorKind::WouldBlock);
        };

        hook(
            &state,
            "UserPromptSubmit",
            CONVERSATION,
            json!({"prompt_id":first,"scheduled_paste_hash":"paste-hash"}),
        );
        refused(&state);
        hook(
            &state,
            "Stop",
            CONVERSATION,
            json!({"prompt_id":first,"last_assistant_message":"Waiting for the test run."}),
        );
        // A background notification starts another turn, which carries the real closing message.
        hook(
            &state,
            "UserPromptSubmit",
            CONVERSATION,
            json!({"prompt_id":later}),
        );
        refused(&state);
        hook(
            &state,
            "Stop",
            CONVERSATION,
            json!({"prompt_id":later,"last_assistant_message":"Artifact ready"}),
        );
        let finish = runtime::read_json(&root.join("schedule-finish.json")).unwrap();
        assert_eq!(finish["text"], "Waiting for the test run.");
        idle(&state).unwrap();
        assert!(!root.join(INTENT).exists(), "a probe must not claim a stop");
        assert!(state.terminate_at.lock().unwrap().is_none());

        // The same worker still cannot be stopped before its completion is projected.
        assert_eq!(
            request(
                &state,
                &json!({"type":"schedule_reap","attempt":"attempt","session":"ep/worker"})
            )
            .unwrap_err()
            .kind(),
            ErrorKind::WouldBlock
        );
        assert!(request(&state, &json!({"type":"schedule_idle","attempt":"other"})).is_err());

        state.terminal_input.store(true, Ordering::Release);
        refused(&state);
        state.terminal_input.store(false, Ordering::Release);
        *state.control.lock().unwrap() = 1;
        refused(&state);
        *state.control.lock().unwrap() = 0;

        hook(
            &state,
            "PermissionRequest",
            CONVERSATION,
            json!({"prompt_id":later}),
        );
        refused(&state);
        hook(
            &state,
            "Stop",
            CONVERSATION,
            json!({"prompt_id":later,"last_assistant_message":"Artifact ready"}),
        );
        idle(&state).unwrap();
        hook(
            &state,
            "Stop",
            "44444444-4444-4444-8444-444444444444",
            json!({"prompt_id":later}),
        );
        refused(&state);
        reap(&state);
        fs::remove_dir_all(root).unwrap();
    }

    fn reap(state: &State) {
        let mut child = state.child.lock().unwrap().take().unwrap();
        let _ = child.kill();
        child.wait().unwrap();
    }

    #[test]
    fn an_exiting_worker_is_not_idle_even_with_an_idle_observation() {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("swarm-exiting-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let mut state = worker(&root);
        state.working_dir = root.canonicalize().unwrap();
        hook(&state, "Stop", CONVERSATION, json!({}));
        idle(&state).unwrap();

        *state.terminate_at.lock().unwrap() = Some(Instant::now());
        let stopping = idle(&state);
        *state.terminate_at.lock().unwrap() = None;
        state
            .child
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .kill()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !super::super::pty::child_exited(state.child.lock().unwrap().as_ref().unwrap())
            .unwrap()
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let exited = idle(&state);
        reap(&state);
        let gone = idle(&state);
        fs::remove_dir_all(root).unwrap();
        for (case, result) in [("stopping", stopping), ("exited", exited), ("gone", gone)] {
            assert_eq!(
                result.map_err(|error| error.kind()),
                Err(ErrorKind::WouldBlock),
                "{case}"
            );
        }
    }
}
