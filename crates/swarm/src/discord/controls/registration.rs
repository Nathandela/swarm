//! Only explicit local commands write a registration. Launch and presentation use the same
//! short configuration lock as enrollment changes, never held over Discord I/O.
use super::{schema, slots};
use crate::discord::{
    Config, Place, PlaceLock, Request,
    config::{self, invalid, open_owner_file, snowflake},
    local, migrate_supervisor,
    rest::Discord,
};
use crate::supervisor::{self, runtime};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::Path,
    time::{Duration, Instant},
};

const FILE: &str = "rust-controls-v1.json";
const CAP: usize = 16 << 10;
const VOICE: &str = "personal-command";
const ENROLL: &str = "controls require the active, privately enrolled personal bot and owner DM";
const CHANGED: &str = "personal enrollment or controls changed. Check swarm discord controls show";
const CONFLICT: &str = "Discord command ownership or schema conflicts. Inspect the application's commands before retrying. Swarm will not replace another command";
const RESTART: &str =
    "stop the previous connector and restart with a version that supports controls";
const GRANT: &str = "Discord denied application command access. Authorize the enrolled bot with applications.commands and retry";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    pub generation: String,
    pub command_id: String,
    pub command_version: String,
    pub command_voice: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Creating,
    Renaming,
    Active,
    Revoked,
    Removed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    phase: Phase,
    installation_id: String,
    application_id: String,
    owner_id: String,
    channel_id: String,
    endpoint: String,
    schema_digest: String,
    scope_digest: String,
    registration: Registration,
}

fn digest(value: &Value) -> io::Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

fn identity(path: &Path) -> io::Result<[u64; 2]> {
    let meta = fs::symlink_metadata(path)?;
    Ok([meta.dev(), meta.ino()])
}

fn private_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|dir| dir.is_dir() && dir.uid() == runtime::uid() && dir.mode() & 0o077 == 0)
}

fn enrolled(place: &Place, cfg: &Config) -> io::Result<()> {
    place.verify_selection()?;
    let supervisor = place.supervisor_root().canonicalize()?;
    if cfg.text("mode") != "personal"
        || !cfg.enabled()
        || !private_dir(place.supervisor_root())
        || !snowflake(cfg.text("application_id"))
        || cfg.0["supervisor"]["state_dir"]
            .as_str()
            .map(Path::new)
            .and_then(|dir| dir.canonicalize().ok())
            .as_ref()
            != Some(&supervisor)
    {
        return Err(invalid(ENROLL));
    }
    let (registered, current) = Place::for_installation(&supervisor, cfg.text("installation_id"))?;
    if registered.dir.canonicalize()? != place.dir.canonicalize()? || current.0 != cfg.0 {
        return Err(invalid(ENROLL));
    }
    Ok(())
}

fn scope_digest(place: &Place, cfg: &Config) -> io::Result<String> {
    enrolled(place, cfg)?;
    let grant = place.vm_grant(cfg)?;
    let mut pins = vec![
        identity(&place.dir)?,
        identity(&place.dir.join(config::OWNER))?,
        identity(&place.dir.join(config::CONFIG))?,
        identity(Path::new(cfg.text("token_file")))?,
    ];
    let credential = config::load_token(Path::new(cfg.text("token_file")))?;
    if cfg.text("project_access") == "vm" {
        let path = place.dir.join(config::VM_GRANT);
        if runtime::read_json(&path)? != grant {
            return Err(invalid(CHANGED));
        }
        pins.push(identity(&path)?);
    }
    digest(&json!([cfg.0, grant, pins, credential]))
}

impl Record {
    fn new(place: &Place, cfg: &Config) -> io::Result<Self> {
        Ok(Self {
            version: 1,
            phase: Phase::Creating,
            installation_id: cfg.text("installation_id").into(),
            application_id: cfg.text("application_id").into(),
            owner_id: cfg.text("owner_id").into(),
            channel_id: cfg.text("dm_channel_id").into(),
            endpoint: supervisor::endpoint(&place.supervisor_root().canonicalize()?),
            schema_digest: digest(&schema::definition())?,
            scope_digest: scope_digest(place, cfg)?,
            registration: Registration {
                generation: runtime::random_id()?,
                command_id: String::new(),
                command_version: String::new(),
                command_voice: cfg.0["calls"]["mode"] == VOICE,
            },
        })
    }

