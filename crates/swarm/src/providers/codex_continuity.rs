//! Physical native-profile and rollout custody for an ordinary stopped Codex viewer.
use crate::ipc::field;
use crate::providers::codex_receipt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use time::OffsetDateTime;

fn owned(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let stat = file.metadata()?;
    let current = path.symlink_metadata()?;
    // SAFETY: UID lookup has no process side effects.
    if !stat.is_file()
        || stat.uid() != unsafe { libc::geteuid() }
        || stat.nlink() != 1
        || stat.mode() & 0o022 != 0
        || path.canonicalize()? != path
        || (stat.dev(), stat.ino()) != (current.dev(), current.ino())
    {
        return Err(io::Error::other(
            "Codex native file is outside proven owner custody",
        ));
    }
    Ok(file)
}

/// Names a profile whose config files carry no credential routing (ADR-032 D5).
pub(crate) const DEFAULT_ROUTING: &str = "default";

fn routing_digest(routing: &[Value]) -> Value {
    if routing.is_empty() {
        json!(DEFAULT_ROUTING)
    } else {
        json!(format!("{:x}", Sha256::digest(json!(routing).to_string())))
    }
}

/// Fingerprints one config file and adds its credential routing entries to `routing`. An
/// unparsable file contributes its whole digest, so any change to it refuses resume.
fn config(path: &Path, routing: &mut Vec<Value>) -> io::Result<Value> {
    match owned(path) {
        Ok(file) => {
            let meta = file.metadata()?;
            let mut data = Vec::new();
            file.take(1024 * 1024 + 1).read_to_end(&mut data)?;
            if data.len() > 1024 * 1024 {
                return Err(io::Error::other("Codex native config exceeds proof limit"));
            }
            let digest = format!("{:x}", Sha256::digest(&data));
            match std::str::from_utf8(&data)
                .ok()
                .and_then(super::codex_routing::routing)
            {
                Some(entries) => routing.extend(
                    entries
                        .into_iter()
                        .map(|(key, value)| json!([path, key, value])),
                ),
                None => routing.push(json!([path, "unparsable", digest])),
            }
            Ok(json!([meta.dev(), meta.ino(), digest]))
        }
        // A `.codex` that is a regular file cannot hold a config.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Value::Null)
        }
        Err(err) => Err(err),
    }
}

