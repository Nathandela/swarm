//! Compatible forward release activation without stopping live shims.
use super::super::{
    ADMISSION_LOCK, ensure_admission_lock, go_cutover, invalid, live_journal, owner_file, pins,
};
use super::{
    Options, Route, Stage, carry, exists, forward_adoption_eligible, matches_route, point,
    release_path, rendered, report, required, route, secure_lock, value, verify_proof_and_slot,
    verify_slot,
};
use crate::bootstrap::LIVE_SWITCH;
use crate::ipc::{self, Client, field};
use crate::supervisor::runtime;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    thread::sleep,
    time::{Duration, Instant},
};

const ADMISSION_RETRY: Duration = Duration::from_millis(500);
const RETIRE_WAIT: Duration = Duration::from_secs(5);
const ADOPT_WAIT: Duration = Duration::from_secs(15);

fn defer(opts: &Options<'_>, detail: impl AsRef<str>) -> u8 {
    let detail = detail.as_ref();
    let outcome = "deferred-live-switch";
    rendered(
        opts.json,
        json!({"outcome": outcome, "detail": detail}),
        format!("{outcome}: {detail}"),
    );
    2
}

fn lock_carry_and_admin(root: &Path) -> io::Result<(File, File)> {
    let carry_path = root.join("carry.lock");
    owner_file(&carry_path, true)?;
    let carry_lock = secure_lock(&carry_path)?;
    let admin_lock = secure_lock(&root.join("admin.lock"))?;
    Ok((carry_lock, admin_lock))
}

fn acquire_admission_ex(root: &Path) -> io::Result<File> {
    ensure_admission_lock(root)?;
    let path = root.join(ADMISSION_LOCK);
    let deadline = Instant::now() + ADMISSION_RETRY;
    loop {
        match secure_lock(&path) {
            Ok(lock) => return Ok(lock),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}

fn acquire_state_locks(state_root: &Path) -> io::Result<Vec<File>> {
    let daemon = state_root.join("daemon.lock");
    let paths = BTreeSet::from([
        daemon.clone(),
        state_root.join(".rust-state-writer.lock"),
        ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or(daemon),
    ]);
    let deadline = Instant::now() + RETIRE_WAIT;
    loop {
        let mut custody = Vec::new();
        let mut known = BTreeSet::new();
        let mut blocked = false;
        for path in &paths {
            if !exists(path)? {
                continue;
            }
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_file() {
                return Err(invalid("unsafe configured state writer lock"));
            }
            if known.insert((meta.dev(), meta.ino())) {
                match secure_lock(path) {
                    Ok(file) => custody.push(file),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        blocked = true;
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if !blocked {
            return Ok(custody);
        }
        drop(custody);
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "configured state locks are still held after supervisor retirement",
            ));
        }
        sleep(Duration::from_millis(25));
    }
}

fn wait_for_daemon_eof(client: &mut Client) -> io::Result<()> {
    let mut reader = crate::socket::DeadlineReader(client.stream(), Instant::now() + RETIRE_WAIT);
    if reader.read(&mut [0])? != 0 {
        return Err(invalid(
            "unexpected data while waiting for supervisor retirement",
        ));
    }
    Ok(())
}

fn wait_for_process_exit(pid: u32, birth: u64) -> io::Result<()> {
    let deadline = Instant::now() + RETIRE_WAIT;
    loop {
        if !pins::process_liveness(pid, birth, None)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(invalid("old supervisor process did not exit in time"));
        }
        sleep(Duration::from_millis(25));
    }
}

fn verify_private_state_root() -> io::Result<(PathBuf, [u64; 2], String)> {
    let path = ipc::state_path()?;
    let canonical = fs::canonicalize(&path)?;
    let meta = fs::symlink_metadata(&canonical)?;
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid(
            "state directory is not private and owner-controlled",
        ));
    }
    let endpoint = crate::supervisor::endpoint(&canonical);
    Ok((canonical, [meta.dev(), meta.ino()], endpoint))
}

