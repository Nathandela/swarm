//! Claim an idle scheduled worker's stop under the same lock as its inputs.
use super::{State, codex_backend, codex_receipt, field, runtime, terminate};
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

pub(super) fn claim(state: &State, request: &Value, native_idle: bool) -> io::Result<()> {
    let busy = || {
        io::Error::new(
            ErrorKind::WouldBlock,
            "scheduled worker is not verifiably idle",
        )
    };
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
    // Hold the hook observation lock through the claim on Claude.
    let _claude = (state.provider == "claude").then(|| state.observations.lock().unwrap());
    let meta = runtime::read_json(&state.dir.join("session.json"))?;
    let prompt = runtime::read_json(&state.dir.join("schedule-prompt.json"))?;
    let observation = runtime::read_json(&state.dir.join("observation.json"))?;
    let conversation = field(&observation, "conversation_id");
    let session = field(request, "session");
    let status = &observation["status"];
    if meta["token"] != state.token
        || meta["schedule"]["run_id"] != binding.run_id
        || meta["schedule"]["attempt_id"] != binding.attempt_id
        || meta["schedule_projected"] != true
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
        || status["Process"] != "running"
        || status["Turn"] != "idle"
        || status["Interaction"] != "none"
        || status["Attention"] == true
        || status["ObservationGap"] == true
        || status["NativeWorkUnknown"] == true
        || state.provider == "agy" && state.screen.lock().unwrap().agy_pending.is_some()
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
