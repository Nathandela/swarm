//! agy reports its current title on every status tick. A first sample is
//! evidence of the existing title, not a rename after launch or resume.
use super::{OffsetDateTime, Rfc3339, Session, field, runtime, sanitize_name};
use serde_json::{Value, json};
use std::{io, path::Path};

pub(super) fn placeholder(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "read handoff instructions"
            | "read and follow handoff instructions"
            | "read and follow instructions"
            | "resuming previous conversation"
            | "new conversation"
            | "untitled"
    )
}

pub(super) fn meaningful(name: &str, cwd: &Path) -> bool {
    let name = name.trim();
    let dir = cwd.file_name().and_then(|s| s.to_str()).unwrap_or("root");
    !matches!(name, "" | "agy")
        && !placeholder(name)
        && name != sanitize_name(&format!("agy-{dir}"))
}

// None means no disk write. Some(false) commits just the provider baseline,
// so duplicates (including after a daemon restart) cannot undo a board edit.
fn reconcile(meta: &mut Value, title: &Value) -> Option<bool> {
    let name = sanitize_name(field(title, "name").trim());
    let observed = title["observed_ns"].as_u64()?;
    let previous = &meta["agy_title"];
    if name.is_empty()
        || previous["observed_ns"].as_u64().unwrap_or(0) >= observed
        || previous["name"] == name && previous["observed_ns"] != 0
    {
        return None;
    }
    let current = field(meta, "name");
    let set_at = OffsetDateTime::parse(field(meta, "name_set_at"), &Rfc3339)
        .map(|t| t.unix_timestamp_nanos())
        .unwrap_or_default();
    let named = meaningful(current, Path::new(field(meta, "cwd")))
        || (set_at != 0 && !current.is_empty() && !placeholder(current));
    let changed = current != name
        && title["rename_ack"] != true
        && i128::from(observed) > set_at
        && !(named && (previous.is_null() || placeholder(&name)));
    if changed {
        let time = OffsetDateTime::from_unix_timestamp_nanos(i128::from(observed)).ok()?;
        meta["name_set_at"] = json!(time.format(&Rfc3339).ok()?);
        meta["name"] = json!(name);
    }
    meta["agy_title"] = json!({"name":name, "observed_ns":observed});
    Some(changed)
}

impl Session {
    pub(super) fn observe_agy_title(&self, title: &Value) -> io::Result<bool> {
        if !title.is_object() {
            return Ok(false);
        }
        let mut labels = self.labels.lock().unwrap();
        let path = self.dir.join("session.json");
        let mut meta = runtime::read_json(&path)?;
        if meta["token"] != self.token || meta["id"] != self.id {
            return Err(io::Error::other("session reservation identity changed"));
        }
        let Some(changed) = reconcile(&mut meta, title) else {
            return Ok(false);
        };
        runtime::write_json(&path, &meta)?;
        if changed {
            labels.name = field(&meta, "name").into();
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = "🟠 Orchid next generation";
    const HANDOFF: &str = "Read Handoff Instructions";

    fn sample(name: &str, ns: u64) -> Value {
        json!({"name":name, "observed_ns":ns})
    }

    #[test]
    fn first_sample_replays_and_placeholders_do_not_undo_a_name() {
        let mut meta = json!({"name": LABEL, "cwd":"/work/orchid"});
        assert_eq!(reconcile(&mut meta, &sample(HANDOFF, 1)), Some(false));
        assert_eq!(reconcile(&mut meta, &sample(HANDOFF, 2)), None);
        assert_eq!(reconcile(&mut meta, &sample("Untitled", 3)), Some(false));
        assert_eq!(reconcile(&mut meta, &sample("Earlier title", 2)), None);
        assert_eq!(meta["name"], LABEL);
        assert_eq!(
            reconcile(&mut meta, &sample("Native rename", 4)),
            Some(true)
        );
        assert_eq!(meta["name"], "Native rename");
        assert_eq!(reconcile(&mut meta, &sample(HANDOFF, 5)), Some(false));
        assert_eq!(meta["name"], "Native rename");
    }

    #[test]
    fn confirmed_resume_accepts_a_native_edit_while_stopped() {
        let mut meta = json!({"name":LABEL, "agy_title":sample(LABEL, 0)});
        let mut unchanged = meta.clone();
        assert_eq!(reconcile(&mut unchanged, &sample(LABEL, 1)), Some(false));
        assert_eq!(unchanged["agy_title"], sample(LABEL, 1));
        assert_eq!(
            reconcile(&mut meta, &sample("Edited offline", 1)),
            Some(true)
        );
        assert_eq!(meta["name"], "Edited offline");
    }

    #[test]
    fn native_name_repairs_placeholder_and_default_rows() {
        for name in ["", "agy", "agy-orchid", HANDOFF] {
            let mut meta = json!({"name":name, "cwd":"/work/orchid"});
            assert_eq!(reconcile(&mut meta, &sample(LABEL, 1)), Some(true));
            assert_eq!(meta["name"], LABEL);
        }
    }

    #[test]
    fn acknowledgement_of_an_earlier_edit_only_advances_the_baseline() {
        let mut meta = json!({"name":LABEL, "agy_title":sample(HANDOFF, 1)});
        let mut echo = sample("Older edit", 2);
        echo["rename_ack"] = json!(true);
        assert_eq!(reconcile(&mut meta, &echo), Some(false));
        assert_eq!(meta["name"], LABEL);
        assert_eq!(meta["agy_title"]["name"], "Older edit");
        assert_eq!(reconcile(&mut meta, &sample("Native edit", 3)), Some(true));
    }

    #[test]
    fn delayed_sample_cannot_undo_a_newer_board_edit() {
        let mut meta = json!({"name":LABEL, "name_set_at":"1970-01-01T00:00:00.000000010Z",
                              "agy_title":sample(HANDOFF, 1)});
        assert_eq!(reconcile(&mut meta, &sample("Queued", 9)), Some(false));
        assert_eq!(reconcile(&mut meta, &sample("Queued", 11)), None);
        assert_eq!(meta["name"], LABEL);
        assert_eq!(
            reconcile(&mut meta, &sample("Renamed in agy", 12)),
            Some(true)
        );
        assert_eq!(meta["name"], "Renamed in agy");
    }
}