fn write_grant(root: &Path) -> io::Result<(File, String)> {
    let token = format!("{}{}", runtime::random_id()?, runtime::random_id()?);
    let sha = super::super::archive::sha(token.as_bytes());
    let path = root.join(live_journal::GRANT_FILE);
    let tmp = root.join(format!(".swarm-grant-{}", runtime::random_id()?));
    let write = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(token.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()?;
        fs::rename(&tmp, &path)?;
        File::open(root)?.sync_all()
    })();
    if let Err(error) = write {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    let file = owner_file(&path, false)?;
    Ok((file, sha))
}

fn remove_grant(root: &Path) {
    let _ = fs::remove_file(root.join(live_journal::GRANT_FILE));
    let _ = File::open(root).and_then(|dir| dir.sync_all());
}

fn validate_inflight_against_pins(
    root: &Path,
    state_root: &Path,
    shim_pins: &BTreeMap<String, &pins::PinRecord>,
) -> io::Result<Result<(), String>> {
    let inflight_dir = root.join("inflight");
    let mut entries = Vec::new();
    for entry in fs::read_dir(&inflight_dir)? {
        entries.push(entry?.file_name().to_string_lossy().into_owned());
    }
    entries.sort();
    let mut present = BTreeSet::new();
    for name in entries {
        let Some((pid, birth)) = name
            .split_once('-')
            .and_then(|(pid, birth)| Some((pid.parse::<u32>().ok()?, birth.parse::<u64>().ok()?)))
        else {
            return Err(invalid("corrupt inflight writer marker"));
        };
        if !pins::process_liveness(pid, birth, None)? {
            // Provably dead leftover marker: never delete outside cold exclusive custody.
            continue;
        }
        if !shim_pins.contains_key(&name) {
            return Ok(Err(format!(
                "live writer {name} is not pinned for live adoption; use --activate --carry"
            )));
        }
        present.insert(name);
    }
    for (inflight, pin) in shim_pins {
        if !present.contains(inflight) {
            return Err(invalid(&format!(
                "shim pin {inflight} has no matching live inflight marker"
            )));
        }
        let session_id = pin
            .session_id
            .as_deref()
            .ok_or_else(|| invalid("shim pin missing session_id"))?;
        let owner_path = state_root
            .join("rust-v1")
            .join(session_id)
            .join("owner.json");
        let owner_meta = fs::symlink_metadata(&owner_path)?;
        let expected_owner = pin
            .owner_identity
            .ok_or_else(|| invalid("shim pin missing owner_identity"))?;
        if !owner_meta.is_file() || [owner_meta.dev(), owner_meta.ino()] != expected_owner {
            return Err(invalid("shim pin owner.json identity mismatch"));
        }
    }
    Ok(Ok(()))
}

fn verify_expected_sessions_before_switch(
    state_root: &Path,
    sessions: &[live_journal::ExpectedSession],
) -> io::Result<()> {
    for expected in sessions {
        if pins::process_liveness(expected.pid, expected.birth, None)? {
            continue;
        }
        let exit_path = state_root
            .join("rust-v1")
            .join(&expected.id)
            .join("exit.json");
        let exit = runtime::read_json(&exit_path).map_err(|_| {
            invalid(&format!(
                "session {} exited without a verified exit receipt before switch",
                expected.id
            ))
        })?;
        let token = field(&exit, "token");
        if token.is_empty() || super::super::archive::sha(token.as_bytes()) != expected.token_sha256
        {
            return Err(invalid(&format!(
                "session {} exit receipt token does not match frozen membership",
                expected.id
            )));
        }
    }
    Ok(())
}

struct AdoptTarget<'a> {
    slot: &'a str,
    version: &'a str,
    phase: &'a str,
}

