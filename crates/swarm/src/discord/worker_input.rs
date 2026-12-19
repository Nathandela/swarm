//! The connector records the worker effect before the supervisor can perform it.
use super::config::{Config, Place, PlaceLock, invalid, snowflake};
use super::receipt::{boundary, hash, valid_boundary};
use crate::ipc::field;
use crate::providers::codex_receipt;
use crate::supervisor::runtime;
use serde_json::{Value, json};
use std::path::Path;
use std::{fs::File, io};

fn owned(
    supervisor: &Path,
    socket: &str,
    installation: Option<&str>,
) -> io::Result<(Place, Config)> {
    let (place, config) = if let Some(installation) = installation {
        Place::for_installation(supervisor, installation)?
    } else {
        let place = Place::for_supervisor(supervisor)?;
        let config = place.load()?;
        (place, config)
    };
    place.ensure_owned(&config)?;
    if !config.enabled()
        || config.text("mode") != "personal" && !super::guild::enabled(&config)
        || config.text("daemon_socket") != socket
    {
        return Err(invalid("no owned worker connector for this supervisor"));
    }
    Ok((place, config))
}

pub(crate) fn worker_input_installation(supervisor: &Path, socket: &str) -> Option<String> {
    let (_, config) = owned(supervisor, socket, None).ok()?;
    Some(config.text("installation_id").into())
}

pub(crate) fn worker_input_available(supervisor: &Path, socket: &str) -> bool {
    Place::enrolled(supervisor).is_ok_and(|places| {
        places.into_iter().any(|(_, cfg)| {
            cfg.enabled()
                && cfg.text("daemon_socket") == socket
                && (cfg.text("mode") == "personal" || super::guild::enabled(&cfg))
        })
    })
}

pub(crate) fn worker_installation_enrolled(
    supervisor: &Path,
    socket: &str,
    installation: &str,
) -> bool {
    owned(supervisor, socket, Some(installation)).is_ok()
}

pub(crate) fn worker_input_guild_available(supervisor: &Path, socket: &str) -> bool {
    Place::enrolled(supervisor).is_ok_and(|places| {
        places.into_iter().any(|(_, cfg)| {
            cfg.enabled() && cfg.text("daemon_socket") == socket && super::guild::enabled(&cfg)
        })
    })
}

/// Called both at admission and immediately before the provider effect.
pub(crate) fn verify_connector_worker_input(
    supervisor: &Path,
    socket: &str,
    installation: &str,
    provider: &str,
    operation: &str,
    composer: &Value,
) -> io::Result<()> {
    let (place, config) = owned(supervisor, socket, Some(installation))?;
    verify(
        &place,
        &config,
        socket,
        installation,
        provider,
        operation,
        composer,
    )
}

pub(crate) type ConnectorWorkerInputGuard = (File, PlaceLock);

pub(crate) fn lock_connector_worker_input(
    supervisor: &Path,
    socket: &str,
    installation: &str,
    provider: &str,
    operation: &str,
    composer: &Value,
) -> io::Result<ConnectorWorkerInputGuard> {
    let (place, _) = owned(supervisor, socket, Some(installation))?;
    // Match configure/disconnect order, then serialize worker ledger changes.
    let configuration = place.lock()?;
    let ledger_lock = lock_ledger(&place.dir)?;
    place.verify_selection()?;
    let config = place.load()?;
    place.ensure_owned(&config)?;
    verify(
        &place,
        &config,
        socket,
        installation,
        provider,
        operation,
        composer,
    )?;
    if !field(&composer["origin"], "guild_id").is_empty() {
        super::worker_proof::recheck(&place, installation, provider, operation, composer)?;
    }
    Ok((ledger_lock, configuration))
}

const LEDGER_LOCK: &str = ".rust-text-worker.lock";

pub(super) fn lock_ledger(place: &Path) -> io::Result<File> {
    runtime::lock(&place.join(LEDGER_LOCK))
}