    fn read(place: &Place, cfg: &Config) -> io::Result<Option<Self>> {
        let file = match open_owner_file(&place.dir.join(FILE)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(invalid("controls require a private owner registration")),
        };
        let mode = file.metadata()?.mode() & 0o777;
        let mut data = Vec::new();
        file.take(CAP as u64 + 1).read_to_end(&mut data)?;
        let mut record = serde_json::from_slice::<Self>(&data)
            .ok()
            .filter(|_| data.len() <= CAP)
            .ok_or_else(|| invalid("invalid personal controls registration"))?;
        let registration = &record.registration;
        if !matches!(mode, 0o600 | 0o400)
            || record.version != 1
            || record.installation_id != cfg.text("installation_id")
            || record.application_id != cfg.text("application_id")
            || record.owner_id != cfg.text("owner_id")
            || record.channel_id != cfg.text("dm_channel_id")
            || record.endpoint != supervisor::endpoint(&place.supervisor_root().canonicalize()?)
            || record.schema_digest != digest(&schema::definition())?
            || record.scope_digest.len() != 64
            || !record.scope_digest.bytes().all(|b| b.is_ascii_hexdigit())
            || !runtime::valid_id(&registration.generation)
            || match record.phase {
                Phase::Creating | Phase::Removed => {
                    !registration.command_id.is_empty() || !registration.command_version.is_empty()
                }
                _ => {
                    !snowflake(&registration.command_id)
                        || !snowflake(&registration.command_version)
                }
            }
        {
            return Err(invalid(CHANGED));
        }
        if mode == 0o400 && record.phase == Phase::Active {
            record.phase = Phase::Revoked;
        }
        Ok(Some(record))
    }

    fn matches(&self, place: &Place, cfg: &Config) -> io::Result<()> {
        if self.scope_digest != scope_digest(place, cfg)?
            || self.registration.command_voice != (cfg.0["calls"]["mode"] == VOICE)
        {
            return Err(invalid(CHANGED));
        }
        Ok(())
    }

    fn staging_name(&self) -> String {
        let random = Sha256::digest(self.registration.generation.as_bytes());
        format!("swarm-{}", &format!("{random:x}")[..24])
    }
}

pub(in crate::discord) fn current(place: &Place, cfg: &Config) -> io::Result<Option<Registration>> {
    let Some(record) = Record::read(place, cfg)?.filter(|record| record.phase == Phase::Active)
    else {
        return Ok(None);
    };
    record.matches(place, cfg)?;
    Ok(Some(record.registration))
}

pub(in crate::discord) fn command_voice(place: &Place, cfg: &Config) -> io::Result<bool> {
    let record = Record::read(place, cfg)?;
    Ok(cfg.0["calls"]["mode"] == VOICE
        || record.is_some_and(|record| record.registration.command_voice))
}

pub(in crate::discord) fn verified(
    place: &Place,
    cfg: &Config,
    api: &Discord,
) -> io::Result<Option<Registration>> {
    let Some(record) = Record::read(place, cfg)?.filter(|record| record.phase == Phase::Active)
    else {
        return Ok(None);
    };
    record.matches(place, cfg)?;
    verify_application(api, cfg)?;
    let (remote, _) = inspect(api, cfg, Some(&record))?.ok_or_else(|| invalid(CONFLICT))?;
    if remote != record.registration || current(place, cfg)?.as_ref() != Some(&remote) {
        return Err(invalid(CHANGED));
    }
    api.verify_credential(cfg)?;
    Ok(Some(remote))
}

pub(super) fn verify_command(
    place: &Place,
    cfg: &Config,
    api: &Discord,
    registration: &Registration,
) -> io::Result<()> {
    let record = Record::read(place, cfg)?
        .filter(|r| r.phase == Phase::Active && r.registration == *registration)
        .ok_or_else(|| invalid(CHANGED))?;
    record.matches(place, cfg)?;
    api.verify_credential(cfg)?;
    let path = format!(
        "/applications/{}/commands/{}",
        cfg.text("application_id"),
        registration.command_id
    );
    exact(&api.request(&path, None)?, &record)?;
    Ok(())
}

