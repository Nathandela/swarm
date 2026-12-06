use super::{Entry, claude, field, launch_evidence, local_id, timestamp};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io, path::Path};

#[derive(Default)]
pub(super) struct Projection {
    pub(super) superseded_by: Option<String>,
    pub(super) supersedes: Vec<String>,
}

fn invalid(id: &str) -> io::Error {
    io::Error::other(format!("Go session {id}: unqualified Go resume lineage"))
}

fn export_parent(reference: &str) -> Option<&str> {
    let (endpoint, id) = reference.split_once('/')?;
    let digest = endpoint.strip_prefix("ep-")?;
    (digest.len() == 8 && digest.bytes().all(|b| b.is_ascii_hexdigit()) && local_id(id))
        .then_some(id)
}

fn ordinary_agy_resume(meta: &Value, evidence: &Value) -> bool {
    let options = &meta["launch_options"];
    let mut expected = vec![evidence["cli_identity"]["path"].clone()];
    for (key, flag) in [("model", "--model"), ("mode", "--mode")] {
        let value = field(options, key);
        if !value.is_empty() && (key == "mode" || !value.starts_with('-')) {
            expected.extend([json!(flag), json!(value)]);
        }
    }
    if options["dangerously-skip-permissions"] == "true" {
        expected.push(json!("--dangerously-skip-permissions"));
    }
    expected.extend([json!("--conversation"), meta["conversation_id"].clone()]);
    evidence["argv"] == json!(expected)
}

pub(super) fn project(
    root: &Path,
    rows: &mut BTreeMap<String, Entry>,
    uncertain: bool,
) -> io::Result<()> {
    let mut parents = BTreeMap::new();
    for (id, entry) in rows.iter() {
        let meta = &entry.meta;
        let parent = field(meta, "resumed_from");
        if parent.is_empty() || super::retained::kind(meta).is_some() {
            continue;
        }
        let Some(source) = rows.get(parent).filter(|_| parent != id) else {
            return Err(invalid(id));
        };
        if uncertain
            || !matches!(field(meta, "agent_type"), "agy" | "claude")
            || entry.origin.is_some()
            || !crate::providers::codex_receipt::canonical_thread(field(meta, "conversation_id"))
        {
            return Err(invalid(id));
        }
        let evidence = launch_evidence(&entry.dir, meta)?;
        let launch_root = Path::new(field(&evidence, "session_dir"))
            .parent()
            .ok_or_else(|| invalid(id))?;
        let reference = field(&meta["launch_options"], "resume_from");
        if reference != parent
            && reference != format!("{}/{parent}", crate::supervisor::endpoint(launch_root))
            || !match field(meta, "agent_type") {
                "agy" => ordinary_agy_resume(meta, &evidence),
                "claude" => {
                    super::executable_binding(meta, &evidence, "claude")
                        && meta["shim_wire_version"] == 2
                        && claude::ordinary_argv(meta, &evidence, true)
                }
                _ => false,
            }
        {
            return Err(invalid(id));
        }
        parents.insert(id.clone(), parent.to_owned());
        if source.origin.is_some() {
            super::absent_sidefiles(
                &source.dir,
                &[
                    c"shim.sock",
                    c"hooks.sock",
                    c"hook.sock",
                    c"codex.sock",
                    c"backend.json",
                    c"shim-launch.json",
                    c"exit.json",
                    c"native-process.json",
                    c"native-writers-stopped.json",
                ],
            )?;
        }
        // Go's exported row omits resumed_from. The retained, verified Rust
        // source can bridge that row back to the attempt Rust actually resumed.
        if let Some(origin) = &source.origin
            && let Some(reference) = &origin.claude_predecessor
        {
            let before_export = export_parent(reference).ok_or_else(|| invalid(parent))?;
            if rows
                .get(before_export)
                .is_some_and(|entry| entry.origin.is_some())
            {
                return Err(invalid(parent));
            }
            super::export::verify_claude_predecessor(root, &source.meta, reference)
                .map_err(|_| invalid(parent))?;
            parents.insert(parent.to_owned(), before_export.to_owned());
        }
    }
    if parents.is_empty() {
        return Ok(());
    }

    let mut successors = BTreeMap::new();
    for (child, parent) in &parents {
        let older = &rows.get(parent).ok_or_else(|| invalid(child))?.meta;
        let newer = &rows[child].meta;
        if ["agent_type", "conversation_id", "cwd"]
            .iter()
            .any(|key| older[*key] != newer[*key])
            || timestamp(&older["created_at"]) >= timestamp(&newer["created_at"])
            || timestamp(&older["last_activity"]) > timestamp(&newer["created_at"])
            || successors.insert(parent.clone(), child.clone()).is_some()
        {
            return Err(invalid(child));
        }
    }

    let mut counts = BTreeMap::new();
    for entry in rows.values() {
        *counts.entry(native_identity(&entry.meta)).or_insert(0) += 1;
    }
    let mut chains = Vec::new();
    for root in successors.keys().filter(|id| !parents.contains_key(*id)) {
        let mut previous = Vec::new();
        let mut current = root;
        while let Some(next) = successors.get(current) {
            previous.push(current.clone());
            current = next;
        }
        if counts[&native_identity(&rows[current].meta)] != previous.len() + 1 {
            return Err(invalid(current));
        }
        chains.push((current.clone(), previous));
    }
    for (current, mut previous) in chains {
        for id in &previous {
            rows.get_mut(id)
                .expect("validated predecessor")
                .projection
                .superseded_by = Some(current.clone());
        }
        previous.sort_unstable();
        rows.get_mut(&current)
            .expect("validated successor")
            .projection
            .supersedes = previous;
    }
    Ok(())
}

fn native_identity(meta: &Value) -> (&str, &str) {
    (field(meta, "agent_type"), field(meta, "conversation_id"))
}
