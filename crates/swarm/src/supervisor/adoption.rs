//! A prepare and its single commit must use the same authenticated connection.
use super::{SESSION_LIMIT, Session, State, Writer, late_mail_peer, reply, runtime, session};
use crate::{
    ipc::{self, field},
    socket::DeadlineReader,
    upgrade::transaction::handoff,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::net::UnixStream,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) const CAP: &str = "owner-adoption-v1";

/// Until the controller clears the journal only hello and the census may proceed.
pub(super) fn await_confirmation(
    listener: &std::os::unix::net::UnixListener,
    state: &Arc<State>,
) -> io::Result<()> {
    let (prefix, _) = crate::upgrade::identify()?.ok_or_else(refused)?;
    listener.set_nonblocking(true)?;
    while handoff::pending(&prefix)? {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                let state = Arc::clone(state);
                std::thread::spawn(move || {
                    let _ = super::connection(stream, &state, true);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25))
            }
            Err(e) => return Err(e),
        }
    }
    listener.set_nonblocking(false)
}

fn refused() -> io::Error {
    io::Error::other("supervisor adoption custody is unproven")
}

#[derive(PartialEq)]
pub(super) struct Bindings {
    state_lock: [u64; 2],
    daemon: [u64; 2],
    receipt: [u64; 2],
}

pub(super) fn bindings(root: &Path, socket: &Path, receipt: &Path) -> io::Result<Bindings> {
    let parent = socket.parent().ok_or_else(refused)?.canonicalize()?;
    let identity = |path: &Path| {
        late_mail_peer::socket_identity(&parent.join(path.file_name().ok_or_else(refused)?))
    };
    Ok(Bindings {
        state_lock: runtime::held_lock_identity(&root.join(".rust-state-writer.lock"))?
            .ok_or_else(refused)?,
        daemon: identity(socket)?,
        receipt: identity(receipt)?,
    })
}

fn collect(state: &State) -> io::Result<Value> {
    let root = state.root.parent().ok_or_else(refused)?;
    let receipt = state.schedule_socket.as_deref().ok_or_else(refused)?;
    if state.bindings.as_ref() != Some(&bindings(root, &state.socket, receipt)?)
        || state.late_route != late_mail_peer::route(root, &state.socket)?
    {
        return Err(refused());
    }
    census(&state.root, &state.sessions.read().unwrap(), false)
}

fn member(id: &str, owner: &Value) -> Value {
    json!({"id":id, "pid":owner["pid"], "birth":owner["birth"],
        "owner_sha256":format!("{:x}",Sha256::digest(owner.to_string())),
        "token_sha256":format!("{:x}",Sha256::digest(field(owner,"token")))})
}

fn checked(entries: &Value) -> io::Result<&[Value]> {
    let entries = entries.as_array().ok_or_else(refused)?;
    if entries.len() > SESSION_LIMIT
        || entries
            .windows(2)
            .any(|w| field(&w[0], "id") >= field(&w[1], "id"))
        || entries.iter().any(|row| {
            !runtime::valid_id(field(row, "id"))
                || !matches!(row["pid"].as_u64(), Some(2..=2147483647))
                || !matches!(row["birth"].as_u64(), Some(1..))
                || ["token_sha256", "owner_sha256"].iter().any(|key| {
                    let hash = field(row, key);
                    hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
                })
        })
    {
        return Err(refused());
    }
    Ok(entries)
}

/// A disappeared process is insufficient. Require the exit report for that exact shim.
pub(crate) fn validate_workers(expected: &Value, observed: &Value) -> io::Result<()> {
    compare(
        &ipc::state_path()?.canonicalize()?.join("rust-v1"),
        expected,
        observed,
    )
}

