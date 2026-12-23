//! A Claude dispatcher whose native input is permanently retired can never take Discord
//! input again. Stop it, so its connector replaces it instead of waiting on it forever.
use super::*;

use crate::providers::claude_input::Custody;

/// How long silent plugins may take to answer again, or a turn to show it is still working.
const GRACE: Duration = Duration::from_secs(120);

pub(super) fn stop(state: &State, since: &mut Option<Instant>) {
    let Some(broker) = state.claude_broker.as_ref().filter(|_| state.manager) else {
        return;
    };
    // Hold the terminal so nobody attaches between these checks and the stop.
    let Ok(owner) = state.control.try_lock() else {
        return;
    };
    let custody = broker.custody();
    if custody == Custody::Live || *owner != 0 || manager_terminal::unresolved(state) {
        *since = None;
        return;
    }
    let waited = since.get_or_insert_with(Instant::now).elapsed() >= GRACE;
    let observed = runtime::read_json(&state.dir.join("observation.json")).unwrap_or(Value::Null);
    let status = &observed["status"];
    if matches!(field(status, "Interaction"), "permission" | "prompt") {
        return;
    }
    let idle = observed["token"] == state.token && status["Turn"] == "idle";
    // A working turn keeps drawing. One that has stopped drawing will not finish either.
    let silent = state.screen.lock().unwrap().output_at.elapsed() >= GRACE;
    if idle && custody == (Custody::Lost { settled: true }) || waited && (idle || silent) {
        let _ = terminate(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatcher(dir: &Path) -> State {
        let mut state = schedule_reap::tests::worker(dir);
        state.manager = true;
        state.claude_broker = Some(providers::claude_input::Broker::fixture_retired(dir));
        turn(&state, "idle");
        state
    }

    fn turn(state: &State, turn: &str) {
        observe(state, turn, "none");
    }

    fn observe(state: &State, turn: &str, interaction: &str) {
        let observed = json!({"token":"token","status":{"Process":"running","Turn":turn,"Interaction":interaction}});
        runtime::write_json(&state.dir.join("observation.json"), &observed).unwrap();
    }

    fn stopped(state: &State) -> bool {
        state.terminate_at.lock().unwrap().is_some()
    }

    fn check(name: &str, test: impl Fn(&State, &mut Option<Instant>)) {
        let dir =
            crate::test_temp::root().join(format!("{name}-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&dir).unwrap();
        let state = dispatcher(&dir);
        test(&state, &mut None);
        let mut child = state.child.lock().unwrap().take().unwrap();
        let _ = child.kill();
        child.wait().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_idle_retired_dispatcher_is_stopped() {
        check("lost", |state, since| {
            stop(state, since);
            assert!(stopped(state));
        });
    }

    #[test]
    fn nobody_can_attach_to_a_dispatcher_that_is_stopping() {
        check("attach", |state, since| {
            stop(state, since);
            let (stream, person) = UnixStream::pair().unwrap();
            drop(person);
            let refused = attach(stream, state, false).unwrap_err();
            assert_eq!(refused.to_string(), "manager is stopping");
        });
    }

    #[test]
    fn an_input_awaiting_its_outcome_is_settled_before_the_stop() {
        check("unsettled", |state, since| {
            state.claude_broker.as_ref().unwrap().fixture_unsettled();
            stop(state, since);
            assert!(!stopped(state));
        });
    }

    #[test]
    fn a_healthy_or_ordinary_session_is_never_stopped() {
        check("healthy", |state, since| {
            state.claude_broker.as_ref().unwrap().fixture_restore();
            stop(state, since);
            assert!(!stopped(state) && since.is_none());
        });
    }

    #[test]
    fn a_person_using_the_terminal_keeps_the_dispatcher_running() {
        check("attached", |state, since| {
            *state.control.lock().unwrap() = 7;
            stop(state, since);
            assert!(!stopped(state));
            *state.control.lock().unwrap() = 0;
            state.manager_terminal.lock().unwrap().fixture_draft();
            stop(state, since);
            assert!(!stopped(state), "an unsent draft was discarded");
        });
    }

    #[test]
    fn a_turn_still_producing_output_is_left_to_finish() {
        check("turn", |state, since| {
            turn(state, "active");
            stop(state, since);
            assert!(!stopped(state));
            *since = Some(Instant::now() - GRACE);
            stop(state, since);
            assert!(!stopped(state), "a working turn was interrupted");
            state.screen.lock().unwrap().output_at = Instant::now() - GRACE;
            stop(state, since);
            assert!(stopped(state));
        });
    }

    #[test]
    fn a_question_waiting_for_a_person_is_not_an_idle_dispatcher() {
        check("question", |state, since| {
            observe(state, "idle", "permission");
            stop(state, since);
            assert!(!stopped(state));
            *since = Some(Instant::now() - GRACE);
            state.screen.lock().unwrap().output_at = Instant::now() - GRACE;
            stop(state, since);
            assert!(!stopped(state), "the question was discarded");
        });
    }

    #[test]
    fn time_spent_attached_does_not_count_as_silence() {
        check("detach", |state, since| {
            turn(state, "active");
            state.screen.lock().unwrap().output_at = Instant::now() - GRACE;
            *since = Some(Instant::now() - GRACE);
            *state.control.lock().unwrap() = 7;
            stop(state, since);
            *state.control.lock().unwrap() = 0;
            stop(state, since);
            assert!(!stopped(state));
        });
    }
}