fn no_system_files(directory: &Path) -> io::Result<()> {
    match directory.symlink_metadata() {
        Ok(stat) if stat.is_dir() => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(_) => {
            return Err(io::Error::other(
                "Codex system configuration directory is not physical",
            ));
        }
    }
    for name in ["config.toml", "requirements.toml", "managed_config.toml"] {
        match directory.join(name).symlink_metadata() {
            Ok(_) => {
                return Err(io::Error::other(
                    "Codex continuity cannot verify managed system configuration",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn no_forced_preferences() -> io::Result<()> {
    use std::ffi::{c_char, c_void};
    type Cf = *const c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: Cf, value: *const c_char, encoding: u32) -> Cf;
        fn CFPreferencesAppSynchronize(app: Cf) -> u8;
        fn CFPreferencesAppValueIsForced(key: Cf, app: Cf) -> u8;
        fn CFRelease(value: Cf);
    }
    // SAFETY: The C literals are NUL-terminated; valid CF objects are checked and released.
    unsafe {
        let make = |value: &std::ffi::CStr| {
            CFStringCreateWithCString(std::ptr::null(), value.as_ptr(), 0x08000100)
        };
        let app = make(c"com.openai.codex");
        if app.is_null() {
            return Err(io::Error::other(
                "Codex managed preferences probe unavailable",
            ));
        }
        let result = (|| {
            if CFPreferencesAppSynchronize(app) == 0 {
                return Err(io::Error::other(
                    "Codex managed preferences probe unavailable",
                ));
            }
            for name in [c"config_toml_base64", c"requirements_toml_base64"] {
                let key = make(name);
                if key.is_null() {
                    return Err(io::Error::other(
                        "Codex managed preferences probe unavailable",
                    ));
                }
                let forced = CFPreferencesAppValueIsForced(key, app);
                CFRelease(key);
                if forced != 0 {
                    return Err(io::Error::other(
                        "Codex continuity cannot verify forced macOS configuration",
                    ));
                }
            }
            Ok(())
        })();
        CFRelease(app);
        result
    }
}

/// Reduces each config fingerprint to presence. Codex rewrites its own config files, so a new
/// inode or content is accepted drift; a config that appears or disappears still changes
/// authority (ADR-032 D1).
fn presence(profile: &Value, saved: &Value) -> Value {
    let mut profile = profile.clone();
    // Only use volume IDs when the original profile supplied them.
    if cfg!(target_os = "macos") {
        let native = profile["native_volume"].clone();
        if !saved["native_volume"].is_null()
            && let Some(dev) = profile["native_home_id"].get_mut(0)
        {
            *dev = native;
        }
        let volumes = profile["project_volumes"].clone();
        for entry in profile["project"].as_array_mut().into_iter().flatten() {
            if let Some(path) = entry[0].as_str()
                && !saved["project_volumes"][path].is_null()
            {
                let uuid = volumes[path].clone();
                if let Some(dev) = entry.get_mut(1) {
                    *dev = uuid;
                }
            }
        }
    }
    let mark = |config: &mut Value| {
        if !config.is_null() {
            *config = json!(true);
        }
    };
    for (key, value) in profile.as_object_mut().into_iter().flatten() {
        match key.as_str() {
            "config" | "cwd_config" => mark(value),
            "project" => value
                .as_array_mut()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.get_mut(3))
                .for_each(mark),
            _ => {}
        }
    }
    profile
}

/// Names the config files whose content or inode changed under an accepted origin.
pub(crate) fn config_drift(old: &Value, current: &Value) -> Vec<&'static str> {
    let now = current["project"].as_array();
    let project = old["project"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|entry| !entry[3].is_null() && !now.is_some_and(|now| now.contains(entry)));
    ["config", "cwd_config"]
        .into_iter()
        .filter(|key| old[*key] != current[*key])
        .chain(project.then_some("project"))
        .collect()
}

/// A profile saved by 1.0.11 has no routing digest: its routing is proved only by unchanged
/// config files or a current default routing.
fn same_routing(old: &Value, current: &Value) -> bool {
    match old.get("routing") {
        Some(routing) => routing == &current["routing"],
        None => current["routing"] == DEFAULT_ROUTING || config_drift(old, current).is_empty(),
    }
}

/// Names the parts of the native origin that differ, the account aside. A relocation may change
/// the checkout but must keep every applying project config and have no checkout config.
pub(crate) fn origin_changes(old: &Value, current: &Value, relocation: bool) -> Vec<&'static str> {
    let routing = !same_routing(old, current);
    let (old, current) = (&presence(old, old), &presence(current, old));
    let project = if relocation {
        !old["project"]
            .as_array()
            .zip(current["project"].as_array())
            .is_some_and(|(source, destination)| {
                let permitted = |from: &[Value], to: &[Value]| {
                    from.iter()
                        .all(|entry| entry[3].is_null() || to.contains(entry))
                };
                permitted(source, destination) && permitted(destination, source)
            })
    } else {
        old["project"] != current["project"]
    };
    let cwd_config = if relocation {
        !old["cwd_config"].is_null() || !current["cwd_config"].is_null()
    } else {
        old["cwd_config"] != current["cwd_config"]
    };
    let differs = |key: &str| old[key] != current[key] || relocation && old.get(key).is_none();
    [
        ("routing", routing),
        ("home", differs("home")),
        ("native_home", differs("native_home")),
        ("native_home_id", differs("native_home_id")),
        ("config", differs("config")),
        ("project", project),
        ("system_policy", differs("system_policy")),
        ("cwd_config", cwd_config),
    ]
    .into_iter()
    .filter_map(|(name, changed)| changed.then_some(name))
    .collect()
}

/// Another ChatGPT login (a plan or account change) is the owner's own; a changed API key, or a
/// move between ChatGPT and API-key billing, is a credential change.
pub(crate) fn account_refused(old: &Value, current: &Value) -> bool {
    let subscription = |profile: &Value| profile["account"]["kind"] == "native";
    old["account"] != current["account"] && !(subscription(old) && subscription(current))
}

pub(crate) fn same_origin(old: &Value, current: &Value) -> bool {
    origin_changes(old, current, false).is_empty()
}

#[cfg(test)]
fn relocation_origin(old: &Value, current: &Value) -> bool {
    origin_changes(old, current, true).is_empty()
}

/// The refusal for a resume, naming each part that caused it.
pub(crate) fn origin_refusal(changes: &[&str]) -> io::Error {
    io::Error::other(format!(
        "Codex native origin or authority changed ({})",
        changes.join(", ")
    ))
}

pub(crate) fn profile(env: &[(String, String)], cwd: &Path, options: &Value) -> io::Result<Value> {
    no_system_files(Path::new("/etc/codex"))?;
    #[cfg(target_os = "macos")]
    no_forced_preferences()?;
    let value = |key: &str| {
        env.iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    };
    let root = Path::new(value("HOME"));
    if !root.is_absolute()
        || root.canonicalize()? != root
        || !cwd.is_absolute()
        || cwd.canonicalize()? != cwd
    {
        return Err(io::Error::other(
            "Codex native profile or checkout is not physically rooted",
        ));
    }
    let explicit = value("CODEX_HOME");
    let home = if explicit.is_empty() {
        root.join(".codex")
    } else {
        super::codex::native_home(root, Path::new(explicit))?
    };
    let info = home.symlink_metadata()?;
    // SAFETY: UID lookup has no process side effects.
    if !info.is_dir() || info.uid() != unsafe { libc::geteuid() } || info.mode() & 0o022 != 0 {
        return Err(io::Error::other(
            "Codex native HOME is not a verified owner directory",
        ));
    }
    let key = value("OPENAI_API_KEY");
    let account = if !key.is_empty() {
        json!({"kind":"api-key","key_hash":format!("{:x}",Sha256::digest(key))})
    } else {
        let mut data = Vec::new();
        owned(&home.join("auth.json"))?
            .take(1024 * 1024 + 1)
            .read_to_end(&mut data)?;
        if data.len() > 1024 * 1024 {
            return Err(io::Error::other("Codex native auth exceeds proof limit"));
        }
        let auth: Value = serde_json::from_slice(&data)?;
        if auth["auth_mode"] == "apikey" && !field(&auth, "OPENAI_API_KEY").is_empty() {
            json!({"kind":"native-api-key","key_hash":format!("{:x}",Sha256::digest(field(&auth,"OPENAI_API_KEY")))})
        } else {
            let id = field(&auth["tokens"], "account_id");
            if auth["auth_mode"] != "chatgpt"
                || id.is_empty()
                || id.len() > 256
                || id.chars().any(char::is_control)
            {
                return Err(io::Error::other("unverified native Codex account"));
            }
            json!({"kind":"native","account":format!("{:x}",Sha256::digest(id))})
        }
    };
    let mut routing = Vec::new();
    let config_file = config(&home.join("config.toml"), &mut routing)?;
    let cwd_config = config(&cwd.join("config.toml"), &mut routing)?;
    let mut project = Vec::new();
    let mut volumes = json!({});
    for ancestor in cwd.ancestors() {
        let metadata = ancestor.metadata()?;
        let volume = crate::workspace::volume(ancestor, &metadata);
        if !volume.is_null() {
            volumes[ancestor.to_string_lossy().as_ref()] = volume;
        }
        project.push(json!([
            ancestor,
            metadata.dev(),
            metadata.ino(),
            config(&ancestor.join(".codex/config.toml"), &mut routing)?
        ]));
    }
    let mut profile = json!({"home":root,"native_home":home,"native_home_id":[info.dev(),info.ino()],"path":value("PATH"),
        "config":config_file,"project":project,"account":account,
        "system_policy":"absent-v1", "cwd_config":cwd_config,"routing":routing_digest(&routing),
        "options":options.as_object().cloned().unwrap_or_default()});
    if cfg!(target_os = "macos") {
        profile["native_volume"] = crate::workspace::volume(&home, &info);
        profile["project_volumes"] = volumes;
    }
    Ok(profile)
}

/// Extra evidence recorded since 1.0.14 does not invalidate a legacy exact match.
pub(crate) fn exact_profile(saved: &Value, mut current: Value) -> bool {
    if saved.get("native_volume").is_none()
        && saved.get("project_volumes").is_none()
        && let Some(fields) = current.as_object_mut()
    {
        fields.remove("native_volume");
        fields.remove("project_volumes");
    }
    saved == &current
}

fn rollout_id(name: &str) -> Option<&str> {
    let name = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = name.get(20..56)?;
    if name.as_bytes().get(19) != Some(&b'-') || !codex_receipt::canonical_thread(id) {
        return None;
    }
    match name.len() {
        56 => Some(id),
        93 if name.as_bytes()[56] == b'_'
            && name.get(57..).is_some_and(codex_receipt::canonical_thread) =>
        {
            Some(id)
        }
        _ => None,
    }
}

mod restore_zstd;
pub(crate) use restore_zstd::restore_compressed;

struct ExternalFile {
    path: std::path::PathBuf,
    id: String,
    archived: bool,
}

fn external_files(home: &Path, archived: bool, selected: &str) -> io::Result<Vec<ExternalFile>> {
    if !selected.is_empty() && !codex_receipt::canonical_thread(selected) {
        return Err(io::Error::other("invalid Codex conversation ID"));
    }
    if home
        .symlink_metadata()
        .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        && home.is_absolute()
    {
        return Ok(Vec::new());
    }
    if !home.is_absolute() || home.canonicalize()? != home || !home.symlink_metadata()?.is_dir() {
        return Err(io::Error::other(
            "Codex discovery requires a rooted native home",
        ));
    }
    let mut files = Vec::new();
    let mut visited = 0;
    for (root, is_archived) in [("sessions", false), ("archived_sessions", true)] {
        if is_archived && !archived {
            continue;
        }
        let mut pending = vec![(home.join(root), 0)];
        while let Some((dir, depth)) = pending.pop() {
            match dir.symlink_metadata() {
                Err(err) if err.kind() == io::ErrorKind::NotFound && depth == 0 => continue,
                Ok(stat) if stat.is_dir() && dir.canonicalize()? == dir => {}
                _ => return Err(io::Error::other("unsafe Codex rollout directory")),
            }
            for child in fs::read_dir(&dir)? {
                let child = child?;
                visited += 1;
                if visited > 16_384 || depth > 8 {
                    return Err(io::Error::other(
                        "Codex rollout discovery exceeds inventory bounds",
                    ));
                }
                if child.file_type()?.is_dir() {
                    pending.push((child.path(), depth + 1));
                    continue;
                }
                let name = child.file_name();
                let Some(name) = name.to_str() else { continue };
                // Compressed backups are only relevant to an exact, owner-selected thread.
                let plain = if selected.is_empty() {
                    name
                } else {
                    name.strip_suffix(".zst").unwrap_or(name)
                };
                if let Some(id) = rollout_id(plain)
                    && (selected.is_empty() || id == selected)
                {
                    files.push(ExternalFile {
                        path: child.path(),
                        id: id.into(),
                        archived: is_archived,
                    });
                }
            }
        }
    }
    Ok(files)
}

fn external_info(header: &[u8], id: &str, source: &str) -> io::Result<Option<Value>> {
    if header.len() > 64 * 1024 || header.last() != Some(&b'\n') {
        return Err(io::Error::other(
            "Codex external rollout metadata exceeds safe bounds",
        ));
    }
    let mut node: Value = serde_json::from_slice(header)?;
    let info = node.get_mut("payload").map(Value::take).unwrap_or_default();
    if node["type"] != "session_meta" || info["id"] != id || info["source"].is_null() {
        return Err(io::Error::other("invalid Codex external rollout metadata"));
    }
    if info["source"] != source {
        return Ok(None);
    }
    let cwd = Path::new(field(&info, "cwd"));
    if !cwd.is_absolute() || !cwd.is_dir() || cwd.canonicalize()? != cwd {
        return Err(io::Error::other(
            "Codex external rollout checkout is not physically rooted",
        ));
    }
    Ok(Some(info))
}

pub(crate) fn discover_external(
    home: &Path,
    archived: bool,
    selected: &str,
    app_server: bool,
) -> io::Result<Vec<Value>> {
    if app_server && selected.is_empty() {
        return Err(io::Error::other(
            "Codex app-server recovery requires an exact conversation ID",
        ));
    }
    let mut items = std::collections::BTreeMap::new();
    let mut bytes = 0;
    let source = if app_server { "vscode" } else { "cli" };
    let mut compressed = false;
    let mut plain = false;
    for ExternalFile { path, id, archived } in external_files(home, archived, selected)? {
        if path.extension().is_some_and(|ext| ext == "zst") {
            compressed |= !archived;
            continue;
        }
        plain = true;
        let file = owned(&path)?;
        let meta = file.metadata()?;
        let mut header = Vec::new();
        BufReader::new(file.take(64 * 1024 + 1)).read_until(b'\n', &mut header)?;
        bytes += header.len();
        if bytes > 16 << 20 {
            return Err(io::Error::other(
                "Codex external rollout metadata exceeds safe bounds",
            ));
        }
        let Some(info) = external_info(&header, &id, source)? else {
            continue;
        };
        let mut proof = json!({"id":id,"cwd":info["cwd"],"archived":archived,
            "version":info["cli_version"],"path":path,"identity":[meta.dev(),meta.ino()],
            "volume":crate::workspace::volume(&path,&meta),
            "mtime":[meta.mtime(),meta.mtime_nsec()],"size":meta.len(),
            "header":format!("{:x}",Sha256::digest(&header))});
        if app_server {
            proof["source"] = json!(source);
        }
        if items.insert(id, proof).is_some() {
            return Err(io::Error::other("ambiguous Codex external rollout"));
        }
    }
    if compressed && !plain {
        return Err(io::Error::other(
            "compressed Codex rollout found; inspect with swarm reattach --cli codex --session ID --restore-zstd --dry-run (add --app-server for a viewer)",
        ));
    }
    Ok(items.into_values().collect())
}

pub(crate) fn rollout(home: &Path, cwd: &Path, thread: &str) -> io::Result<Value> {
    read_rollout(home, cwd, thread, false, None, false)
}

/// A verified viewer root in another directory invalidates focus but cannot be selected here.
/// Return a null anchor so its writer still holds that conversation.
pub(crate) fn viewer_rollout(home: &Path, cwd: &Path, thread: &str) -> io::Result<Value> {
    read_rollout(home, cwd, thread, false, None, true)
}

pub(crate) fn go_rollout(
    home: &Path,
    cwd: &Path,
    thread: &str,
    version: &str,
) -> io::Result<Value> {
    read_rollout(home, cwd, thread, true, Some(version), false)
}

fn read_rollout(
    home: &Path,
    cwd: &Path,
    thread: &str,
    literal: bool,
    go_version: Option<&str>,
    user_root: bool,
) -> io::Result<Value> {
    if !codex_receipt::canonical_thread(thread) || thread.as_bytes().get(14) != Some(&b'7') {
        return Err(io::Error::other(
            "Codex rollout requires a canonical UUIDv7 thread",
        ));
    }
    let compact = thread[..13].replace('-', "");
    let ms = u64::from_str_radix(&compact, 16).map_err(io::Error::other)?;
    let day = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(io::Error::other)?;
    if !home.is_absolute() || home.canonicalize()? != home {
        return Err(io::Error::other(
            "Codex rollout home is not physically rooted",
        ));
    }
    let date = day.date();
    let mut found = None;
    for candidate in [Some(date), date.next_day(), date.previous_day()]
        .into_iter()
        .flatten()
    {
        if let Some(path) = find_rollout_day(home, candidate, thread)?
            && found.replace(path).is_some()
        {
            return Err(io::Error::other(
                "ambiguous Codex native rollout across dates",
            ));
        }
    }
    let path = found.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "exact Codex native rollout not found",
        )
    })?;
    let file = owned(&path)?;
    let stat = file.metadata()?;
    let mut line = Vec::new();
    BufReader::new(file.take(1 << 20)).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::other("incomplete Codex rollout header"));
    }
    let row: Value = serde_json::from_slice(&line)?;
    let recorded = Path::new(field(&row["payload"], "cwd"));
    let matches = cwd.is_absolute()
        && if literal {
            recorded == cwd
        } else {
            recorded
                .canonicalize()
                .is_ok_and(|directory| directory == cwd)
        };
    if row["type"] != "session_meta"
        || row["payload"]["id"] != thread
        || !user_root && !matches
        || user_root
            && (!recorded.is_absolute()
                || !row["payload"]["thread_source"].is_null()
                    && row["payload"]["thread_source"] != "user"
                || !matches!(field(&row["payload"], "source"), "cli" | "vscode")
                || !row["payload"]["parent_thread_id"].is_null())
        || go_version.is_some_and(|version| {
            row["payload"]["source"] != "vscode" || row["payload"]["cli_version"] != version
        })
    {
        return Err(io::Error::other("Codex rollout root or checkout differs"));
    }
    if !matches {
        return Ok(Value::Null);
    }
    Ok(
        json!({"path":path,"identity":[stat.dev(),stat.ino()],"volume":crate::workspace::volume(&path,&stat),
        "header":format!("{:x}",Sha256::digest(&line))}),
    )
}