fn compare(root: &Path, expected: &Value, observed: &Value) -> io::Result<()> {
    let mut live = checked(observed)?.iter().peekable();
    for prior in checked(expected)? {
        if live.next_if_eq(&prior).is_some() {
            continue;
        }
        let id = field(prior, "id");
        let dir = root.join(id);
        if !fs::symlink_metadata(&dir)?.is_dir() {
            return Err(refused());
        }
        let owner = runtime::read_json(&dir.join("owner.json"))?;
        let token = field(&owner, "token");
        let reservation = runtime::read_json(&dir.join("session.json"))?;
        if !runtime::valid_id(token)
            || member(id, &owner) != *prior
            || reservation["token"] != token
            || reservation["id"] != id
            || !session::owner_gone(&dir, token)?
        {
            return Err(refused());
        }
        session::exit_report(&dir, token)?;
    }
    if live.next().is_some() {
        return Err(refused());
    }
    Ok(())
}

pub(super) fn census(
    root: &Path,
    rows: &BTreeMap<String, Arc<Session>>,
    loading: bool,
) -> io::Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let state = root.parent().ok_or_else(refused)?;
    if crate::refresh::legacy_requires_recovery(state)?
        || crate::refresh::records(state)?["records"]
            .as_object()
            .ok_or_else(refused)?
            .values()
            .any(|r| matches!(field(r, "state"), "claimed" | "waiting"))
    {
        return Err(refused());
    }
    let mut count = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if let Some(id) = entry
            .file_name()
            .to_str()
            .filter(|id| runtime::valid_id(id))
        {
            if !entry.file_type()?.is_dir() || !rows.contains_key(id) {
                return Err(refused());
            }
            count += 1;
        }
    }
    if count != rows.len() {
        return Err(refused());
    }
    let mut workers = Vec::new();
    for (id, session) in rows {
        if let Some(owner) = session.adoption_owner(deadline, loading)? {
            workers.push(member(id, &owner));
        }
        if Instant::now() >= deadline || workers.len() > SESSION_LIMIT {
            return Err(refused());
        }
    }
    Ok(Value::Array(workers))
}

fn valid_commit(commit: &Value, request: &Value, challenge: &str) -> bool {
    commit["op"] == "commit_adoption"
        && commit["endpoint_id"] == request["endpoint_id"]
        && commit["transaction"] == request["transaction"]
        && commit["challenge"] == challenge
}

