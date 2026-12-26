//! Check both the upgrade preview and the final reservation against the same stop.
use super::*;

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