pub(super) fn service_lease(dir: &Path, pid: u32) -> io::Result<()> {
    let path = dir.join("bridge.lock");
    let lease = open_owner_file(&path)?;
    let pinned = lease.metadata()?;
    // On Darwin a concurrent fork may briefly share the descriptor until exec.
    // Retry the full owner test, never accept an ambiguous lock.
    let retries: &[u64] = if cfg!(target_os = "macos") {
        &[0, 2, 5, 10, 20, 40]
    } else {
        &[0]
    };
    for &delay in retries {
        if delay != 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        if migrate_supervisor::peer_holds_lock(pid, &path, &lease)? {
            if identity(&path)? == [pinned.dev(), pinned.ino()] {
                return Ok(());
            }
            break;
        }
    }
    Err(invalid(
        "personal connector changed or lost its service lease",
    ))
}

fn connector_identity(place: &Place) -> io::Result<(u32, u64)> {
    let path = place.dir.join("bridge.sock");
    let socket = fs::symlink_metadata(&path)?;
    if !socket.file_type().is_socket()
        || socket.uid() != runtime::uid()
        || socket.nlink() != 1
        || socket.mode() & 0o777 != 0o600
    {
        return Err(invalid("unsafe connector socket"));
    }
    let peer = crate::discord::connect_available(&path)?;
    let pid = runtime::peer_pid(&peer)?;
    let birth = runtime::birth(pid)?;
    service_lease(&place.dir, pid)?;
    if runtime::peer_uid(&peer)? != runtime::uid()
        || identity(&path)? != [socket.dev(), socket.ino()]
        || runtime::birth(pid)? != birth
    {
        return Err(invalid(
            "personal connector changed or lost its service lease",
        ));
    }
    Ok((pid, birth))
}

pub(crate) fn lock_control_grant(
    supervisor: &Path,
    installation: &str,
    generation: &str,
) -> io::Result<(PlaceLock, Value)> {
    let (place, cfg) = Place::for_installation(supervisor, installation)?;
    let guard = place.lock()?;
    let registration = current(&place, &cfg)?
        .filter(|record| record.generation == generation && cfg.text("project_access") == "vm")
        .ok_or_else(|| invalid("current personal VM and control grants required"))?;
    let vm = place.vm_grant(&cfg)?;
    if runtime::read_json(&place.dir.join(config::VM_GRANT))? != vm {
        return Err(invalid(CHANGED));
    }
    let (pid, birth) = connector_identity(&place)?;
    Ok((
        guard,
        json!({
            "installation_id": installation, "application_id": cfg.text("application_id"),
            "owner_id": cfg.text("owner_id"), "channel_id": cfg.text("dm_channel_id"),
            "supervisor_socket": cfg.text("daemon_socket"), "work_dir": vm["cwd"],
            "cwd_identity": vm["cwd_identity"], "place": vm["place"],
            "generation": registration.generation, "command_id": registration.command_id,
            "command_version": registration.command_version, "command_voice":registration.command_voice,
            "connector_pid":pid, "connector_birth":birth
        }),
    ))
}

fn presentation_place(
    dir: &Path,
    supervisor: &Path,
    installation: &str,
) -> io::Result<(Place, Config)> {
    let (place, cfg) = Place::for_installation(supervisor, installation)?;
    let path = dir.canonicalize()?;
    let parent = place.dir.canonicalize()?;
    if !private_dir(dir)
        || (dir != path && dir != place.dir)
        || path != parent && path != parent.join("v-c") && path != parent.join("v-a")
    {
        return Err(invalid(CHANGED));
    }
    Ok((place, cfg))
}

pub(in crate::discord) fn presentation_config(
    dir: &Path,
    supervisor: &Path,
    installation: &str,
) -> io::Result<Config> {
    let (place, cfg) = presentation_place(dir, supervisor, installation)?;
    enrolled(&place, &cfg)?;
    Ok(cfg)
}