pub(crate) fn matches_rollout(anchor: &Value, current: &Value) -> bool {
    anchor.is_object()
        && anchor["path"] == current["path"]
        && crate::workspace::matches_identity(
            &anchor["identity"],
            &anchor["volume"],
            &current["identity"],
            &current["volume"],
        )
        && (anchor["header"].is_null() || anchor["header"] == current["header"])
}

/// File names locate possible repairs, never authorize importing or replacing a history.
pub(crate) fn history_help(home: &Path, thread: &str, unwritten: bool) -> io::Error {
    use crate::ipc::resume::repair;
    if let Ok(files) = external_files(home, true, thread) {
        match files.as_slice() {
            [file] if file.archived => {
                return repair(
                    "history_archived",
                    "An archived Codex rollout was found. Unarchive the chosen thread in Codex before reopening.",
                );
            }
            [file] if file.path.extension().is_some_and(|ext| ext == "zst") => {
                return repair(
                    "history_compressed",
                    format!(
                        "A compressed Codex rollout was found. Inspect with swarm reattach --cli codex --app-server --session {thread} --restore-zstd --dry-run"
                    ),
                );
            }
            [] if unwritten => {
                return repair(
                    "no_turn_recorded",
                    "Codex reported no saved rollout before the first observed turn. Check native history or start a separate conversation with n.",
                );
            }
            _ => (),
        }
    }
    repair(
        "history_unavailable",
        format!(
            "Codex rollout for {thread} is missing or unavailable. Check the original Codex home and its backups."
        ),
    )
}

