//! A Claude dispatcher whose native input is permanently retired can never take Discord
//! input again. Stop it, so its connector replaces it instead of waiting on it forever.
use super::*;

use crate::providers::claude_input::Custody;

/// How long a running turn may finish, or silent plugins may answer again.
const TURN_GRACE: Duration = Duration::from_secs(120);

pub(super) fn stop(state: &State, since: &mut Option<Instant>) {
    let custody = match &state.claude_broker {
        Some(broker) if state.manager => broker.custody(),
        _ => Custody::Live,
    };
    if custody == Custody::Live {
        *since = None;
        return;
    }
    let waited = since.get_or_insert_with(Instant::now).elapsed() >= TURN_GRACE;
    // Hold the terminal so nobody attaches between this check and the stop.
    let Ok(owner) = state.control.try_lock() else {
        return;
    };
    if *owner != 0 || manager_terminal::unresolved(state) {
        return;
    }
    let idle = || {
        runtime::read_json(&state.dir.join("observation.json")).is_ok_and(|observed| {
            observed["token"] == state.token && observed["status"]["Turn"] == "idle"
        })
    };
    if waited || custody == (Custody::Lost { settled: true }) && idle() {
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
        let observed = json!({"token":"token","status":{"Process":"running","Turn":turn,"Interaction":"none"}});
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
    fn a_running_turn_gets_time_to_finish_but_not_forever() {
        check("turn", |state, since| {
            turn(state, "active");
            stop(state, since);
            assert!(!stopped(state));
            *since = Some(Instant::now() - TURN_GRACE);
            stop(state, since);
            assert!(stopped(state));
        });
    }
}