fn presentation(dir: &Path, cfg: &Config) -> io::Result<(Place, Config)> {
    let supervisor = cfg.0["supervisor"]["state_dir"]
        .as_str()
        .ok_or_else(|| invalid(ENROLL))?;
    let (place, parent) =
        presentation_place(dir, Path::new(supervisor), cfg.text("installation_id"))?;
    let path = dir.canonicalize()?;
    if path == place.dir.canonicalize()? {
        if cfg.0 != parent.0 {
            return Err(invalid(CHANGED));
        }
    } else {
        let agent = if path.ends_with("v-c") {
            "codex"
        } else {
            "claude"
        };
        if parent.text("project_access") != "vm"
            || parent.0["calls"]["mode"] != VOICE
            || cfg.0 != parent.0 && cfg.0 != slots::select(&parent, agent)?.0
        {
            return Err(invalid(CHANGED));
        }
    }
    Ok((place, parent))
}

pub(in crate::discord) fn bound_generation(dir: &Path, cfg: &Config) -> io::Result<Option<String>> {
    let (place, parent) = presentation(dir, cfg)?;
    Ok(current(&place, &parent)?.map(|grant| grant.generation))
}

pub(in crate::discord) fn presentation_generation(
    dir: &Path,
    cfg: &Config,
) -> io::Result<Option<String>> {
    let (place, parent) = presentation(dir, cfg)?;
    let Some(record) = current(&place, &parent)? else {
        return Ok(None);
    };
    super::authority::live(&place.dir, &record.generation).map_err(|_| {
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "waiting for active personal controls",
        )
    })?;
    Ok(Some(record.generation))
}

pub(in crate::discord) fn lock_presentation(
    dir: &Path,
    cfg: &Config,
    generation: &str,
) -> io::Result<PlaceLock> {
    let (place, parent) = presentation(dir, cfg)?;
    let guard = place.lock()?;
    if current(&place, &parent)?.is_none_or(|record| record.generation != generation)
        || super::authority::live(&place.dir, generation).is_err()
    {
        return Err(invalid(CHANGED));
    }
    Ok(guard)
}

#[cfg(test)]
pub(crate) fn fixture_control_grant(
    supervisor: &Path,
    installation: &str,
) -> io::Result<Registration> {
    let (place, cfg) = Place::for_installation(supervisor, installation)?;
    let _guard = place.lock()?;
    let mut record = Record::new(&place, &cfg)?;
    record.phase = Phase::Active;
    record.registration.command_id = "888".into();
    record.registration.command_version = "999".into();
    runtime::write_json(&place.dir.join(FILE), &serde_json::to_value(&record)?)?;
    Ok(record.registration)
}

fn command_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::PermissionDenied {
        invalid(GRANT)
    } else {
        error
    }
}

fn verify_application(api: &Discord, cfg: &Config) -> io::Result<()> {
    api.verify_credential(cfg)?;
    api.verify_app(cfg)?;
    api.verify_dm(cfg, None)?;
    let app = api
        .request("/oauth2/applications/@me", None)
        .map_err(command_error)?;
    if app["id"] != cfg.text("application_id")
        || !app["bot"].is_null() && app["bot"]["id"] != app["id"]
    {
        return Err(invalid(ENROLL));
    }
    if !app["interactions_endpoint_url"].is_null() && app["interactions_endpoint_url"] != "" {
        return Err(invalid(
            "this application delivers interactions to a webhook. Keep that transport or choose a separate bot for Gateway controls",
        ));
    }
    if !app["integration_types_config"].is_null()
        && !app["integration_types_config"]["0"].is_object()
    {
        return Err(invalid(GRANT));
    }
    Ok(())
}

// Discord includes explicit defaults and optional empty arrays on read-back.
fn trim_defaults(command: &mut Value) {
    let Some(fields) = command.as_object_mut() else {
        return;
    };
    fields.retain(|key, value| match key.as_str() {
        "name_localizations" | "description_localizations" => !value.is_null(),
        "required" | "autocomplete" => *value != false,
        "options" | "choices" => !value.as_array().is_some_and(Vec::is_empty),
        _ => true,
    });
    for key in ["options", "choices"] {
        if let Some(values) = fields.get_mut(key).and_then(Value::as_array_mut) {
            values.iter_mut().for_each(trim_defaults);
        }
    }
}