/// Offer only histories still bound to the observed file and checkout.
pub(crate) fn resume_thread(
    session: &Path,
    token: &str,
    previous: &Value,
    options: &Value,
    viewer: Option<(&Path, &Value)>,
) -> io::Result<(String, Value)> {
    use crate::supervisor::runtime;
    let saved = previous
        .get("external_rollout")
        .unwrap_or(&previous["rollout"]);
    let pinned = field(previous, "thread");
    let observed = match runtime::read_json(&session.join("observation.json")) {
        Ok(record) if record["token"] == token => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound && saved["header"].is_string() => {
            json!({"conversation_id":pinned})
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {
            return Err(crate::ipc::resume::repair(
                "identity_unverified",
                "source has no verified Codex conversation",
            ));
        }
    };
    let thread = field(&observed, "conversation_id");
    if !codex_receipt::canonical_thread(thread) || !previous.is_null() && pinned != thread {
        return Err(crate::ipc::resume::repair(
            "identity_unverified",
            "unverified Codex thread identity",
        ));
    }
    let changed = match runtime::read_json(&session.join("codex-thread-changed.json")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => observed["primary_changed"] == true,
        Err(e) => return Err(e),
        // Older shims also wrote this token-only marker for subagents.
        Ok(marker)
            if marker == json!({"token":token})
                && pinned == thread
                && saved["header"].is_string()
                && matches_rollout(saved, &observed["rollout"])
                && observed["primary_changed"] != true =>
        {
            false
        }
        Ok(marker) if marker == json!({"token":token,"primary_changed":true}) => true,
        Ok(_) => return Err(io::Error::other("unverified Codex conversation change")),
    };
    if changed {
        let refused = || {
            io::Error::other(
                "Codex conversation changed in the viewer; reattach the intended thread by ID",
            )
        };
        let (cwd, profile) = viewer
            .filter(|_| options.get("resume_relocate").is_none())
            .ok_or_else(refused)?;
        let home = Path::new(field(profile, "native_home"));
        let original = (observed["rollout"]["header"].is_string()
            && retained_rollout(home, cwd, thread, previous)
                .is_ok_and(|current| matches_rollout(&observed["rollout"], &current))
            && (previous.is_null()
                || saved["header"].is_string() && matches_rollout(saved, &observed["rollout"])))
        .then_some((thread, Path::new(field(&observed["rollout"], "path"))));
        let opened: Vec<_> = observed["opened"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(id, file)| {
                id.as_str() != thread
                    && codex_receipt::canonical_thread(id)
                    && file["header"].is_string()
                    && viewer_rollout(home, cwd, id)
                        .is_ok_and(|current| matches_rollout(file, &current))
            })
            .map(|(id, file)| (id.as_str(), Path::new(field(file, "path"))))
            .collect();
        if original.is_none() && opened.is_empty() {
            return Err(refused());
        }
        let chosen = crate::ipc::resume::Choice::select(
            options,
            cwd,
            original,
            opened,
            true,
            false,
            &json!([token, previous, observed, profile]),
        )?;
        let rollout = if chosen == thread {
            &observed["rollout"]
        } else {
            &observed["opened"][&chosen]
        };
        return Ok((chosen, rollout.clone()));
    }
    if options.get("resume_choice").is_some() {
        return Err(io::Error::other(
            "Codex resume choice no longer matches this session",
        ));
    }
    Ok((thread.to_owned(), observed["rollout"].clone()))
}

pub(crate) fn verify_observed_rollout(
    session: &Path,
    token: &str,
    thread: &str,
    current: &Value,
) -> io::Result<bool> {
    let observed = crate::supervisor::runtime::read_json(&session.join("observation.json"))?;
    if observed["token"] != token
        || observed["conversation_id"] != thread
        || !observed["rollout"].is_null() && !matches_rollout(&observed["rollout"], current)
    {
        return Err(io::Error::other(
            "original Codex rollout differs from the observed worker",
        ));
    }
    Ok(!observed["rollout"].is_null())
}

pub(crate) fn retained_rollout(
    home: &Path,
    cwd: &Path,
    thread: &str,
    reservation: &Value,
) -> io::Result<Value> {
    checked_rollout(home, cwd, thread, reservation, false)
}

pub(crate) fn relocating_rollout(
    home: &Path,
    cwd: &Path,
    thread: &str,
    reservation: &Value,
) -> io::Result<Value> {
    checked_rollout(home, cwd, thread, reservation, true)
}

fn checked_rollout(
    home: &Path,
    cwd: &Path,
    thread: &str,
    reservation: &Value,
    relocate: bool,
) -> io::Result<Value> {
    let original = reservation["source_cwd"].as_str().map(Path::new);
    let current = read_rollout(
        home,
        original.unwrap_or(cwd),
        thread,
        relocate || original.is_some(),
        None,
        false,
    )?;
    if !reservation.is_null() {
        let original = reservation
            .get("external_rollout")
            .or_else(|| reservation.get("rollout"));
        if reservation["thread"] != thread
            || !original.is_some_and(|anchor| matches_rollout(anchor, &current))
        {
            return Err(io::Error::other(
                "original Codex rollout was replaced after acquisition",
            ));
        }
    }
    Ok(current)
}

fn find_rollout_day(
    home: &Path,
    day: time::Date,
    thread: &str,
) -> io::Result<Option<std::path::PathBuf>> {
    let mut rooted = home.to_owned();
    let year = format!("{:04}", day.year());
    let month = format!("{:02}", u8::from(day.month()));
    let date = format!("{:02}", day.day());
    for component in ["sessions", &year, &month, &date] {
        rooted.push(component);
        let meta = match rooted.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !meta.is_dir() || rooted.canonicalize()? != rooted {
            return Err(io::Error::other("Codex rollout directory is an alias"));
        }
    }
    let mut result = None;
    for (index, entry) in fs::read_dir(&rooted)?.enumerate() {
        if index >= 2048 {
            return Err(io::Error::other(
                "Codex rollout day exceeds the bounded inventory",
            ));
        }
        let entry = entry?;
        if entry.file_name().to_str().and_then(rollout_id) == Some(thread) {
            if result.is_some() {
                return Err(io::Error::other("ambiguous Codex native rollout"));
            }
            result = Some(entry.path());
        }
    }
    Ok(result)
}

pub(crate) fn verify_handoff(session_dir: &Path, lineage: &Value) -> io::Result<()> {
    use crate::supervisor::runtime;
    let id = field(lineage, "spawned_from");
    if !runtime::valid_id(id) {
        return Err(io::Error::other("invalid native handoff source"));
    }
    let sessions = session_dir
        .parent()
        .ok_or_else(|| io::Error::other("missing session root"))?;
    let owner = sessions
        .parent()
        .ok_or_else(|| io::Error::other("missing owner root"))?;
    let source = sessions.join(id);
    let proof = &lineage["hands_off"];
    let cwd = Path::new(field(proof, "cwd"));
    let thread = field(proof, "conversation");
    let meta = runtime::read_json(&source.join("session.json"))?;
    let token = field(&meta, "token");
    let record = runtime::read_json(&source.join("codex-profile.json"))?;
    let observed = runtime::read_json(&source.join("observation.json"))?;
    if token.is_empty()
        || meta["id"] != id
        || meta["provider"]["name"] != "codex"
        || meta["provider"]["mode"] != "managed"
        || proof["instance"] != codex_receipt::instance(token)
        || record["token"] != token
        || observed["token"] != token
        || observed["conversation_id"] != thread
        || !source
            .join("codex-thread-changed.json")
            .symlink_metadata()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        return Err(io::Error::other(
            "Codex handoff source changed before launch",
        ));
    }
    let raw = json!(crate::environment::restore(owner)?);
    super::codex::refuse_unqualified_origin(&raw)?;
    let mut env = runtime::launch_env(&raw);
    let original = &record["profile"];
    let home = Path::new(field(original, "home"));
    if let Some(native) = super::codex::explicit_home(&raw, home)? {
        env.push(("CODEX_HOME".into(), native.to_string_lossy().into_owned()));
    }
    let current = profile(&env, cwd, &original["options"])?;
    let admitted = &proof["profile"];
    let file = retained_rollout(
        Path::new(field(&current, "native_home")),
        cwd,
        thread,
        &meta["codex_resume"],
    )?;
    verify_observed_rollout(&source, token, thread, &file)?;
    let dir = cwd.metadata()?;
    if !same_origin(original, &current)
        || !same_origin(admitted, &current)
        || admitted["account"] != current["account"]
        || account_refused(original, &current)
        || file["path"] != proof["transcript"]
        || file["identity"] != proof["identity"]
        || proof["cwd_identity"] != json!([dir.dev(), dir.ino()])
    {
        return Err(io::Error::other(
            "Codex handoff artifact changed before launch",
        ));
    }
    Ok(())
}

/// Reads one worker turn by its opening prompt or by an admitted native scope.
pub(crate) fn worker_turn(
    home: &Path,
    cwd: &Path,
    thread: &str,
    prompt: &str,
    target: Option<(&str, &str)>,
    budget: usize,
    only_opening: bool,
) -> io::Result<Option<Value>> {
    let anchor = rollout(home, cwd, thread)?;
    let path = Path::new(field(&anchor, "path"));
    let file = owned(path)?;
    let metadata = file.metadata()?;
    if anchor["identity"] != json!([metadata.dev(), metadata.ino()]) {
        return Err(io::Error::other("Codex worker rollout was replaced"));
    }
    // Keep the scan tied to the initially opened file and the observed byte window.
    let cap = 64 << 20;
    if only_opening && metadata.len() >= cap {
        return Err(io::Error::other(
            "Codex worker evidence exceeds the proof limit",
        ));
    }
    let mut reader = BufReader::new(file.take(metadata.len().min(cap)));
    let evidence = scan_worker_turn(
        &mut reader,
        thread,
        cwd,
        prompt,
        target,
        budget,
        only_opening,
    )?;
    if anchor != rollout(home, cwd, thread)? {
        return Err(io::Error::other("Codex worker rollout changed"));
    }
    if evidence.is_none() && metadata.len() >= cap {
        return Err(io::Error::other(
            "Codex worker evidence exceeds the proof limit",
        ));
    }
    Ok(evidence)
}

