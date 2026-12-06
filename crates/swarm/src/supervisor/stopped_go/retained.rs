// A historical launch can identify its stopped writers without qualifying the
// old manager tools, worker prompt, or native thread for execution under Rust.
use super::{
    StoppedUse, absent_sidefiles, executable_binding, field, local_id, read_launch, stopped_custody,
};
use serde_json::{Value, json};
use std::{fs::File, io, path::Path};

pub(super) const READ_ONLY: &str =
    "Retained Go history is read-only. Resume requires the original Go supervisor.";

pub(super) fn kind(meta: &Value) -> Option<&'static str> {
    if meta["schema_version"] != 1 || meta["agent_type"] != "codex" {
        return None;
    }
    let parent = field(meta, "spawned_from");
    let previous = field(meta, "resumed_from");
    if [parent, previous]
        .iter()
        .any(|id| !id.is_empty() && (!local_id(id) || *id == meta["id"]))
    {
        return None;
    }
    match (field(meta, "role"), field(meta, "spawn_intent")) {
        ("manager", "")
            if meta["manager_native_cli"] == true
                && !field(meta, "manager_replay_id").is_empty()
                && !field(meta, "manager_conversation_id").is_empty() =>
        {
            Some("manager")
        }
        ("", "delegate") if !parent.is_empty() => Some("delegate"),
        ("", "handoff") if !parent.is_empty() => Some("handoff"),
        ("", "") if !previous.is_empty() => Some("resumed"),
        _ => None,
    }
}

pub(super) fn verify(dir: &File, meta: &Value) -> io::Result<()> {
    if meta["status"]["Process"] != "exited" {
        return Err(io::Error::other(
            "retained Go history requires a stopped session",
        ));
    }
    if !super::valid_inspection_status(meta)
        || meta["status"]["NativeWorkUnknown"] == true
        || !meta["login_runtime"].is_null()
        || !meta["account_binding"].is_null()
        || !meta["opencode_binding"].is_null()
        || meta["roster_hidden"] == true
        || [
            "scheduled_completed",
            "schedule_projected",
            "schedule_exhausted",
            "hermes_native",
        ]
        .iter()
        .any(|key| !meta[*key].is_null() && meta[*key] != false)
        || [
            "schedule_attempt",
            "scheduled_codex_sandbox",
            "required_runtime",
            "input_embargo",
        ]
        .iter()
        .any(|key| !meta[*key].is_null() && meta[*key] != "")
    {
        return Err(io::Error::other("unqualified Go session custody"));
    }
    absent_sidefiles(dir, &[c"rust-origin.json"])?;
    stopped_custody(dir, meta, StoppedUse::History).map(|_| ())
}

pub(super) fn launch(dir: &File, meta: &Value) -> io::Result<Value> {
    let launch = read_launch(dir)?;
    let original = Path::new(field(&launch, "session_dir"));
    let socket = original.join("codex.sock");
    let address = format!("unix://{}", socket.display());
    let cwd = match field(meta, "agent_cwd") {
        "" => field(meta, "cwd"),
        path => path,
    };
    if !original.is_absolute()
        || original.file_name().and_then(|n| n.to_str()) != meta["id"].as_str()
        || launch["session_id"] != meta["id"]
        || launch["socket_path"] != json!(original.join("shim.sock"))
        || launch["native_provider"] != "codex"
        || meta["shim_wire_version"] != 2
        || !Path::new(cwd).is_absolute()
        || launch["cwd"] != cwd
        || launch["backend_cwd"] != cwd
        || !executable_binding(meta, &launch, "codex")
        || launch["backend_program"] != launch["cli_identity"]["path"]
        || launch["backend_socket_path"] != json!(socket)
        || !launch["backend_args"].as_array().is_some_and(|args| {
            args.starts_with(&[json!("app-server"), json!("--listen"), json!(address)])
                && args[3..]
                    .chunks(2)
                    .all(|pair| matches!(pair, [flag, value] if flag == "-c" && value.is_string()))
        })
        || launch["backend_agent_args"] != json!(["--remote", address])
        || !launch["login_runtime"].is_null()
        || !launch["account_binding"].is_null()
    {
        return Err(io::Error::other(
            "retained Go launch disagrees with session or backend identity",
        ));
    }
    Ok(launch)
}