fn exact(command: &Value, record: &Record) -> io::Result<(Registration, bool)> {
    let mut actual = command.clone();
    let fields = actual.as_object_mut().ok_or_else(|| invalid(CONFLICT))?;
    let mut result = record.registration.clone();
    for (key, target) in [
        ("id", &mut result.command_id),
        ("version", &mut result.command_version),
    ] {
        *target = fields
            .remove(key)
            .as_ref()
            .and_then(Value::as_str)
            .filter(|value| snowflake(value))
            .ok_or_else(|| invalid(CONFLICT))?
            .into();
    }
    if fields.remove("application_id").as_ref() != Some(&json!(record.application_id)) {
        return Err(invalid(CONFLICT));
    }
    fields.retain(|key, value| match key.as_str() {
        "default_permission" | "dm_permission" => *value != true,
        "nsfw" => *value != false,
        "default_member_permissions" => !value.is_null(),
        _ => true,
    });
    trim_defaults(&mut actual);
    let staging = actual["name"] == record.staging_name();
    if staging {
        actual["name"] = json!("swarm");
    }
    if actual != schema::definition()
        || match record.phase {
            Phase::Creating => !staging,
            Phase::Renaming => {
                result.command_id != record.registration.command_id
                    || staging && result.command_version != record.registration.command_version
            }
            Phase::Active | Phase::Revoked => staging || result != record.registration,
            Phase::Removed => true,
        }
    {
        return Err(invalid(CONFLICT));
    }
    Ok((result, staging))
}

fn inspect(
    api: &Discord,
    cfg: &Config,
    record: Option<&Record>,
) -> io::Result<Option<(Registration, bool)>> {
    let app = cfg.text("application_id");
    let base = format!("/applications/{app}/commands");
    let list = api
        .request(&format!("{base}?with_localizations=true"), None)
        .map_err(command_error)?;
    let commands = list
        .as_array()
        .ok_or_else(|| invalid("invalid Discord command list"))?;
    let alias = record.map(Record::staging_name);
    let id = record
        .map(|r| r.registration.command_id.as_str())
        .unwrap_or("");
    let mut candidate = None;
    for command in commands {
        if command["application_id"] != app
            || !command["id"].as_str().is_some_and(snowflake)
            || !command["name"].is_string()
        {
            return Err(invalid("invalid Discord command list"));
        }
        if command["name"] == "swarm"
            || alias.as_deref() == command["name"].as_str()
            || command["id"] == id
        {
            if candidate.is_some() {
                return Err(invalid(CONFLICT));
            }
            candidate = Some(exact(command, record.ok_or_else(|| invalid(CONFLICT))?)?);
        }
    }
    let Some((registration, staging)) = candidate else {
        if !id.is_empty() {
            match api.request(&format!("{base}/{id}"), None) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(command_error(error)),
                Ok(_) => return Err(invalid(CONFLICT)),
            }
        }
        return Ok(None);
    };
    let command = api
        .request(&format!("{base}/{}", registration.command_id), None)
        .map_err(command_error)?;
    let found = exact(&command, record.ok_or_else(|| invalid(CONFLICT))?)?;
    if found.0 != registration || found.1 != staging {
        return Err(invalid(CONFLICT));
    }
    Ok(Some(found))
}

fn check_locked(place: &Place, cfg: &Config, expected: Option<&Record>) -> io::Result<PlaceLock> {
    let guard = place.lock()?;
    enrolled(place, cfg)?;
    if Record::read(place, cfg)?.as_ref() != expected {
        return Err(invalid(CHANGED));
    }
    Ok(guard)
}

fn save(place: &Place, cfg: &Config, expected: Option<&Record>, record: &Record) -> io::Result<()> {
    let _guard = check_locked(place, cfg, expected)?;
    if !matches!(record.phase, Phase::Revoked | Phase::Removed) {
        record.matches(place, cfg)?;
    }
    let data = serde_json::to_value(record)?;
    if serde_json::to_vec(&data)?.len() + 1 > CAP {
        return Err(invalid("registration exceeds the private file limit"));
    }
    persist(&place.dir.join(FILE), &data, runtime::write_json)
}