fn scan_worker_turn(
    reader: &mut impl BufRead,
    thread: &str,
    cwd: &Path,
    prompt: &str,
    target: Option<(&str, &str)>,
    budget: usize,
    only_opening: bool,
) -> io::Result<Option<Value>> {
    let invalid = || io::Error::other("invalid Codex worker rollout evidence");
    let mut bytes = String::new();
    let mut read = || -> io::Result<Option<Value>> {
        bytes.clear();
        (&mut *reader).take((2 << 20) + 1).read_line(&mut bytes)?;
        if bytes.len() > 2 << 20 {
            return Err(invalid());
        }
        if !bytes.ends_with('\n') {
            if only_opening && !bytes.is_empty() {
                return Err(invalid());
            }
            return Ok(None);
        }
        if !super::codex_context_guard::unique_keys(&bytes) {
            return Err(invalid());
        }
        Ok(Some(serde_json::from_str(&bytes)?))
    };
    let head = read()?.ok_or_else(invalid)?;
    if head["type"] != "session_meta"
        || head["payload"]["id"] != thread
        || head["payload"]["cwd"] != json!(cwd)
    {
        return Err(invalid());
    }
    let mut active = String::new();
    let mut matched = false;
    let mut terminal = None;
    while let Some(row) = read()? {
        if row["type"] != "event_msg" {
            continue;
        }
        let p = &row["payload"];
        let id = field(p, "turn_id");
        let kind = field(p, "type");
        let selected = !active.is_empty() && target.is_none_or(|(turn, _)| active == turn);
        if p.get("thread_id").is_some_and(|v| v != thread) {
            return Err(invalid());
        }
        if terminal.is_some() {
            if kind == "task_started" {
                return Ok(None);
            }
            continue;
        }
        match kind {
            "task_started" => {
                if selected {
                    return Ok(None);
                }
                if !codex_receipt::canonical_thread(id) {
                    return Err(invalid());
                }
                active = id.to_owned();
            }
            "item_completed" | "user_message" if selected => {
                let item = &p["item"];
                let input_id = target.map(|(_, input)| input);
                let input = if kind == "user_message" {
                    let plain = ["images", "file_ids", "local_images", "audio"]
                        .iter()
                        .all(|key| {
                            p[*key].is_null() || p[*key].as_array().is_some_and(Vec::is_empty)
                        });
                    (plain && input_id.is_none_or(|input| p["client_id"] == input))
                        .then(|| field(p, "message"))
                } else if item["type"] == "UserMessage" {
                    item["content"]
                        .as_array()
                        .filter(|parts| parts.len() == 1)
                        .and_then(|parts| {
                            (id == active
                                && !field(item, "id").is_empty()
                                && input_id.is_none_or(|input| item["client_id"] == input)
                                && parts[0]["type"] == "text"
                                && (parts[0]["text_elements"].is_null()
                                    || parts[0]["text_elements"]
                                        .as_array()
                                        .is_some_and(Vec::is_empty)))
                            .then(|| field(&parts[0], "text"))
                        })
                } else {
                    continue;
                };
                if matched
                    || !id.is_empty() && id != active
                    || input
                        .is_none_or(|text| text.is_empty() || codex_receipt::hash(text) != prompt)
                {
                    return Ok(None);
                }
                matched = true;
            }
            "task_complete" | "turn_aborted" if selected => {
                if id != active || !matched {
                    return Ok(None);
                }
                let state = if kind == "turn_aborted" {
                    "interrupted"
                } else if p["error"].is_null() {
                    "completed"
                } else {
                    "failed"
                };
                let text = if state == "completed" {
                    field(p, "last_agent_message").trim()
                } else {
                    ""
                };
                let mut end = text.len().min(budget.min(4096));
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                terminal = Some(json!({"turn_id":id,"state":state,"text":&text[..end],
                    "text_truncated":end != text.len()}));
                if !only_opening {
                    return Ok(terminal);
                }
            }
            _ => {}
        }
    }
    Ok(terminal)
}

pub(crate) fn initial_history(anchor: &Value, thread: &str) -> io::Result<Vec<Value>> {
    let file = owned(Path::new(field(anchor, "path")))?;
    let stat = file.metadata()?;
    if anchor["identity"] != json!([stat.dev(), stat.ino()]) || stat.len() > 4 << 20 {
        return Err(io::Error::other(
            "Codex opening history is outside the bounded proof",
        ));
    }
    let mut output = Vec::new();
    let mut user = None;
    let mut assistant = None;
    let mut turn = String::new();
    let mut reader = BufReader::new(file.take(4 << 20));
    let mut line = Vec::new();
    if reader.read_until(b'\n', &mut line)? == 0
        || line.last() != Some(&b'\n')
        || anchor["header"] != format!("{:x}", Sha256::digest(&line))
    {
        return Err(io::Error::other("Codex opening history header changed"));
    }
    line.clear();
    while reader.read_until(b'\n', &mut line)? > 0 && line.last() == Some(&b'\n') {
        let row: Value = serde_json::from_slice(&line)?;
        line.clear();
        if row["type"] != "event_msg" {
            continue;
        }
        let event = &row["payload"];
        match field(event, "type") {
            "task_started" => {
                let next = field(event, "turn_id");
                let root = field(event, "root_turn_id");
                if !next.is_empty() && (root.is_empty() || root == next) {
                    turn = next.to_owned();
                    user = None;
                    assistant = None;
                }
            }
            "item_completed"
                if event["thread_id"] == thread && !turn.is_empty() && event["turn_id"] == turn =>
            {
                let item = &event["item"];
                let Some(parts) = item["content"].as_array() else {
                    continue;
                };
                if parts.len() != 1 {
                    continue;
                }
                let text = field(&parts[0], "text");
                if text.is_empty() || text.len() > 4096 {
                    continue;
                }
                match (field(item, "type"), field(&parts[0], "type")) {
                    ("UserMessage", "text") => {
                        user = Some(
                            json!({"kind":"user_message","status":"completed","text":text,"turn_id":turn}),
                        )
                    }
                    ("AgentMessage", "Text") => {
                        assistant = Some(
                            json!({"kind":"agent_message","status":"completed","text":text,"turn_id":turn}),
                        )
                    }
                    _ => {}
                }
            }
            "task_complete" if !turn.is_empty() && event["turn_id"] == turn => {
                if assistant
                    .as_ref()
                    .is_some_and(|reply| reply["text"] == event["last_agent_message"])
                {
                    output.extend(user.take().into_iter().chain(assistant.take()));
                }
                turn.clear();
                if output.len() >= 16 {
                    break;
                }
            }
            _ => {}
        }
    }
    Ok(output)
}

pub(crate) fn relogin_proof(
    session: &Path,
    token: &str,
    cwd: &Path,
    environment: &[(String, String)],
    thread: &str,
) -> io::Result<Value> {
    use crate::supervisor::runtime;
    let reservation = runtime::read_json(&session.join("session.json"))?;
    let folder = cwd.metadata()?;
    let identity = json!([folder.dev(), folder.ino()]);
    if reservation["token"] != token
        || reservation["cwd"].as_str().map(Path::new) != Some(cwd)
        || !crate::workspace::matches_path(
            &reservation["cwd_identity"],
            &reservation["cwd_volume"],
            cwd,
            &folder,
        )
        || cwd.canonicalize()? != cwd
        || !reservation["checkout"].is_null()
        || !reservation["manager"].is_null()
        || !reservation["mailbox"].is_null()
        || !reservation["schedule"].is_null()
    {
        return Err(io::Error::other(
            "original Codex checkout or worker scope changed",
        ));
    }
    match session.join("codex-thread-changed.json").symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => {
            return Err(io::Error::other(
                "original Codex thread custody is ambiguous",
            ));
        }
    }
    let origin = runtime::read_json(&session.join("codex-profile.json"))?;
    let old = &origin["profile"];
    let current = profile(environment, cwd, &old["options"])?;
    let mut unchanged = old.clone();
    unchanged["account"] = current["account"].clone();
    if origin["token"] != token
        || !exact_profile(&unchanged, current.clone())
        || old["account"] == current["account"]
    {
        return Err(io::Error::other("Codex native origin or authority changed"));
    }
    let rollover = retained_rollout(
        Path::new(field(old, "native_home")),
        cwd,
        thread,
        &reservation["codex_resume"],
    )?;
    verify_observed_rollout(session, token, thread, &rollover)?;
    Ok(json!({
        "from":old["account"], "to":current["account"], "thread":thread, "rollout":rollover,
        "profile":current, "cwd_identity":identity,
    }))
}