fn spawn_and_confirm_adopting(
    root: &Path,
    state_root: &Path,
    socket: &Path,
    journal: &mut live_journal::Journal,
    target: AdoptTarget<'_>,
    state_locks: Vec<File>,
) -> io::Result<(usize, usize)> {
    let (grant_file, grant_sha) = write_grant(root)?;
    journal.phase = target.phase.into();
    journal.grant_token_sha256 = grant_sha;
    live_journal::save(root, journal)?;
    // Release state locks only after journal+grant are durable, while keeping admission EX.
    drop(state_locks);
    let launcher = root.join("swarm");
    let mut child = crate::bootstrap::spawn_adopting(
        &launcher,
        socket,
        state_root,
        &journal.tx_id,
        grant_file.as_raw_fd(),
    )?;
    drop(grant_file);
    let child_pid = child.id();
    let deadline = Instant::now() + ADOPT_WAIT;
    let mut ready_client = loop {
        if let Ok(client) = Client::dial(socket, &[LIVE_SWITCH])
            && client.endpoint() == journal.endpoint
            && client.build_version() == target.version
            && runtime::peer_pid(client.stream()).ok() == Some(child_pid)
        {
            break client;
        }
        if let Some(status) = child.try_wait()? {
            remove_grant(root);
            return Err(invalid(&format!(
                "adopting supervisor exited {status}; inspect daemon.log"
            )));
        }
        if Instant::now() >= deadline {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            remove_grant(root);
            return Err(invalid("adopting supervisor did not become ready in time"));
        }
        sleep(Duration::from_millis(50));
    };
    if !ready_client.supports(LIVE_SWITCH) {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        remove_grant(root);
        return Err(invalid(
            "adopting supervisor does not support readiness handshake",
        ));
    }
    let reply = ready_client.request_body(
        json!({
            "op": "owner_live_switch_ready",
            "tx_id": journal.tx_id,
            "state_dir": state_root,
            "target": target.slot,
        }),
        "owner_live_switch_ready",
    )?;
    if field(&reply, "result") != "ready" || field(&reply, "slot") != target.slot {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        remove_grant(root);
        return Err(invalid("adopting supervisor failed readiness confirmation"));
    }
    let lock_path =
        ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or_else(|| state_root.join("daemon.lock"));
    let Some(held_lock) = runtime::held_lock_identity(&lock_path)? else {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        remove_grant(root);
        return Err(invalid("adopting supervisor does not hold the daemon lock"));
    };
    if reply["lock_identity"] != json!(held_lock) {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        remove_grant(root);
        return Err(invalid("adopting supervisor lock identity mismatch"));
    }
    let adopted = reply["adopted"].as_u64().unwrap_or(0) as usize;
    let exited = reply["exited"].as_u64().unwrap_or(0) as usize;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    remove_grant(root);
    Ok((adopted, exited))
}

fn recover_source_after_pre_switch_failure(
    root: &Path,
    state_root: &Path,
    socket: &Path,
    journal: &mut live_journal::Journal,
    source_version: &str,
) -> io::Result<()> {
    // Only valid while durable route is still on `journal.source`.
    if route(root)?.active != journal.source {
        return Err(invalid(
            "cannot recover source after route already switched",
        ));
    }
    if Client::dial(socket, &[]).is_ok_and(|client| client.endpoint() == journal.endpoint) {
        remove_grant(root);
        live_journal::remove(root)?;
        return Ok(());
    }
    let state_locks = acquire_state_locks(state_root)?;
    let source_slot = journal.source.clone();
    spawn_and_confirm_adopting(
        root,
        state_root,
        socket,
        journal,
        AdoptTarget {
            slot: &source_slot,
            version: source_version,
            phase: "recovering-source",
        },
        state_locks,
    )?;
    live_journal::remove(root)?;
    Ok(())
}