fn persist(
    path: &Path,
    data: &Value,
    write: impl FnOnce(&Path, &Value) -> io::Result<()>,
) -> io::Result<()> {
    if let Err(error) = write(path, data) {
        // Even a post-rename sync failure must withdraw authority without losing the command ID.
        if let Ok(file) = open_owner_file(path) {
            file.set_permissions(fs::Permissions::from_mode(0o400))?;
            file.sync_all()?;
        }
        return Err(error);
    }
    Ok(())
}

fn check_voice(place: &Place, cfg: &Config) -> io::Result<()> {
    let calls = &cfg.0["calls"];
    let speech = Path::new(calls["speech_state_dir"].as_str().unwrap_or_default());
    if cfg.text("project_access") != "vm"
        || !matches!(calls["mode"].as_str(), Some("personal" | VOICE))
        || calls["discussion_id"] != cfg.text("dm_channel_id")
        || !calls["user_ids"].is_null()
        || !calls["room_id"].as_str().is_some_and(snowflake)
        || !calls["guild_id"].as_str().is_some_and(snowflake)
        || !speech.is_absolute()
        || !private_dir(speech)
        || !config::load_token(&speech.join("openai.key"))
            .is_ok_and(|key| key.bytes().all(|b| b.is_ascii_graphic()))
    {
        return Err(invalid(
            "command voice requires VM access, the enrolled personal room and private speech settings",
        ));
    }
    if calls["mode"] != VOICE
        && (runtime::held_lock_identity(&place.dir.join("bridge.lock"))?.is_some()
            || place.dir.join("bridge.sock").try_exists()?
            || place.dir.join("call-auth.sock").try_exists()?)
    {
        return Err(invalid(
            "stop the connector and allow call teardown before changing voice mode",
        ));
    }
    Ok(())
}

fn write_command(
    place: &Place,
    cfg: &Config,
    api: &Discord,
    record: &Record,
    body: Option<&Value>,
) -> io::Result<Value> {
    {
        let _guard = check_locked(place, cfg, Some(record))?;
        if body.is_some() {
            record.matches(place, cfg)?;
        }
        api.verify_credential(cfg)?;
    }
    let id = record.registration.command_id.as_str();
    api.change_command(
        cfg.text("application_id"),
        (!id.is_empty()).then_some(id),
        body,
    )
    .map_err(command_error)
}

fn install(
    place: &Place,
    cfg: &Config,
    api: &Discord,
    prior: Option<&Record>,
    found: Option<(Registration, bool)>,
    voice: bool,
) -> io::Result<Record> {
    let mut selected = cfg.clone();
    if voice && cfg.0["calls"]["mode"] != VOICE {
        let _guard = check_locked(place, cfg, prior)?;
        check_voice(place, cfg)?;
        selected.0["calls"]["mode"] = json!(VOICE);
        runtime::write_json(&place.dir.join(config::CONFIG), &selected.0)?;
    }
    let cfg = &selected;
    let mut staged = match prior {
        Some(record) if record.phase == Phase::Active && record.matches(place, cfg).is_ok() => {
            return Ok(record.clone());
        }
        Some(record) if matches!(record.phase, Phase::Creating | Phase::Renaming) => {
            record.matches(place, cfg)?;
            record.clone()
        }
        _ => {
            let mut next = Record::new(place, cfg)?;
            if let Some((owned, _)) = &found {
                next.phase = Phase::Renaming;
                next.registration.command_id.clone_from(&owned.command_id);
                next.registration
                    .command_version
                    .clone_from(&owned.command_version);
            }
            save(place, cfg, prior, &next)?;
            next
        }
    };
    // POST upserts by name. Reserve an unguessable temporary name and only ever rename by ID.
    let (mut remote, temporary) = if let Some(found) = found {
        found
    } else {
        let mut body = schema::definition();
        body["name"] = json!(staged.staging_name());
        let created = match write_command(place, cfg, api, &staged, Some(&body)) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let mut refused = staged.clone();
                refused.phase = Phase::Removed;
                save(place, cfg, Some(&staged), &refused)?;
                return Err(invalid(CONFLICT));
            }
            result => result?,
        };
        let registered = exact(&created, &staged)?;
        if inspect(api, cfg, Some(&staged))?.as_ref() != Some(&registered) {
            return Err(invalid(CONFLICT));
        }
        registered
    };
    if temporary {
        if staged.phase == Phase::Creating {
            let mut pinned = staged.clone();
            pinned.registration = remote;
            pinned.phase = Phase::Renaming;
            save(place, cfg, Some(&staged), &pinned)?;
            staged = pinned;
        }
        let renamed = write_command(place, cfg, api, &staged, Some(&json!({"name":"swarm"})))?;
        let (renamed, false) = exact(&renamed, &staged)? else {
            return Err(invalid(CONFLICT));
        };
        remote = renamed;
    }
    verify_application(api, cfg)?;
    let (readback, false) = inspect(api, cfg, Some(&staged))?.ok_or_else(|| invalid(CONFLICT))?
    else {
        return Err(invalid(CONFLICT));
    };
    if readback.command_version != remote.command_version
        || readback.command_id != remote.command_id
    {
        return Err(invalid(CONFLICT));
    }
    let mut activated = staged.clone();
    activated.phase = Phase::Active;
    activated.registration = readback;
    save(place, cfg, Some(&staged), &activated)?;
    Ok(activated)
}