pub(super) fn lock_ledger_writer(place: &Path) -> io::Result<File> {
    runtime::lock_for(&place.join(LEDGER_LOCK), runtime::IO_TIMEOUT).map_err(|error| {
        if error.kind() == io::ErrorKind::WouldBlock {
            io::Error::new(
                error.kind(),
                "Discord receipt ledger is held by an active worker effect",
            )
        } else {
            error
        }
    })
}

fn verify(
    place: &Place,
    config: &Config,
    socket: &str,
    installation: &str,
    provider: &str,
    operation: &str,
    composer: &Value,
) -> io::Result<()> {
    let refused = || invalid("semantic input does not match the exact connector worker cutover");
    let origin = &composer["origin"];
    let owner = config.text("owner_id");
    let personal = config.text("mode") == "personal";
    let guild = field(origin, "guild_id");
    let channel = field(origin, "channel_id");
    let source_id = origin["message_id"]
        .as_str()
        .filter(|id| snowflake(id))
        .ok_or_else(refused)?;
    if !config.enabled()
        || !personal && !super::guild::enabled(config)
        || config.text("daemon_socket") != socket
        || installation != config.text("installation_id")
        || origin["installation_id"] != installation
        || origin["kind"] != "owner_direct"
        || origin["actor_id"] != owner
        || !snowflake(channel)
        || personal && (channel != config.text("dm_channel_id") || !guild.is_empty())
        || !personal && !snowflake(guild)
        || !field(origin, "requester_id").is_empty() && origin["requester_id"] != owner
        || ["endorser_id", "discussion_id"]
            .into_iter()
            .any(|key| !field(origin, key).is_empty())
        || !codex_receipt::timely(operation)
        || !composer["text"]
            .as_str()
            .is_some_and(|text| !text.is_empty() && text.len() <= 4096)
    {
        return Err(refused());
    }
    let ledger = runtime::read_json(&place.dir.join("rust-text-v1.json"))?;
    let source = &ledger["messages"][source_id];
    let cutover = &ledger["worker_inputs"][operation];
    let checkpoint = |field| {
        let value = &ledger[field];
        (value.is_string() && valid_boundary(value))
            .then(|| boundary(value))
            .ok_or_else(refused)
    };
    let floor = checkpoint("consent_floor")?;
    let cursor = checkpoint("history_cursor")?;
    let message = source_id.parse::<u64>().map_err(|_| refused())?;
    let revision = hash(&json!([
        owner,
        source["text"],
        channel,
        guild,
        source_id,
        source["edited_at"],
        "",
        null
    ]))?;
    let orig_op = format!("da_{}", &hash(&json!([installation, source_id]))?[..32]);
    let expected = json!([
        installation,
        config.text("application_id"),
        owner,
        config.text("dm_channel_id"),
        socket
    ]);
    if !matches!(ledger["version"].as_u64(), Some(2..=4))
        || !source["reply_target"].is_null()
        || ledger["identity"] != expected
        || message <= floor
        || cursor < floor
        || !ledger["worker_excluded"][field(composer, "session")].is_null()
            && ledger["worker_excluded"][field(composer, "session")] != false
        || cutover["source_id"] != source_id
        || cutover["provider"] != provider
        || cutover["composer"] != *composer
        || source["state"] != "sending"
        || source["worker_operation"] != operation
        || !source["native_binding"].is_null()
        || source["authority"] != "owner_direct"
        || source["author"]["id"] != owner
        || personal
            && source["route"] != json!({"guild_id":"","channel_id":channel,"message_id":source_id})
        || !personal && !super::guild::authorized_worker_route(config, source, composer)
        || source["supervisor_socket"] != socket
        || !source["text"]
            .as_str()
            .is_some_and(|body| !body.trim().is_empty() && body.len() <= 16384)
        || source["revision"] != revision
        || origin["revision"] != revision
        || source["operation_id"] != orig_op
        || origin["request_id"] != orig_op
    {
        return Err(refused());
    }
    Ok(())
}