fn recover(
    root: &Path,
    exe: &Path,
    opts: &Options<'_>,
    mut journal: live_journal::Journal,
) -> io::Result<u8> {
    let _admission = match acquire_admission_ex(root) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Ok(defer(
                opts,
                "a service or writer holds the admission barrier during live-switch recovery",
            ));
        }
        Err(error) => return Err(error),
    };
    let current = route(root)?;
    let active = release_path(root, &current.active)?;
    if exe != active.join("swarm") {
        return Err(invalid("use the current managed launcher"));
    }
    let state_root = PathBuf::from(&journal.state_root);
    let state_meta = fs::symlink_metadata(&state_root)?;
    if !state_meta.is_dir()
        || [state_meta.dev(), state_meta.ino()] != journal.state_identity
        || crate::supervisor::endpoint(&state_root) != journal.endpoint
    {
        return Err(invalid(
            "interrupted live-switch journal does not match the local state root",
        ));
    }
    let socket = ipc::socket_path()?;
    if current.active == journal.source {
        let source_card = verify_slot(&active)?;
        let source_version = required(&source_card, "version")?.to_owned();
        recover_source_after_pre_switch_failure(
            root,
            &state_root,
            &socket,
            &mut journal,
            &source_version,
        )?;
        return Ok(defer(
            opts,
            format!(
                "recovered previous release {} after interrupted switch; re-run --activate to retry",
                journal.source
            ),
        ));
    }
    if current.active == journal.target {
        let target_card = verify_slot(&active)?;
        let target_version = required(&target_card, "version")?.to_owned();
        let source_card = verify_slot(&release_path(root, &journal.source)?)?;
        let installed = required(&source_card, "version")?.to_owned();
        // Ensure effects/<target> is durable even if interrupted right around switch.
        let marker = root.join("effects").join(&journal.target);
        owner_file(&marker, true)?.sync_all()?;
        File::open(marker.parent().unwrap())?.sync_all()?;

        let (adopted, exited) = if let Ok(mut client) = Client::dial(&socket, &[LIVE_SWITCH])
            && client.endpoint() == journal.endpoint
            && client.build_version() == target_version
        {
            if let Ok(reply) = client.request_body(
                json!({
                    "op": "owner_live_switch_ready",
                    "tx_id": journal.tx_id,
                    "state_dir": state_root,
                    "target": journal.target,
                }),
                "owner_live_switch_ready",
            ) && field(&reply, "result") == "ready"
            {
                (
                    reply["adopted"].as_u64().unwrap_or(0) as usize,
                    reply["exited"].as_u64().unwrap_or(0) as usize,
                )
            } else {
                // Target daemon is already running and answering after an earlier readiness.
                verify_expected_sessions_before_switch(&state_root, &journal.sessions)?;
                (journal.sessions.len(), 0)
            }
        } else {
            let state_locks = acquire_state_locks(&state_root)?;
            let target_slot = journal.target.clone();
            spawn_and_confirm_adopting(
                root,
                &state_root,
                &socket,
                &mut journal,
                AdoptTarget {
                    slot: &target_slot,
                    version: &target_version,
                    phase: "adopting",
                },
                state_locks,
            )?
        };
        remove_grant(root);
        journal.phase = "done".into();
        journal.finished_at = runtime::timestamp_now();
        journal.detail = format!(
            "recovered live switch: adopted {adopted} live sessions ({exited} verified exits)"
        );
        live_journal::save(root, &journal)?;
        return report(
            root,
            opts,
            &installed,
            "activated",
            &journal.target,
            &target_version,
        );
    }
    Err(invalid(
        "active release route matches neither source nor target of interrupted live switch",
    ))
}