fn remove(
    place: &Place,
    cfg: &Config,
    api: &Discord,
    mut record: Record,
    remote: Option<(Registration, bool)>,
) -> io::Result<Record> {
    if let Some((registered, _)) = remote {
        if record.phase == Phase::Creating {
            let mut pinned = record.clone();
            pinned.phase = Phase::Renaming;
            pinned.registration = registered;
            save(place, cfg, Some(&record), &pinned)?;
            record = pinned;
        }
        write_command(place, cfg, api, &record, None)?;
        if inspect(api, cfg, Some(&record))?.is_some() {
            return Err(invalid(
                "command removal is unconfirmed. Retry controls remove",
            ));
        }
    }
    let mut removed = record.clone();
    removed.phase = Phase::Removed;
    removed.registration.command_id.clear();
    removed.registration.command_version.clear();
    save(place, cfg, Some(&record), &removed)?;
    Ok(removed)
}

pub(in crate::discord) fn service_status(place: &Place, cfg: &Config) -> Option<Value> {
    local::call_until(
        &place.dir,
        "status",
        "",
        None,
        Instant::now() + Duration::from_secs(2),
    )
    .ok()
    .filter(|status| status["installation_id"] == cfg.text("installation_id"))
}

fn describe(record: Option<&Record>, service: Option<&Value>, voice: bool) -> Value {
    let active = record.filter(|r| r.phase == Phase::Active);
    let supported = service.is_some_and(|s| s["controls"]["supported"] == true);
    let state = match service {
        None => "offline",
        Some(_) if !supported => "restart_required",
        Some(status)
            if active
                .is_some_and(|r| status["controls"]["generation"] != r.registration.generation) =>
        {
            "restart_required"
        }
        Some(status)
            if active.is_some()
                && status["connected"] == true
                && status["controls"]["active"] == true =>
        {
            "ready"
        }
        Some(_) if active.is_some() => "unverified",
        Some(_) => "supported",
    };
    let mut controls = service
        .map(|v| v["controls"].clone())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    controls["supported"] = json!(supported);
    controls["service"] = json!(state);
    controls["registration"] = record
        .map(|r| json!(r.phase))
        .unwrap_or_else(|| json!("not_installed"));
    controls["command_voice"] = json!(voice);
    if let Some(record) = active {
        controls["command_id"] = json!(record.registration.command_id);
        controls["command_version"] = json!(record.registration.command_version);
    }
    controls
}

pub(in crate::discord) fn add_status(place: &Place, cfg: &Config, status: &mut Value) {
    if cfg.text("mode") != "personal" {
        return;
    }
    let service = status.get("controls").is_some() || status["connected"] == true;
    let controls = place.bound(cfg).and_then(|place| {
        let record = Record::read(&place, cfg)?;
        if record.is_none() && place.ensure_owned(cfg).is_err() {
            return Ok(None);
        }
        if let Some(record) = record.as_ref().filter(|r| r.phase == Phase::Active) {
            record.matches(&place, cfg)?;
        }
        let voice = command_voice(&place, cfg)?;
        Ok(Some(describe(
            record.as_ref(),
            service.then_some(status),
            voice,
        )))
    });
    match controls {
        Ok(Some(controls)) => status["controls"] = controls,
        Ok(None) => {}
        Err(_) => {
            status["controls"] = json!({"registration":"unverified",
            "next":"Check swarm discord controls show and verify the personal enrollment."})
        }
    }
}

