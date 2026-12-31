//! Check both the upgrade preview and the final reservation against the same stop.
use super::*;

/// Check a named route before recording a carry and again just before
/// signalling its worker. A credential may have changed during the idle wait.
pub(crate) fn check_profile(dir: &Path, meta: &Value, name: &str, cwd: &Path) -> io::Result<()> {
    let saved = &meta["lineage"]["launch_profile"];
    let info = &meta["claude_profile"];
    if name.is_empty() || saved["name"] != name || info["origin"]["kind"] != "launch-profile" {
        return Err(io::Error::other(
            "unverified Claude launch profile for upgrade",
        ));
    }
    let supplied = &meta["maintenance_env"];
    let env = runtime::launch_env(supplied);
    crate::launch_profiles::verify(&env, saved)?;
    let current = providers::claude::launch_profile(&env, supplied, &info["options"], Some(saved))?;
    let home = Path::new(field(info, "home"));
    let authority = runtime::read_json(&dir.join("claude-authority.json"))?;
    if !providers::claude::same_resume_profile(info, &current)
        || authority["token"] != meta["token"]
        || authority["home"] != info["home"]
        || authority["cwd"] != json!(cwd)
        || authority["authority"] != providers::claude::settings_authority(home, cwd, true)?
    {
        return Err(io::Error::other(
            "Claude profile or project changed before upgrade",
        ));
    }
    Ok(())
}

pub(crate) fn hold(
    dir: &Path,
    id: &str,
    original_stop: Option<&str>,
    row: &Value,
) -> io::Result<Option<String>> {
    if let Some(successor) = row["superseded_by"].as_str().filter(|s| !s.is_empty()) {
        return Ok(Some(format!("continued as {successor}")));
    }
    if row["roster_hidden"] == true {
        return Ok(Some("inspect the original session".into()));
    }
    let meta = runtime::read_json(&dir.join("session.json"))?;
    let token = field(&meta, "token");
    if meta["id"] != id.rsplit('/').next().unwrap() || token.is_empty() {
        return Err(io::Error::other("unproven carry source"));
    }
    for name in [
        "stop-pending.json",
        "maintenance-stop.json",
        "recovery-dismissed.json",
    ] {
        if dir.join(name).try_exists()? {
            return Ok(Some("stopped after the carry".into()));
        }
    }
    let intent = optional(&dir.join("stop-intent.json"))?;
    if !intent.is_null() {
        if intent["token"] != token
            || intent["reason"] != "upgrade"
            || intent["schema"] != 1
            || !original_stop.is_some_and(|stop| runtime::valid_id(stop) && intent["carry"] == stop)
        {
            return Ok(Some("stopped after the carry".into()));
        }
    } else if original_stop.is_some() && ordinary_viewer(&meta) {
        return Ok(Some(format!(
            "no verified upgrade stop, inspect with swarm restore --session {id}"
        )));
    }
    let owner = runtime::read_json(&dir.join("owner.json"))?;
    if owner["token"] != token {
        return Err(io::Error::other("unproven carry owner"));
    }
    let interrupted = || {
        Some(format!(
            "interrupted, review with swarm restore --session {id}"
        ))
    };
    if previous_boot(&owner) {
        return Ok(interrupted());
    }
    match exit_report(dir, token) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(exit) if exit["shim_shutdown"] == true => Ok(interrupted()),
        Ok(_) if original_stop.is_some() => Ok(None),
        Ok(_) => Ok(Some("ended after the carry".into())),
        Err(error) => Err(error),
    }
}