/// Entry point for `swarm upgrade --activate` (without `--carry`) on a participating bridge.
pub(super) fn activate(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<u8> {
    let (_carry_lock, _admin_lock) = match lock_carry_and_admin(root) {
        Ok(locks) => locks,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Ok(defer(
                opts,
                "another upgrade, carry, or restore holds the installation lock",
            ));
        }
        Err(error) => return Err(error),
    };
    if carry::pending(&root.join(carry::MANIFEST))? {
        return Err(invalid(
            "unfinished session carry must finish first; run `swarm upgrade --activate --carry` or `swarm restore`",
        ));
    }
    if let Some(journal) = live_journal::load(root)?
        && journal.phase != "done"
    {
        return recover(root, exe, opts, journal);
    }
    if go_cutover::Binding::open(root)?.is_some() {
        return Err(invalid(
            "managed generation changes require finalizing the Go cutover",
        ));
    }
    super::precheck(root, "activate")?;
    let admission_lock = match acquire_admission_ex(root) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            return Ok(defer(
                opts,
                "a service, client, or writer holds the admission gate; retry once idle or use --activate --carry",
            ));
        }
        Err(error) => return Err(error),
    };
    // If no writers hold writers.lock, use the existing cold exclusive transaction without
    // launching an absent supervisor.
    match secure_lock(&root.join("writers.lock")) {
        Ok(writers_lock) => {
            drop(writers_lock);
            drop(admission_lock);
            drop(_admin_lock);
            drop(_carry_lock);
            return super::transaction_cold(root, exe, opts);
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => return Err(error),
    }

    // Hot live-switch path: validate route, stage, signed proof, forward pair, and custody
    // before quiescing the running supervisor.
    let current = route(root)?;
    let route_id = fs::read_link(root.join("current"))?;
    let route_str = route_id
        .to_str()
        .ok_or_else(|| invalid("non-UTF-8 release route"))?
        .to_owned();
    let active = release_path(root, &current.active)?;
    if exe != active.join("swarm") {
        return Err(invalid("use the current managed launcher"));
    }
    let pending = root.join("staged.json");
    let staged: Stage = if exists(&pending)? {
        serde_json::from_value(value(&pending)?)?
    } else {
        return Err(invalid("no stage for the active release"));
    };
    if !matches_route(&staged, &current, &route_id) {
        return Err(invalid("no stage for the active release"));
    }
    if staged.downgrade {
        return Ok(defer(
            opts,
            "live activation does not allow downgrades; stop writers for cold activation",
        ));
    }
    let target_card = match verify_proof_and_slot(root, &staged.to) {
        Ok(card) => card,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(defer(
                opts,
                "missing signed proof bundle for staged release; re-stage or use --activate --carry",
            ));
        }
        Err(error) => return Err(error),
    };
    let old_card = verify_slot(&active)?;
    let installed = required(&old_card, "version")?.to_owned();
    let target_version = required(&target_card, "version")?.to_owned();
    if current.held.as_deref() == Some(target_version.as_str()) {
        return report(
            root,
            opts,
            &installed,
            "held",
            "this version was rolled back",
            &target_version,
        );
    }
    if let Err(reason) = forward_adoption_eligible(&old_card, &target_card)? {
        return Ok(defer(
            opts,
            format!("{reason}; use --activate --carry to restart sessions"),
        ));
    }

    let (state_root, state_identity, endpoint) = verify_private_state_root()?;
    // Fail closed before quiescence if the saved daemon environment is absent or corrupt.
    crate::environment::restore(&state_root)?;
    let lock_path =
        ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or_else(|| state_root.join("daemon.lock"));
    let Some(lock_identity) = runtime::held_lock_identity(&lock_path)? else {
        return Ok(defer(
            opts,
            "writers hold the installation lease without an active supervisor; use --activate --carry or close them",
        ));
    };
    let socket = ipc::socket_path()?;
    let mut client = match Client::dial(&socket, &[LIVE_SWITCH]) {
        Ok(client) => client,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(defer(
                opts,
                "writers hold the installation lease without an answering supervisor",
            ));
        }
        Err(error) => return Err(error),
    };
    if !client.supports(LIVE_SWITCH) {
        return Ok(defer(
            opts,
            "running supervisor does not support live-switch adoption; use --activate --carry",
        ));
    }
    if client.endpoint() != endpoint {
        return Err(invalid(
            "configured supervisor endpoint does not match state root",
        ));
    }
    let sock_meta = fs::symlink_metadata(&socket)?;
    let socket_identity = [sock_meta.dev(), sock_meta.ino()];
    let daemon_pid = runtime::peer_pid(client.stream())?;
    let daemon_birth = runtime::birth(daemon_pid)?;

    // Barrier 1: inspect all live pins in canonical order (shared locks only) and cross-check
    // against inflight markers.
    let live_pins = pins::inspect_live(root)?;
    let mut daemon_pins = Vec::new();
    let mut shim_pins: BTreeMap<String, &pins::PinRecord> = BTreeMap::new();
    let mut seen_sessions = BTreeSet::new();
    for pin in &live_pins {
        if pin.record.slot != current.active {
            return Ok(defer(
                opts,
                format!(
                    "previous generation {} still has a live {} holder (pid {}); wait for it to finish or use --activate --carry",
                    pin.record.slot, pin.record.role, pin.record.pid
                ),
            ));
        }
        if pin.record.state_identity != state_identity || pin.record.endpoint != endpoint {
            return Err(invalid(
                "live generation pin belongs to a different state root or endpoint",
            ));
        }
        match pin.record.role.as_str() {
            "daemon" => daemon_pins.push(&pin.record),
            "shim" => {
                let inflight = pin
                    .record
                    .inflight
                    .clone()
                    .ok_or_else(|| invalid("shim pin missing inflight"))?;
                let session_id = pin
                    .record
                    .session_id
                    .as_deref()
                    .ok_or_else(|| invalid("shim pin missing session_id"))?;
                if !seen_sessions.insert(session_id.to_owned()) {
                    return Err(invalid("duplicate live shim pin for the same session"));
                }
                if shim_pins.insert(inflight, &pin.record).is_some() {
                    return Err(invalid(
                        "duplicate live shim pin for the same inflight marker",
                    ));
                }
            }
            "board" => {}
            _ => return Err(invalid("unknown generation pin role")),
        }
    }
    if daemon_pins.len() != 1
        || daemon_pins[0].pid != daemon_pid
        || daemon_pins[0].birth != daemon_birth
        || daemon_pins[0].lock_identity != Some(lock_identity)
        || daemon_pins[0].socket_identity != Some(socket_identity)
    {
        return Ok(defer(
            opts,
            "running supervisor does not hold a verified daemon pin; use --activate --carry",
        ));
    }
    if let Err(reason) = validate_inflight_against_pins(root, &state_root, &shim_pins)? {
        return Ok(defer(opts, reason));
    }

    // Phase: prepared.
    let tx_id = runtime::random_id()?;
    let controller_pid = std::process::id();
    let controller_birth = runtime::birth(controller_pid)?;
    let mut journal = live_journal::Journal {
        schema: live_journal::SCHEMA,
        tx_id: tx_id.clone(),
        phase: "prepared".into(),
        source: current.active.clone(),
        target: staged.to.clone(),
        old_route: route_str.clone(),
        endpoint: endpoint.clone(),
        state_root: state_root
            .to_str()
            .ok_or_else(|| invalid("non-UTF-8 state root"))?
            .into(),
        state_identity,
        daemon_pid,
        daemon_birth,
        grant_token_sha256: String::new(),
        sessions: Vec::new(),
        recorded_at: runtime::timestamp_now(),
        finished_at: String::new(),
        detail: String::new(),
    };
    live_journal::save(root, &journal)?;

    let prepare_reply = match client.request_body(
        json!({
            "op": "owner_live_switch",
            "phase": "prepare",
            "tx_id": tx_id,
            "state_dir": state_root,
            "lock_identity": lock_identity,
            "socket_identity": socket_identity,
            "source": current.active,
            "route": route_str,
            "target": staged.to,
            "controller_pid": controller_pid,
            "controller_birth": controller_birth,
        }),
        "owner_live_switch",
    ) {
        Ok(reply) => reply,
        Err(error) => {
            let _ = live_journal::remove(root);
            return Err(error);
        }
    };
    match field(&prepare_reply, "result") {
        "deferred" => {
            let _ = live_journal::remove(root);
            return Ok(defer(opts, field(&prepare_reply, "reason")));
        }
        "prepared" => {}
        _ => {
            let _ = live_journal::remove(root);
            return Err(invalid("unexpected prepare reply from supervisor"));
        }
    }

    // Barrier 2: exact 1-to-1 bijection between supervisor live sessions and verified shim pins.
    let frozen: Vec<live_journal::ExpectedSession> =
        match serde_json::from_value(prepare_reply["sessions"].clone()) {
            Ok(sessions) => sessions,
            Err(error) => {
                let _ = live_journal::remove(root);
                return Err(error.into());
            }
        };
    let bijection_ok = frozen.len() == shim_pins.len()
        && frozen.iter().all(|entry| {
            shim_pins.get(&entry.inflight).is_some_and(|pin| {
                pin.pid == entry.pid
                    && pin.birth == entry.birth
                    && pin.session_id.as_deref() == Some(entry.id.as_str())
                    && pin.token_sha256.as_deref() == Some(entry.token_sha256.as_str())
            })
        });
    if !bijection_ok {
        drop(client);
        let _ = live_journal::remove(root);
        return Err(invalid(
            "supervisor live session membership does not match verified shim pins",
        ));
    }

    // Phase: quiesced -> commit retirement on the same bound connection.
    journal.sessions = frozen;
    journal.phase = "quiesced".into();
    live_journal::save(root, &journal)?;

    let commit_reply = match client.request_body(
        json!({
            "op": "owner_live_switch",
            "phase": "commit",
            "tx_id": tx_id,
            "state_dir": state_root,
            "lock_identity": lock_identity,
            "socket_identity": socket_identity,
            "source": current.active,
            "route": route_str,
            "target": staged.to,
            "controller_pid": controller_pid,
            "controller_birth": controller_birth,
        }),
        "owner_live_switch",
    ) {
        Ok(reply) => reply,
        Err(error) => {
            drop(client);
            let _ = recover_source_after_pre_switch_failure(
                root,
                &state_root,
                &socket,
                &mut journal,
                &installed,
            );
            return Err(error);
        }
    };
    match field(&commit_reply, "result") {
        "deferred" => {
            drop(client);
            let _ = live_journal::remove(root);
            return Ok(defer(opts, field(&commit_reply, "reason")));
        }
        "retiring" => {}
        _ => {
            drop(client);
            let _ = live_journal::remove(root);
            return Err(invalid("unexpected commit reply from supervisor"));
        }
    }

    // Wait for old owner retirement and acquire all configured state locks.
    let retire_result = (|| -> io::Result<Vec<File>> {
        wait_for_daemon_eof(&mut client)?;
        drop(client);
        wait_for_process_exit(daemon_pid, daemon_birth)?;
        acquire_state_locks(&state_root)
    })();
    let state_locks = match retire_result {
        Ok(locks) => locks,
        Err(error) => {
            let _ = recover_source_after_pre_switch_failure(
                root,
                &state_root,
                &socket,
                &mut journal,
                &installed,
            );
            return Err(error);
        }
    };
    journal.phase = "retired".into();
    live_journal::save(root, &journal)?;

    // Re-verify route and surviving shims before committing the route switch.
    if let Err(error) = (|| -> io::Result<()> {
        if fs::read_link(root.join("current"))? != route_id || route(root)?.active != current.active
        {
            return Err(invalid("release route changed before commit"));
        }
        verify_expected_sessions_before_switch(&state_root, &journal.sessions)
    })() {
        drop(state_locks);
        let _ = recover_source_after_pre_switch_failure(
            root,
            &state_root,
            &socket,
            &mut journal,
            &installed,
        );
        return Err(error);
    }

    // Durably mark effects/<target> BEFORE point() because surviving shims can write immediately.
    let effects_marker = root.join("effects").join(&staged.to);
    owner_file(&effects_marker, true)?.sync_all()?;
    File::open(effects_marker.parent().unwrap())?.sync_all()?;

    point(
        root,
        Route {
            active: staged.to.clone(),
            previous: Some(current.active.clone()),
            held: current.held.clone(),
        },
    )?;
    journal.phase = "committed".into();
    live_journal::save(root, &journal)?;

    // Drop shared pin locks before starting the adopting daemon; keep admission EX held.
    drop(live_pins);
    let target_slot = journal.target.clone();
    let (adopted, exited) = spawn_and_confirm_adopting(
        root,
        &state_root,
        &socket,
        &mut journal,
        AdoptTarget {
            slot: &target_slot,
            version: &target_version,
            phase: "adopting",
        },
        state_locks,
    )?;

    journal.phase = "done".into();
    journal.finished_at = runtime::timestamp_now();
    journal.detail = format!("adopted {adopted} live sessions ({exited} verified exits)");
    live_journal::save(root, &journal)?;
    drop(admission_lock);

    if !opts.json {
        eprintln!("live-switch: adopted {adopted} live sessions ({exited} verified exits)");
    }
    report(
        root,
        opts,
        &installed,
        "activated",
        &staged.to,
        &target_version,
    )
}