pub(super) fn control(
    stream: &UnixStream,
    writer: &Writer,
    state: &State,
    request: &Value,
) -> io::Result<()> {
    let peer = late_mail_peer::peer(stream)?;
    let source = format!(
        "{}-{}",
        option_env!("SWARM_BUILD_VERSION").unwrap_or("dev"),
        option_env!("SWARM_BUILD_COMMIT").unwrap_or("dev")
    );
    if request["op"] == "adoption_status" {
        let (prefix, _) = crate::upgrade::identify()?.ok_or_else(refused)?;
        if !handoff::pending(&prefix)? {
            return Err(refused());
        }
        let _transaction = state.transactions.read().unwrap();
        let workers = collect(state)?;
        return reply(
            writer,
            state,
            json!({"op":"adoption_status","census":workers,"source":source}),
        );
    }
    if !runtime::valid_id(field(request, "transaction"))
        || request["from"] != source
        || request["lock_identity"] != json!(state.lock_identity)
        || Some(Path::new(field(request, "state_dir"))) != state.root.parent()
    {
        return Err(refused());
    }
    handoff::validate_prepare(request, peer, false)?;
    let defer = || reply(writer, state, json!({"op":"prepared","result":"deferred"}));
    // Long-lived attachments must defer the switch without delaying ordinary restart.
    let Ok(_transactions) = state.transactions.try_write() else {
        return defer();
    };
    let Ok(_attachments) = state.attachments.try_write() else {
        return defer();
    };
    let Ok(_reserve) = state.launch_gate.try_lock() else {
        return defer();
    };
    let Ok(workers) = collect(state) else {
        return defer();
    };
    let challenge = runtime::random_id()?;
    reply(
        writer,
        state,
        json!({"op":"prepared","result":"ready","census":workers,"challenge":challenge}),
    )?;
    let mut reader = DeadlineReader(stream, Instant::now() + Duration::from_secs(5));
    let commit = runtime::read_control(&mut reader)?;
    if !valid_commit(&commit, request, &challenge) || workers != collect(state)? {
        return Err(refused());
    }
    handoff::validate_prepare(request, peer, true)?;
    reply(writer, state, json!({"op":"stopping"}))?;
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_cannot_cross_endpoint_transaction_or_connection() {
        let request = json!({"endpoint_id":"owner","transaction":"operation"});
        let commit = json!({"op":"commit_adoption","endpoint_id":"owner",
            "transaction":"operation","challenge":"random"});
        assert!(valid_commit(&commit, &request, "random"));
        for field in ["op", "endpoint_id", "transaction", "challenge"] {
            let mut changed = commit.clone();
            changed[field] = json!("foreign");
            assert!(!valid_commit(&changed, &request, "random"));
        }
    }

    #[test]
    fn only_verified_exits_can_shrink_the_expected_membership() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let id = runtime::random_id()?;
        let dir = root.join(&id);
        runtime::private_dir(&dir)?;
        let token = runtime::random_id()?;
        let pid = std::process::id();
        let mut owner = json!({"token":token,"pid":pid,"birth":runtime::birth(pid)?});
        let live = member(&id, &owner);
        let prior = json!([live]);
        assert!(!prior.to_string().contains(&token));
        assert!(compare(&root, &prior, &prior).is_ok());
        assert!(compare(&root, &prior, &json!([])).is_err());
        assert!(compare(&root, &json!([]), &prior).is_err());
        assert!(compare(&root, &json!([live, live]), &prior).is_err());
        let mut changed = owner.clone();
        changed["worker_birth"] = json!(1);
        assert_ne!(member(&id, &changed), live);
        runtime::write_json(&dir.join("owner.json"), &owner)?;
        runtime::write_json(&dir.join("session.json"), &json!({"id":id,"token":token}))?;
        runtime::write_json(&dir.join("exit.json"), &json!({"token":token,"code":0}))?;
        assert!(compare(&root, &prior, &json!([])).is_err());
        owner["birth"] = json!(runtime::birth(pid)? + 1);
        runtime::write_json(&dir.join("owner.json"), &owner)?;
        assert!(compare(&root, &prior, &json!([])).is_err());
        let exited = json!([member(&id, &owner)]);
        compare(&root, &exited, &json!([]))?;
        runtime::write_json(&dir.join("exit.json"), &json!({"token":"wrong","code":0}))?;
        assert!(compare(&root, &exited, &json!([])).is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn deferred_outgoing_probe_preserves_the_exit_event() -> io::Result<()> {
        let id = runtime::random_id()?;
        let dir = crate::test_temp::root().join(&id);
        runtime::private_dir(&dir)?;
        let token = runtime::random_id()?;
        runtime::write_json(
            &dir.join("session.json"),
            &json!({
                "id":id, "schema":1, "token":token, "name":"test", "cwd":dir, "created_at":runtime::timestamp_now()
            }),
        )?;
        let session = Session::load(dir.clone())?;
        runtime::write_json(
            &dir.join("exit.json"),
            &json!({"token":token,"error":"prelaunch refusal"}),
        )?;
        assert!(session.adoption_owner(Instant::now(), false)?.is_none());
        assert!(session.reconcile());
        assert!(!session.reconcile());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn replacement_receipt_listener_cannot_inherit_custody() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        runtime::private_dir(&root)?;
        let _lock = runtime::lock(&root.join(".rust-state-writer.lock"))?;
        let daemon = root.join("owner");
        let receipt = root.join("receipt");
        let _owner = runtime::bind(&daemon)?;
        let _listener = runtime::bind(&receipt)?;
        let original = bindings(&root, &daemon, &receipt)?;
        fs::rename(&receipt, root.join("old"))?;
        let _other = runtime::bind(&receipt)?;
        assert!(original != bindings(&root, &daemon, &receipt)?);
        fs::remove_dir_all(root)
    }

    #[test]
    fn omitted_session_directory_blocks_adoption() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let dir = root.join("rust-v1");
        runtime::private_dir(&dir)?;
        assert_eq!(census(&dir, &BTreeMap::new(), false)?, json!([]));
        runtime::private_dir(&dir.join(runtime::random_id()?))?;
        assert!(census(&dir, &BTreeMap::new(), false).is_err());
        fs::remove_dir_all(root)
    }
}
