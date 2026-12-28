use super::*;
use crate::providers::codex_continuity;
use std::{collections::BTreeMap, sync::Arc};

type Sessions = BTreeMap<String, Arc<Session>>;

pub(crate) fn resume_source(data: &Value) -> Option<&str> {
    [
        "agy_launch",
        "opencode_resume",
        "claude_resume",
        "codex_resume",
    ]
    .into_iter()
    .find_map(|key| data[key]["resumed_from"].as_str())
    .or_else(|| data["lineage"]["classic_hermes_resume"]["source"].as_str())
    .or_else(|| data["lineage"]["hermes_native_resume"]["source"].as_str())
    .filter(|source| !source.is_empty())
}

fn viewers(sessions: &Sessions) -> Vec<&Session> {
    let mut rows: Vec<_> = sessions
        .values()
        .map(Arc::as_ref)
        .filter(|row| {
            row.agent == "codex"
                && row.owner_interactive
                && row.mailbox.is_null()
                && row.schedule.is_none()
        })
        .collect();
    rows.sort_by(|a, b| b.created.cmp(&a.created));
    rows
}

// Look backwards from the import. Most conversations only need one receipt read.
fn prior_viewer<'a>(older: &[&'a Session], resume: &Value) -> Option<&'a Session> {
    let proof = resume.get("external_rollout").unwrap_or(&resume["rollout"]);
    let thread = field(resume, "thread");
    if !codex_receipt::canonical_thread(thread) || !proof["header"].is_string() {
        return None;
    }
    older.iter().copied().find(|row| {
        row.reserved_conversation
            .as_deref()
            .is_none_or(|id| id == thread)
            && codex_continuity::verify_observed_rollout(&row.dir, &row.token, thread, proof)
                .is_ok_and(|matched| matched)
            && row.retired_viewer()
    })
}

impl Prepared {
    pub(in crate::supervisor) fn link_reattachment(&mut self, endpoint: &str, sessions: &Sessions) {
        let Some(prior) = prior_viewer(&viewers(sessions), &self.codex_resume) else {
            return;
        };
        if self.codex_resume["selected"] == true {
            let id = format!("{endpoint}/{}", prior.id);
            if self.codex_resume["resumed_from"] != id {
                self.lineage["also_resumed_from"] = json!(id);
            }
            return;
        }
        self.codex_resume["resumed_from"] = json!(format!("{endpoint}/{}", prior.id));
        let labels = prior.labels.lock().unwrap();
        if self.label.is_empty()
            || self.label == format!("codex {}", &field(&self.codex_resume, "thread")[..8])
        {
            self.label.clone_from(&labels.name);
        }
        if self.tag.is_empty() {
            self.tag.clone_from(&labels.tag);
        }
    }
}

impl Session {
    fn retired_viewer(&self) -> bool {
        let phase = self.state.lock().unwrap().0;
        match phase {
            Phase::Exited => true,
            Phase::Lost => writer_released(&self.dir, &self.token).unwrap_or(false),
            Phase::Starting | Phase::Running => false,
        }
    }
}

// Resolve historical imports before the newly loaded sessions are shared by the daemon.
// This never rewrites provider metadata, the checkout, or a previous session.
pub(in crate::supervisor) fn link_imports(sessions: &mut Sessions) {
    let ordered = viewers(sessions);
    let links: Vec<_> = ordered
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            if row.resumed_from.is_some() {
                return None;
            }
            let thread = row.reserved_conversation.as_deref()?;
            let meta = runtime::read_json(&row.dir.join("session.json")).ok()?;
            let resume = &meta["codex_resume"];
            if meta["token"] != row.token
                || !resume["external_rollout"].is_object()
                || !codex_continuity::verify_observed_rollout(
                    &row.dir,
                    &row.token,
                    thread,
                    &resume["external_rollout"],
                )
                .ok()?
            {
                return None;
            }
            let prior = prior_viewer(&ordered[index + 1..], resume)?;
            if prior.created >= row.created {
                return None;
            }
            Some((row.id.clone(), prior.id.clone()))
        })
        .collect();
    for (id, prior) in links {
        if let Some(row) = sessions.get_mut(&id).and_then(Arc::get_mut) {
            row.resumed_from = Some(prior);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD: &str = "01a21552-fdc6-7e60-94f0-3311a05424eb";

    fn add(sessions: &mut Sessions, phase: Phase, resume: Value, file: &Value) -> String {
        let id = runtime::random_id().unwrap();
        let token = runtime::random_id().unwrap();
        let dir = crate::test_temp::root().join(&id);
        runtime::private_dir(&dir).unwrap();
        runtime::write_json(
            &dir.join("session.json"),
            &json!({
                "id":id, "schema":1, "token":token, "name":"same", "cwd":"/fixture",
                "created_at":format!("2026-01-01T00:00:0{}Z",sessions.len()),
                "provider":{"name":"codex","mode":"managed"}, "codex_resume":resume
            }),
        )
        .unwrap();
        runtime::write_json(
            &dir.join("owner.json"),
            &json!({
                "token":token,"pid":i32::MAX,"birth":1,"worker_pid":i32::MAX,"worker_birth":1
            }),
        )
        .unwrap();
        runtime::write_json(
            &dir.join("observation.json"),
            &json!({
                "token":token, "conversation_id":THREAD,"rollout":file
            }),
        )
        .unwrap();
        let session = Arc::new(Session::load(dir).unwrap());
        session.transition(phase);
        sessions.insert(id.clone(), session);
        id
    }

    #[test]
    fn restart_links_old_imports_by_exact_history_and_keeps_other_viewers() {
        let mut sessions = Sessions::new();
        let file = json!({"path":"/rollout","header":"original","identity":[1,2]});
        let import = json!({"thread":THREAD,"external_rollout":file});
        let root = add(&mut sessions, Phase::Exited, Value::Null, &file);
        let middle = add(&mut sessions, Phase::Exited, import.clone(), &file);
        let mut replaced = file.clone();
        replaced["identity"] = json!([1, 3]);
        add(&mut sessions, Phase::Exited, Value::Null, &replaced);
        add(&mut sessions, Phase::Running, Value::Null, &file);
        let head = add(&mut sessions, Phase::Running, import, &file);
        link_imports(&mut sessions);
        assert_eq!(sessions[&head].resumed_from.as_ref(), Some(&middle));
        assert_eq!(sessions[&middle].resumed_from.as_ref(), Some(&root));
        assert_eq!(
            sessions
                .values()
                .filter(|s| s.resumed_from.is_some())
                .count(),
            2
        );
        for session in sessions.values() {
            fs::remove_dir_all(&session.dir).unwrap();
        }
    }
}