pub(in crate::discord) fn doctor(
    place: &Place,
    cfg: &Config,
    api: Option<&Discord>,
    status: Option<&Value>,
) -> Value {
    let check = || -> io::Result<&'static str> {
        let Some(record) = Record::read(place, cfg)? else {
            return Ok("not installed. Preview with swarm discord controls install --dry-run");
        };
        if record.phase == Phase::Removed {
            return Ok("removed");
        }
        let api =
            api.ok_or_else(|| invalid("check the bot credential before verifying controls"))?;
        if verified(place, cfg, api)?.is_none() {
            return Err(invalid(
                "controls disabled. Inspect swarm discord controls show and finish installation or removal",
            ));
        }
        match describe(Some(&record), status, record.registration.command_voice)["service"].as_str()
        {
            Some("restart_required") => Err(invalid(RESTART)),
            Some("offline") => Ok("registration verified. Start the connector to serve controls"),
            _ => Ok("verified private /swarm command and service support"),
        }
    };
    crate::discord::doctor::finding("personal controls", check())
}

pub(in crate::discord) fn execute(
    place: &Place,
    cfg: &Config,
    req: &Request<'_>,
) -> io::Result<Value> {
    enrolled(place, cfg)?;
    let preview = req.on("dry-run");
    let install_request = req.id == "install";
    let remove_request = req.id == "remove";
    let changing = !preview && (install_request || remove_request);
    // Only another explicit installer waits outside the short, shared grant guard.
    let _installer = changing
        .then(|| runtime::lock(&place.dir.join(".rust-controls-install.lock")))
        .transpose()
        .map_err(|_| {
            invalid("another controls change is in progress or the installer lock is unsafe")
        })?;
    let mut record = Record::read(place, cfg)?;
    if changing
        && remove_request
        && let Some(active) = record.as_ref().filter(|r| r.phase == Phase::Active)
    {
        let mut revoked = active.clone();
        revoked.phase = Phase::Revoked;
        save(place, cfg, Some(active), &revoked)?;
        record = Some(revoked);
    }
    let api = Discord::connect(cfg)?;
    verify_application(&api, cfg)?;
    let found = inspect(&api, cfg, record.as_ref())?;
    let service = service_status(place, cfg);
    let voice = req.on("voice-command") || command_voice(place, cfg)?;
    if install_request {
        if record.as_ref().is_some_and(|r| {
            r.phase == Phase::Revoked
                || matches!(r.phase, Phase::Active | Phase::Renaming) && found.is_none()
        }) {
            return Err(invalid(
                "finish swarm discord controls remove before installing again",
            ));
        }
        if service
            .as_ref()
            .is_some_and(|s| s["controls"]["supported"] != true)
            || service.is_none()
                && runtime::held_lock_identity(&place.dir.join("bridge.lock"))?.is_some()
        {
            return Err(invalid(RESTART));
        }
        if voice {
            check_voice(place, cfg)?;
        }
        scope_digest(place, cfg)?;
        if changing {
            record = Some(install(place, cfg, &api, record.as_ref(), found, voice)?);
        }
    } else if changing {
        if let Some(existing) = record.as_ref().filter(|r| r.phase != Phase::Removed) {
            record = Some(remove(place, cfg, &api, existing.clone(), found)?);
        }
    } else if !remove_request
        && let Some(active) = record.as_ref().filter(|r| r.phase == Phase::Active)
    {
        active.matches(place, cfg)?;
        if found.is_none() {
            return Err(invalid(
                "registered command is missing. Run swarm discord controls remove before reinstalling",
            ));
        }
    }
    let mut report = describe(record.as_ref(), service.as_ref(), voice);
    report["action"] = json!(req.id);
    report["dry_run"] = json!(preview);
    if preview || req.id == "show" {
        report["definition"] = schema::definition();
    }
    Ok(report)
}

#[cfg(test)]
mod tests;