pub(crate) fn newer_or_same(current: &str, saved: &str) -> bool {
    crate::providers::claude::release(current)
        .zip(crate::providers::claude::release(saved))
        .is_some_and(|(cur, old)| cur >= old)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::runtime;

    #[test]
    fn device_renumbering_keeps_codex_origin_and_rollout_only_with_volume_evidence() {
        let uuid = json!(vec![1u8; 16]);
        let mut old = json!({"native_home_id":[10,20],"native_volume":uuid,
            "project":[["/work",10,30,null]], "project_volumes":{"/work":uuid},
            "identity":[10,40],"volume":uuid,"path":"/rollout","header":"abc"});
        let mut new = old.clone();
        new["native_home_id"][0] = json!(11);
        new["project"][0][1] = json!(11);
        new["identity"][0] = json!(11);
        assert_eq!(same_origin(&old, &new), cfg!(target_os = "macos"));
        assert_eq!(matches_rollout(&old, &new), cfg!(target_os = "macos"));
        for key in ["native_volume", "project_volumes"] {
            let mut replaced = old.clone();
            replaced[key] = Value::Null;
            if cfg!(target_os = "macos") {
                assert!(!same_origin(&old, &replaced));
            }
        }
        new["identity"][1] = json!(41);
        assert!(!matches_rollout(&old, &new));
        let original = old.clone();
        old.as_object_mut().unwrap().remove("native_volume");
        old.as_object_mut().unwrap().remove("project_volumes");
        assert!(exact_profile(&old, original));
        assert!(!same_origin(&old, &new));
        assert!(!exact_profile(&old, new));
    }

    #[test]
    fn relocation_preserves_only_shared_project_configuration() {
        let source = json!({"home":"/home","native_home":"/home/.codex","native_home_id":[1,2],
        "config":null,"system_policy":"absent-v1","project":[
            ["/projects/old",1,3,null],["/projects",1,4,[1,5,"same"]],
        ]});
        let mut chosen = source.clone();
        chosen["project"][0] = json!(["/projects/new", 1, 6, null]);
        assert!(relocation_origin(&source, &chosen));
        chosen["project"][0][3] = json!([1, 7, "unreviewed"]);
        assert!(!relocation_origin(&source, &chosen));
        chosen["project"][0][3] = Value::Null;
        chosen["project"][1][2] = json!(8);
        assert!(!relocation_origin(&source, &chosen));
    }

    /// Provider rewrites of a config file are accepted drift; presence and home are authority.
    fn accepts_only_config_rewrites(origin: fn(&Value, &Value) -> bool, old: &Value, new: &Value) {
        assert!(origin(old, new));
        for pointer in ["/config", "/cwd_config", "/project/0/3", "/project/1/3"] {
            let mut changed = new.clone();
            let config = changed.pointer_mut(pointer).unwrap();
            *config = if config.is_null() {
                json!([1, 99, "added"])
            } else {
                Value::Null
            };
            assert!(!origin(old, &changed), "{pointer}");
        }
        for (key, value) in [
            ("home", json!("/other")),
            ("native_home", json!("/other/.codex")),
            ("native_home_id", json!([1, 99])),
        ] {
            let mut changed = new.clone();
            changed[key] = value;
            assert!(!origin(old, &changed), "{key}");
        }
    }

    #[test]
    fn rewritten_config_content_keeps_the_native_origin() {
        let old = json!({"home":"/home","native_home":"/home/.codex","native_home_id":[1,2],
        "config":[1,3,"preferences"],"cwd_config":[1,4,"checkout"],"system_policy":"absent-v1","routing":"default",
        "project":[["/projects/work",1,5,null],["/projects",1,6,[1,7,"project"]]]});
        let mut rewritten = old.clone();
        rewritten["config"] = json!([1, 8, "rewritten"]);
        rewritten["cwd_config"] = json!([1, 9, "rewritten"]);
        rewritten["project"][1][3] = json!([1, 10, "rewritten"]);
        accepts_only_config_rewrites(same_origin, &old, &rewritten);
        assert_eq!(
            config_drift(&old, &rewritten),
            ["config", "cwd_config", "project"]
        );
        assert!(config_drift(&old, &old).is_empty());

        let mut source = old.clone();
        source["cwd_config"] = Value::Null;
        let mut chosen = rewritten;
        chosen["cwd_config"] = Value::Null;
        chosen["project"][0] = json!(["/projects/new", 1, 11, null]);
        accepts_only_config_rewrites(relocation_origin, &source, &chosen);
        assert_eq!(config_drift(&source, &chosen), ["config", "project"]);
    }

    #[test]
    fn credential_routing_changes_refuse_but_preference_rewrites_do_not() {
        let old = json!({"home":"/home","native_home":"/home/.codex","native_home_id":[1,2],
        "config":[1,3,"preferences"],"cwd_config":null,"system_policy":"absent-v1",
        "project":[["/projects/work",1,5,null]],"routing":"proxy-a"});
        let mut rewritten = old.clone();
        rewritten["config"] = json!([1, 8, "rewritten"]);
        assert!(same_origin(&old, &rewritten));
        assert!(relocation_origin(&old, &rewritten));
        rewritten["routing"] = json!("proxy-b");
        assert!(!same_origin(&old, &rewritten));
        assert!(!relocation_origin(&old, &rewritten));
    }

    /// Profiles saved by 1.0.11 carry no routing digest: unknown routing is accepted only when
    /// the config files are unchanged or the current routing is the provider default.
    #[test]
    fn legacy_profiles_without_routing_accept_only_provable_routing() {
        let legacy = json!({"home":"/home","native_home":"/home/.codex","native_home_id":[1,2],
        "config":[1,3,"preferences"],"cwd_config":null,"system_policy":"absent-v1",
        "project":[["/projects/work",1,5,null]]});
        let mut current = legacy.clone();
        current["routing"] = json!(DEFAULT_ROUTING);
        current["config"] = json!([1, 8, "rewritten"]);
        assert!(same_origin(&legacy, &current));
        current["routing"] = json!("proxy");
        assert!(!same_origin(&legacy, &current));
        current["config"] = legacy["config"].clone();
        assert!(same_origin(&legacy, &current));
    }

    /// A refusal names only the parts that caused it, so an owner can tell another account from
    /// a moved home. The 1.0.12 upgrade refused sessions saved under another ChatGPT account.
    #[test]
    fn origin_refusal_names_only_what_changed() {
        let legacy = json!({"home":"/home","native_home":"/home/.codex","native_home_id":[1,2],
        "config":[1,3,"preferences"],"cwd_config":null,"system_policy":"absent-v1",
        "project":[["/projects/work",1,5,null],["/projects",1,6,null]],
        "account":{"kind":"native","account":"before"}});
        let mut current = legacy.clone();
        current["routing"] = json!(DEFAULT_ROUTING);
        current["config"] = json!([1, 8, "rewritten"]);
        current["account"] = json!({"kind":"native","account":"after"});
        // The account is the caller's to judge: a relogin proof may accept it.
        assert!(origin_changes(&legacy, &current, false).is_empty());
        current["native_home_id"] = json!([1, 99]);
        current["project"][1][3] = json!([1, 7, "appeared"]);
        current["routing"] = json!("proxy");
        assert_eq!(
            origin_changes(&legacy, &current, false),
            ["routing", "native_home_id", "project"]
        );

        let mut moved = legacy.clone();
        moved["project"][0] = json!(["/projects/new", 1, 9, null]);
        assert!(origin_changes(&legacy, &moved, true).is_empty());
        moved["project"][1][3] = json!([1, 7, "appeared"]);
        assert_eq!(origin_changes(&legacy, &moved, true), ["project"]);

        assert_eq!(
            origin_refusal(&["token", "account"]).to_string(),
            "Codex native origin or authority changed (token, account)"
        );
    }

    /// Another ChatGPT login is the owner's own (beads swarm-nlwn, swarm-l9b3); an API key must
    /// stay the same, and moving between ChatGPT and API-key billing is a credential change.
    #[test]
    fn only_a_changed_api_key_or_billing_kind_refuses_the_account() {
        let chatgpt = |id: &str| json!({"account":{"kind":"native","account":id}});
        let key = |kind: &str, hash: &str| json!({"account":{"kind":kind,"key_hash":hash}});
        assert!(!account_refused(&chatgpt("a"), &chatgpt("a")));
        assert!(!account_refused(&chatgpt("a"), &chatgpt("b")));
        assert!(!account_refused(&key("api-key", "k"), &key("api-key", "k")));
        for (old, current) in [
            (key("native-api-key", "k"), key("native-api-key", "other")),
            (key("api-key", "k"), key("api-key", "other")),
            (chatgpt("a"), key("native-api-key", "k")),
            (key("native-api-key", "k"), chatgpt("a")),
        ] {
            assert!(account_refused(&old, &current), "{old} -> {current}");
        }
    }

    #[test]
    fn profile_routing_digest_names_only_credential_routing() -> io::Result<()> {
        let root = crate::test_temp::root()
            .canonicalize()?
            .join(format!("codex-routing-{}", runtime::random_id()?));
        runtime::private_dir(&root.join(".codex"))?;
        let file = root.join(".codex/config.toml");
        let digest = |text: &str| -> io::Result<Value> {
            let mut routing = Vec::new();
            fs::write(&file, text)?;
            config(&file, &mut routing)?;
            Ok(routing_digest(&routing))
        };
        let plain = digest("model = \"gpt-5\"\n")?;
        let proxy =
            digest("model_provider = \"p\"\n[model_providers.p]\nbase_url = \"https://a\"\n")?;
        let moved =
            digest("model_provider = \"p\"\n[model_providers.p]\nbase_url = \"https://b\"\n")?;
        let malformed = digest("model = \n")?;
        let edited = digest("model = \n# edited\n")?;
        fs::remove_dir_all(root)?;
        assert_eq!(plain, json!(DEFAULT_ROUTING));
        assert_ne!(proxy, plain);
        assert_ne!(proxy, moved);
        assert_ne!(malformed, plain);
        assert_ne!(malformed, edited);
        Ok(())
    }

    #[test]
    fn a_codex_file_in_an_ancestor_holds_no_config() -> io::Result<()> {
        let root = crate::test_temp::root()
            .canonicalize()?
            .join(format!("codex-file-{}", runtime::random_id()?));
        runtime::private_dir(&root)?;
        File::create(root.join(".codex"))?;
        let found = config(&root.join(".codex/config.toml"), &mut Vec::new());
        fs::remove_dir_all(root)?;
        assert_eq!(found?, Value::Null);
        Ok(())
    }

    #[test]
    fn go_rollout_requires_a_literal_checkout_and_the_pinned_native_source() -> io::Result<()> {
        let home = crate::test_temp::root()
            .canonicalize()?
            .join(format!("go-codex-proof-{}", runtime::random_id()?));
        let cwd = home.join("work");
        let alias = home.join("alias");
        let day = home.join("sessions/2026/11/26");
        runtime::private_dir(&day)?;
        runtime::private_dir(&cwd)?;
        std::os::unix::fs::symlink(&cwd, &alias)?;
        let id = "01a21552-fdc6-7e60-94f0-3311a05424eb";
        let file = day.join(format!("rollout-2026-11-26T00-48-10-{id}.jsonl"));
        for (recorded, source, version, admitted) in [
            (&cwd, "vscode", "0.172.0", true),
            (&alias, "vscode", "0.172.0", false),
            (&cwd, "cli", "0.172.0", false),
            (&cwd, "vscode", "0.171.0", false),
        ] {
            runtime::write_json(
                &file,
                &json!({"type":"session_meta",
                    "payload":{"cwd":recorded,"id":id,"source":source,"cli_version":version}
                }),
            )?;
            assert_eq!(go_rollout(&home, &cwd, id, "0.172.0").is_ok(), admitted);
        }
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn external_discovery_requires_a_selected_app_server_id() -> io::Result<()> {
        let home = crate::test_temp::root()
            .canonicalize()?
            .join(format!("codex-app-server-{}", runtime::random_id()?));
        let cwd = home.join("work");
        let sessions = home.join("sessions");
        runtime::private_dir(&cwd)?;
        runtime::private_dir(&sessions)?;
        let id = "01a21552-fdc6-7e60-94f0-3311a05424eb";
        let file = sessions.join(format!("rollout-2026-11-26T00-48-10-{id}.jsonl"));
        for source in ["vscode", "cli"] {
            runtime::write_json(
                &file,
                &json!({"type":"session_meta",
                    "payload":{"cwd":cwd,"id":id,"source":source,"cli_version":"0.172.0"}
                }),
            )?;
            assert!(discover_external(&home, false, "", true).is_err());
            let app_server = discover_external(&home, false, id, true)?;
            let default = discover_external(&home, false, id, false)?;
            if source == "vscode" {
                assert!(default.is_empty());
                assert_eq!(app_server.len(), 1);
                assert_eq!(app_server[0]["source"], "vscode");
            } else {
                assert!(app_server.is_empty());
                assert_eq!(default.len(), 1);
                assert!(default[0]["source"].is_null());
            }
        }
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn legacy_helper_marker_needs_two_matching_anchors_and_a_known_primary_change_refuses() {
        let root = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&root).unwrap();
        let token = "fixture";
        let thread = "01a21552-fdc6-7e60-94f0-3311a05424eb";
        let file = json!({"path":"/rollout","identity":[1,2],"header":"original"});
        let known = json!({"thread":thread,"external_rollout":file});
        let observation = root.join("observation.json");
        let marker = root.join("codex-thread-changed.json");
        let read = || resume_thread(&root, token, &known, &Value::Null, None);
        assert_eq!(read().unwrap(), (thread.into(), Value::Null));
        assert!(resume_thread(&root, token, &Value::Null, &Value::Null, None).is_err());
        runtime::write_json(&marker, &json!({"token":token})).unwrap();
        assert!(read().is_err());
        let mut record = json!({"token":token,"conversation_id":thread,"rollout":file});
        runtime::write_json(&observation, &record).unwrap();
        assert_eq!(read().unwrap(), (thread.into(), file));
        assert!(resume_thread(&root, token, &Value::Null, &Value::Null, None).is_err());
        for bad in [
            json!({"token":"other"}),
            json!({"token":token,"primary_changed":true}),
        ] {
            runtime::write_json(&marker, &bad).unwrap();
            assert!(read().is_err());
        }
        runtime::write_json(&marker, &json!({"token":token})).unwrap();
        record["rollout"]["identity"] = json!([1, 3]);
        runtime::write_json(&observation, &record).unwrap();
        assert!(read().is_err());
        fs::remove_file(marker).unwrap();
        record["conversation_id"] = json!("01a21552-fdc6-7e60-94f0-3311a05424ec");
        runtime::write_json(&observation, &record).unwrap();
        assert!(read().is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn switching_threads_requires_a_current_choice_of_a_recorded_rollout() -> io::Result<()> {
        use crate::ipc::resume::Choice;
        let dir = crate::test_temp::root().join(runtime::random_id()?);
        runtime::private_dir(&dir)?;
        let first = "01a21552-fdc6-7e60-94f0-3311a05424eb";
        let second = "01a21552-fdc6-7e60-94f0-3311a05424ec";
        let third = "01a21552-fdc6-7e60-94f0-3311a05424ed";
        let path = dir.join("observation.json");
        let home = dir.canonicalize()?;
        let folder = home.join("sessions/2026/11/26");
        runtime::private_dir(&folder)?;
        let profile = json!({"native_home":home});
        let anchor = |id: &str| -> io::Result<Value> {
            runtime::write_json(
                &folder.join(format!("rollout-2026-11-26T00-48-10-{id}.jsonl")),
                &json!({"type":"session_meta","payload":{"cwd":home,"id":id,"source":"vscode","thread_source":"user"}}),
            )?;
            viewer_rollout(&home, &home, id)
        };
        let mut observed = json!({"token":"owned","conversation_id":first,"primary_changed":true,
            "rollout":anchor(first)?,"opened":{second:anchor(second)?,third:anchor(third)?}});
        runtime::write_json(&path, &observed)?;
        let read = |options: &Value| {
            resume_thread(
                &dir,
                "owned",
                &Value::Null,
                options,
                Some((&home, &profile)),
            )
        };
        let mut opts = json!({"resume_from":"ep/a"});
        let error = read(&opts).unwrap_err();
        let choice = error.get_ref().unwrap().downcast_ref::<Choice>().unwrap();
        assert_eq!(choice.threads, [first, second, third]);
        let refusal = resume_thread(&dir, "owned", &Value::Null, &opts, None).unwrap_err();
        assert!(refusal.to_string().contains("reattach"));
        opts["resume_choice"] = json!(choice.answer(third));
        assert_eq!(
            read(&opts)?,
            (third.to_owned(), observed["opened"][third].clone())
        );
        opts["resume_from"] = json!("ep/b");
        assert!(read(&opts).is_err());
        opts["resume_from"] = json!("ep/a");
        assert_eq!(choice.directory, home.to_string_lossy());
        assert_eq!(choice.modified_unix.len(), 3);
        let path_to_third = field(&observed["opened"][third], "path");
        use std::io::Write;
        writeln!(
            fs::OpenOptions::new().append(true).open(path_to_third)?,
            "{{}}"
        )?;
        assert!(
            read(&opts)
                .unwrap_err()
                .to_string()
                .contains("selection changed")
        );
        fs::rename(
            Path::new(field(&observed["opened"][third], "path")),
            dir.join("moved"),
        )?;
        assert!(read(&opts).is_err());
        let error = read(&json!({"resume_from":"ep/a"})).unwrap_err();
        assert_eq!(
            error
                .get_ref()
                .unwrap()
                .downcast_ref::<Choice>()
                .unwrap()
                .threads,
            [first, second]
        );
        observed["opened"][third]["header"] = json!("replacement");
        runtime::write_json(&path, &observed)?;
        assert!(read(&opts).is_err());
        runtime::write_json(
            &dir.join("codex-thread-changed.json"),
            &json!({"token":"other","primary_changed":true}),
        )?;
        assert!(
            read(&Value::Null)
                .unwrap_err()
                .get_ref()
                .unwrap()
                .downcast_ref::<Choice>()
                .is_none()
        );
        fs::remove_dir_all(dir)
    }

    #[test]
    fn rollout_checks_exact_cwd_id_and_file_identity() {
        let root = crate::test_temp::root()
            .canonicalize()
            .unwrap()
            .join(format!("codex-proof-{}", runtime::random_id().unwrap()));
        let home = root.join("home/.codex");
        let cwd = root.join("work");
        let folder = home.join("sessions/2026/11/26");
        runtime::private_dir(&folder).unwrap();
        runtime::private_dir(&cwd).unwrap();
        let id = "01a21552-fdc6-7e60-94f0-3311a05424eb";
        let file = folder.join(format!("rollout-2026-11-26T00-48-10-{id}.jsonl"));
        runtime::write_json(
            &file,
            &json!({"type":"session_meta","payload":{"cwd":cwd,"id":id}}),
        )
        .unwrap();
        assert_eq!(
            rollout(&home, &cwd, id).unwrap()["path"],
            file.to_str().unwrap()
        );
        assert!(rollout(&home, &root, id).is_err());
        assert!(viewer_rollout(&home, &cwd, id).is_err());
        let mut row = json!({"type":"session_meta","payload":{"cwd":cwd,"id":id,
            "thread_source":"user","source":"vscode","parent_thread_id":"parent"}});
        runtime::write_json(&file, &row).unwrap();
        assert!(viewer_rollout(&home, &cwd, id).is_err());
        row["payload"]["parent_thread_id"] = Value::Null;
        runtime::write_json(&file, &row).unwrap();
        assert!(viewer_rollout(&home, &cwd, id).unwrap().is_object());
        row["payload"]
            .as_object_mut()
            .unwrap()
            .remove("thread_source");
        runtime::write_json(&file, &row).unwrap();
        assert!(viewer_rollout(&home, &cwd, id).unwrap().is_object());
        assert!(viewer_rollout(&home, &root, id).unwrap().is_null());
        row["payload"]["thread_source"] = json!("user");
        runtime::write_json(&file, &row).unwrap();
        let anchor = rollout(&home, &cwd, id).unwrap();
        for key in ["rollout", "external_rollout"] {
            let reservation = json!({"thread":id, key:anchor});
            assert_eq!(
                retained_rollout(&home, &cwd, id, &reservation).unwrap(),
                anchor
            );
        }
        let held = file.with_extension("original");
        fs::rename(&file, &held).unwrap();
        fs::copy(&held, &file).unwrap();
        for key in ["rollout", "external_rollout"] {
            let reservation = json!({"thread":id, key:anchor});
            assert!(
                retained_rollout(&home, &cwd, id, &reservation)
                    .unwrap_err()
                    .to_string()
                    .contains("replaced")
            );
        }
        fs::remove_file(&file).unwrap();
        fs::rename(&held, &file).unwrap();
        let selected = root.join("selected");
        fs::rename(&cwd, &selected).unwrap();
        assert!(rollout(&home, &selected, id).is_err());
        let relocated = json!({"thread":id,"rollout":anchor,"source_cwd":cwd});
        assert_eq!(
            retained_rollout(&home, &selected, id, &relocated).unwrap(),
            anchor
        );
        fs::rename(&file, &held).unwrap();
        fs::copy(&held, &file).unwrap();
        assert!(retained_rollout(&home, &selected, id, &relocated).is_err());
        fs::remove_file(&file).unwrap();
        fs::rename(&held, &file).unwrap();
        fs::rename(&selected, &cwd).unwrap();
        let duplicate = folder.join(format!("rollout-2026-11-26T01-48-10-{id}.jsonl"));
        fs::copy(&file, &duplicate).unwrap();
        assert!(rollout(&home, &cwd, id).is_err());
        fs::remove_file(duplicate).unwrap();
        let next = folder.with_file_name("27");
        fs::create_dir(&next).unwrap();
        let after_midnight = next.join(format!("rollout-2026-11-27T00-00-01-{id}.jsonl"));
        fs::rename(&file, &after_midnight).unwrap();
        assert_eq!(
            rollout(&home, &cwd, id).unwrap()["path"],
            after_midnight.to_str().unwrap()
        );
        fs::copy(&after_midnight, &file).unwrap();
        assert!(
            rollout(&home, &cwd, id)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        fs::remove_file(&file).unwrap();
        fs::rename(&after_midnight, &file).unwrap();
        let saved = file.with_extension("saved");
        fs::rename(&file, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &file).unwrap();
        assert!(rollout(&home, &cwd, id).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod worker_turn_tests {
    use super::*;

    const FIRST: &str = "019c0000-0000-7000-8000-000000000001";
    const SECOND: &str = "019c0000-0000-7000-8000-000000000002";
    const THREAD: &str = "019c0000-0000-7000-8000-000000000003";

    fn scan_worker(
        events: &[Value],
        target: Option<(&str, &str)>,
        only_opening: bool,
    ) -> io::Result<Option<Value>> {
        let home = Path::new("/worker");
        let mut lines = format!(
            "{}\n",
            json!({"type":"session_meta","payload":{"id":THREAD,"cwd":home}})
        );
        for event in events {
            lines.push_str(&format!(
                "{}\n",
                json!({"type":"event_msg","payload":event})
            ));
        }
        scan_worker_turn(
            &mut lines.as_bytes(),
            THREAD,
            home,
            &codex_receipt::hash("Approved prompt"),
            target,
            4096,
            only_opening,
        )
    }

    fn scan(events: &[Value], target: Option<(&str, &str)>) -> io::Result<Option<Value>> {
        scan_worker(events, target, false)
    }

    #[test]
    fn worker_evidence_only_reads_exact_opening_or_admitted_turn() -> io::Result<()> {
        let first = [
            json!({"type":"task_started","turn_id":FIRST}),
            json!({"type":"user_message","message":"Approved prompt"}),
            json!({"type":"task_complete","turn_id":FIRST,"last_agent_message":"Approved result"}),
        ];
        let second = [
            json!({"type":"task_started","turn_id":SECOND}),
            json!({"type":"item_completed","turn_id":SECOND,"item":{"id":"candidate","type":"UserMessage",
                    "client_id":"verified","content":[{"type":"text","text":"Approved prompt"}]}}),
            json!({"type":"task_complete","turn_id":SECOND,"last_agent_message":"Private result"}),
        ];
        let both = [first.clone(), second].concat();
        assert_eq!(scan(&both, None)?.unwrap()["text"], "Approved result");
        assert!(scan_worker(&both, None, true)?.is_none());
        assert_eq!(
            scan_worker(&first, None, true)?.unwrap()["text"],
            "Approved result"
        );
        assert!(scan(&both, Some((SECOND, "wrong")))?.is_none());
        assert_eq!(
            scan(&both, Some((SECOND, "verified")))?.unwrap()["turn_id"],
            SECOND
        );
        assert!(scan(&first[..2], None)?.is_none());
        let mut steered = first.to_vec();
        steered.insert(
            2,
            json!({"type":"user_message","message":"Unrelated steering"}),
        );
        assert!(scan(&steered, None)?.is_none());
        let mut unrelated = both;
        unrelated[1]["message"] = json!("A different first prompt");
        assert!(scan(&unrelated, None)?.is_none());
        Ok(())
    }
}
