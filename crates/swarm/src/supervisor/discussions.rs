use super::stopped_go;
use crate::ipc::field;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Hint {
    pub(super) conversation_id: String,
    pub(super) prelaunch_failed: bool,
    pub(super) unconfirmed: bool,
}

type Node = (String, String);

pub(super) fn local_id<'a>(endpoint: &str, id: &'a str) -> Option<&'a str> {
    let (owner, local) = id.split_once('/')?;
    (owner == endpoint && !local.is_empty() && !local.contains('/')).then_some(local)
}

fn local_ref<'a>(endpoint: &str, reference: &'a str) -> Option<&'a str> {
    if reference.is_empty() {
        return None;
    }
    match reference.split_once('/') {
        Some((owner, local)) => {
            (owner == endpoint && !local.is_empty() && !local.contains('/')).then_some(local)
        }
        None => Some(reference),
    }
}

fn retained_go(row: &Value) -> bool {
    row["retained_go_kind"].is_string()
}

fn running(row: &Value) -> bool {
    row["status"]["Process"] == "running"
}

fn needs_projection(endpoint: &str, rows: &[Value]) -> bool {
    rows.iter().any(|row| {
        row["roster_hidden"] == true
            || (!retained_go(row) && local_ref(endpoint, field(row, "resumed_from")).is_some())
            || local_id(endpoint, field(row, "superseded_by")).is_some()
            || row["supersedes"]
                .as_array()
                .is_some_and(|prior| !prior.is_empty())
    })
}

/// Returns local IDs participating in any explicit resume or supersession edge
/// so callers only load per-session `Hint` metadata when needed.
pub(super) fn linked_locals(endpoint: &str, rows: &[Value]) -> HashSet<String> {
    let mut linked = HashSet::new();
    for row in rows {
        let Some(local) = local_id(endpoint, field(row, "id")) else {
            continue;
        };
        if !retained_go(row)
            && let Some(parent) = local_ref(endpoint, field(row, "resumed_from"))
            && parent != local
        {
            linked.insert(local.to_owned());
            linked.insert(parent.to_owned());
        }
        if let Some(successor) = local_id(endpoint, field(row, "superseded_by"))
            && successor != local
        {
            linked.insert(local.to_owned());
            linked.insert(successor.to_owned());
        }
        if let Some(prior) = row["supersedes"].as_array() {
            for entry in prior {
                if let Some(previous) = entry.as_str().and_then(|id| local_id(endpoint, id))
                    && previous != local
                {
                    linked.insert(local.to_owned());
                    linked.insert(previous.to_owned());
                }
            }
        }
    }
    linked
}

fn find(parents: &mut BTreeMap<Node, Node>, node: &Node) -> Node {
    let Some(parent) = parents.get(node).cloned() else {
        parents.insert(node.clone(), node.clone());
        return node.clone();
    };
    if &parent == node {
        return parent;
    }
    let root = find(parents, &parent);
    parents.insert(node.clone(), root.clone());
    root
}

fn union_edge(
    parents: &mut BTreeMap<Node, Node>,
    identities: &mut HashMap<Node, String>,
    left: &Node,
    right: &Node,
) {
    let root_a = find(parents, left);
    let root_b = find(parents, right);
    if root_a == root_b {
        return;
    }
    // A resume that reached another conversation is a failed recovery, not
    // authority to hide its source. Empty or missing parents cannot bridge
    // two different known conversations.
    let id_a = identities.get(&root_a).map(String::as_str).unwrap_or("");
    let id_b = identities.get(&root_b).map(String::as_str).unwrap_or("");
    if !id_a.is_empty() && !id_b.is_empty() && id_a != id_b {
        return;
    }
    let inherited = if id_b.is_empty() && !id_a.is_empty() {
        Some(id_a.to_owned())
    } else {
        None
    };
    parents.insert(root_a, root_b.clone());
    if let Some(identity) = inherited {
        identities.insert(root_b, identity);
    }
}

/// Projects explicit `resumed_from` lineage (and pre-existing `stopped_go`
/// supersession links) across `rows` in place, stamping `superseded_by` on
/// historical attempts and `supersedes` on visible winners.
pub(super) fn project(endpoint: &str, rows: &mut [Value], hints: &HashMap<String, Hint>) {
    if !needs_projection(endpoint, rows) {
        return;
    }
    let mut agents = HashMap::new();
    let mut order = Vec::new();
    for (index, row) in rows.iter().enumerate() {
        let Some(local) = local_id(endpoint, field(row, "id")) else {
            continue;
        };
        let agent = field(row, "agent");
        if agent.is_empty() {
            continue;
        }
        agents.insert(local.to_owned(), agent.to_owned());
        order.push((
            stopped_go::timestamp(&row["created_at"]),
            field(row, "created_at").to_owned(),
            local.to_owned(),
            index,
        ));
    }
    order.sort();

    let mut parents = BTreeMap::new();
    let mut identities = HashMap::new();
    for &(_, _, ref local, index) in &order {
        let row = &rows[index];
        let node = (field(row, "agent").to_owned(), local.clone());
        let root = find(&mut parents, &node);
        let conversation = hints
            .get(local)
            .map(|hint| hint.conversation_id.as_str())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| field(row, "conversation_id"));
        identities.insert(root, conversation.to_owned());
    }

    for &(_, _, ref local, index) in &order {
        let row = &rows[index];
        let agent = field(row, "agent");
        let current = (agent.to_owned(), local.clone());
        if let Some(successor) = local_id(endpoint, field(row, "superseded_by"))
            && successor != local
            && agents.get(successor).is_none_or(|other| other == agent)
        {
            let target = (agent.to_owned(), successor.to_owned());
            union_edge(&mut parents, &mut identities, &current, &target);
        }
        if let Some(prior) = row["supersedes"].as_array() {
            for entry in prior {
                if let Some(previous) = entry.as_str().and_then(|id| local_id(endpoint, id))
                    && previous != local
                    && agents.get(previous).is_none_or(|other| other == agent)
                {
                    let target = (agent.to_owned(), previous.to_owned());
                    union_edge(&mut parents, &mut identities, &current, &target);
                }
            }
        }
        if !retained_go(row)
            && let Some(parent) = local_ref(endpoint, field(row, "resumed_from"))
            && parent != local
            && agents.get(parent).is_none_or(|other| other == agent)
            && !hints.get(local).is_some_and(|hint| hint.unconfirmed)
            && !hints.get(parent).is_some_and(|hint| hint.unconfirmed)
        {
            let target = (agent.to_owned(), parent.to_owned());
            union_edge(&mut parents, &mut identities, &current, &target);
        }
    }

    let mut members: BTreeMap<Node, Vec<usize>> = BTreeMap::new();
    for &(_, _, ref local, index) in &order {
        let node = (field(&rows[index], "agent").to_owned(), local.clone());
        let root = find(&mut parents, &node);
        members.entry(root).or_default().push(index);
    }
    let all_nodes: Vec<Node> = parents.keys().cloned().collect();
    let mut nodes: BTreeMap<Node, Vec<String>> = BTreeMap::new();
    for node in all_nodes {
        let root = find(&mut parents, &node);
        nodes.entry(root).or_default().push(node.1);
    }

    for row in rows.iter_mut() {
        let is_running = running(row);
        if let Some(object) = row.as_object_mut() {
            object.remove("superseded_by");
            object.remove("supersedes");
            if is_running && object.get("roster_hidden") == Some(&json!(true)) {
                object.remove("roster_hidden");
            }
        }
    }

    for (root, group) in members {
        let mut winners: Vec<usize> = group
            .iter()
            .copied()
            .filter(|&index| running(&rows[index]))
            .collect();
        if winners.is_empty() {
            let latest = group
                .iter()
                .copied()
                .filter(|&index| rows[index]["roster_hidden"] != true)
                .max_by(|&left, &right| {
                    let key = |index: usize| {
                        let row = &rows[index];
                        let local = local_id(endpoint, field(row, "id")).unwrap_or("");
                        let failed = hints.get(local).is_some_and(|hint| hint.prelaunch_failed);
                        (
                            !failed,
                            stopped_go::timestamp(&row["created_at"]),
                            field(row, "created_at"),
                            local,
                        )
                    };
                    key(left).cmp(&key(right))
                });
            if let Some(best) = latest {
                winners.push(best);
            }
        }

        let visible_ids: HashSet<String> = winners
            .iter()
            .filter_map(|&index| local_id(endpoint, field(&rows[index], "id")).map(str::to_owned))
            .collect();
        let primary_successor = visible_ids.iter().min().cloned();
        let mut hidden: Vec<String> = nodes
            .remove(&root)
            .unwrap_or_default()
            .into_iter()
            .filter(|id| !visible_ids.contains(id))
            .collect();
        hidden.sort_unstable();
        hidden.dedup();
        let namespaced_hidden: Vec<String> =
            hidden.iter().map(|id| format!("{endpoint}/{id}")).collect();

        for index in group {
            let Some(local) = local_id(endpoint, field(&rows[index], "id")).map(str::to_owned)
            else {
                continue;
            };
            if visible_ids.contains(&local) {
                if !namespaced_hidden.is_empty() {
                    rows[index]["supersedes"] = json!(namespaced_hidden);
                }
            } else if let Some(successor) = &primary_successor {
                rows[index]["superseded_by"] = json!(format!("{endpoint}/{successor}"));
            }
        }
    }
}

/// Checks whether a session ID (typically deleted from the active roster) is
/// already listed in `supersedes` of a visible projected row.
pub(super) fn existing_successor(endpoint: &str, rows: &[Value], id: &str) -> Option<String> {
    let target = local_id(endpoint, id)?;
    let qualified = format!("{endpoint}/{target}");
    rows.iter()
        .filter(|row| {
            field(row, "superseded_by").is_empty()
                && row["roster_hidden"] != true
                && row["supersedes"].as_array().is_some_and(|prior| {
                    prior.iter().any(|entry| entry.as_str() == Some(&qualified))
                })
        })
        .filter_map(|row| local_id(endpoint, field(row, "id")))
        .min()
        .map(|local| format!("{endpoint}/{local}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, parent: &str, secs: i64, is_running: bool) -> Value {
        let mut value = json!({
            "endpoint_id": "ep",
            "id": format!("ep/{id}"),
            "agent": "codex",
            "name": "same name",
            "status": {"Process": if is_running { "running" } else { "exited" }},
            "created_at": format!("2026-12-17T00:00:{secs:02}Z"),
        });
        if !parent.is_empty() {
            value["resumed_from"] = json!(format!("ep/{parent}"));
        }
        value
    }

    fn visible_ids(rows: &[Value]) -> Vec<String> {
        let mut ids: Vec<_> = rows
            .iter()
            .filter(|row| row["roster_hidden"] != true && field(row, "superseded_by").is_empty())
            .map(|row| field(row, "id").to_owned())
            .collect();
        ids.sort();
        ids
    }

    fn by_id<'a>(rows: &'a [Value], id: &str) -> &'a Value {
        rows.iter()
            .find(|row| field(row, "id") == format!("ep/{id}"))
            .expect("row present")
    }

    #[test]
    fn projects_retry_chains_running_winners_conflicts_and_cycles() {
        let mut chain = vec![
            row("a", "", 1, false),
            row("b", "a", 2, false),
            row("c", "b", 3, false),
        ];
        project("ep", &mut chain, &HashMap::new());
        assert_eq!(visible_ids(&chain), ["ep/c"]);
        assert_eq!(by_id(&chain, "c")["supersedes"], json!(["ep/a", "ep/b"]));
        assert_eq!(by_id(&chain, "a")["superseded_by"], json!("ep/c"));
        assert_eq!(by_id(&chain, "b")["superseded_by"], json!("ep/c"));

        let mut missing_parent = vec![row("b", "a", 2, false), row("c", "a", 3, false)];
        project("ep", &mut missing_parent, &HashMap::new());
        assert_eq!(visible_ids(&missing_parent), ["ep/c"]);
        assert_eq!(
            by_id(&missing_parent, "c")["supersedes"],
            json!(["ep/a", "ep/b"])
        );
        assert_eq!(by_id(&missing_parent, "b")["superseded_by"], json!("ep/c"));

        let mut running_wins = vec![row("a", "", 1, true), row("b", "a", 2, false)];
        project("ep", &mut running_wins, &HashMap::new());
        assert_eq!(visible_ids(&running_wins), ["ep/a"]);
        assert_eq!(by_id(&running_wins, "a")["supersedes"], json!(["ep/b"]));
        assert_eq!(by_id(&running_wins, "b")["superseded_by"], json!("ep/a"));

        let mut conflicting_live = vec![
            row("a", "", 1, false),
            row("b", "a", 2, true),
            row("c", "a", 3, true),
        ];
        project("ep", &mut conflicting_live, &HashMap::new());
        assert_eq!(visible_ids(&conflicting_live), ["ep/b", "ep/c"]);
        assert_eq!(by_id(&conflicting_live, "b")["supersedes"], json!(["ep/a"]));
        assert_eq!(by_id(&conflicting_live, "c")["supersedes"], json!(["ep/a"]));
        assert_eq!(
            by_id(&conflicting_live, "a")["superseded_by"],
            json!("ep/b")
        );

        let mut independent = vec![row("a", "", 1, false), row("b", "", 2, false)];
        project("ep", &mut independent, &HashMap::new());
        assert_eq!(visible_ids(&independent), ["ep/a", "ep/b"]);
        assert!(by_id(&independent, "a")["superseded_by"].is_null());
        assert!(by_id(&independent, "b")["supersedes"].is_null());

        let mut cycle = vec![row("a", "b", 1, false), row("b", "a", 2, false)];
        project("ep", &mut cycle, &HashMap::new());
        assert_eq!(visible_ids(&cycle), ["ep/b"]);
        assert_eq!(by_id(&cycle, "b")["supersedes"], json!(["ep/a"]));
        assert_eq!(by_id(&cycle, "a")["superseded_by"], json!("ep/b"));
    }

    #[test]
    fn handoff_cross_agent_and_foreign_endpoint_links_remain_separate() {
        let a = row("a", "", 1, false);
        let mut b = row("b", "", 2, false);
        b["spawned_from"] = json!("a");
        b["spawn_intent"] = json!("handoff");
        let mut c = row("c", "a", 3, false);
        c["agent"] = json!("claude");
        let mut d = row("d", "", 4, false);
        d["resumed_from"] = json!("foreign/a");
        let mut rows = vec![a, b, c, d];
        project("ep", &mut rows, &HashMap::new());
        assert_eq!(visible_ids(&rows), ["ep/a", "ep/b", "ep/c", "ep/d"]);
        assert!(by_id(&rows, "c")["supersedes"].is_null());
        assert!(by_id(&rows, "d")["supersedes"].is_null());
    }

    #[test]
    fn bare_local_resumed_from_and_stopped_go_chains_project_together() {
        let mut g1 = row("g1", "", 1, false);
        g1["superseded_by"] = json!("ep/g2");
        let mut g2 = row("g2", "", 2, false);
        g2["supersedes"] = json!(["ep/g1"]);
        let mut r3 = row("r3", "", 3, true);
        r3["resumed_from"] = json!("g2");
        let mut rows = vec![g1, g2, r3];
        project("ep", &mut rows, &HashMap::new());
        assert_eq!(visible_ids(&rows), ["ep/r3"]);
        assert_eq!(by_id(&rows, "r3")["supersedes"], json!(["ep/g1", "ep/g2"]));
        assert_eq!(by_id(&rows, "g1")["superseded_by"], json!("ep/r3"));
        assert_eq!(by_id(&rows, "g2")["superseded_by"], json!("ep/r3"));
    }

    #[test]
    fn retained_go_history_is_not_collapsed() {
        let a = row("a", "", 1, false);
        let mut b = row("b", "a", 2, false);
        b["retained_go_kind"] = json!("resumed");
        let mut rows = vec![a, b];
        project("ep", &mut rows, &HashMap::new());
        assert_eq!(visible_ids(&rows), ["ep/a", "ep/b"]);
        assert!(by_id(&rows, "a")["superseded_by"].is_null());
        assert!(by_id(&rows, "b")["supersedes"].is_null());
    }

    #[test]
    fn archived_history_does_not_resurrect_and_never_hides_live_actor() {
        let mut a = row("a", "", 1, false);
        a["roster_hidden"] = json!(true);
        let mut single = vec![a.clone()];
        project("ep", &mut single, &HashMap::new());
        assert!(visible_ids(&single).is_empty());

        let b = row("b", "a", 2, false);
        let mut resumed = vec![a.clone(), b.clone()];
        project("ep", &mut resumed, &HashMap::new());
        assert_eq!(visible_ids(&resumed), ["ep/b"]);
        assert_eq!(by_id(&resumed, "a")["superseded_by"], json!("ep/b"));

        let mut live_a = a;
        live_a["status"]["Process"] = json!("running");
        let mut live = vec![live_a, b];
        project("ep", &mut live, &HashMap::new());
        assert_eq!(visible_ids(&live), ["ep/a"]);
        assert!(by_id(&live, "a")["roster_hidden"].is_null());
        assert_eq!(by_id(&live, "b")["superseded_by"], json!("ep/a"));
    }

    #[test]
    fn conflicting_conversation_identities_stay_visible_in_any_order() {
        for cases in [
            vec![
                (row("a", "", 1, false), "original"),
                (row("b", "a", 2, false), "wrong"),
            ],
            vec![
                (row("a", "missing", 1, false), "original"),
                (row("b", "missing", 2, false), "wrong"),
            ],
            vec![
                (row("parent", "", 1, false), ""),
                (row("a", "parent", 2, false), "original"),
                (row("b", "parent", 3, false), "wrong"),
            ],
        ] {
            for reverse in [false, true] {
                let mut rows: Vec<_> = cases.iter().map(|(row, _)| row.clone()).collect();
                if reverse {
                    rows.reverse();
                }
                let hints: HashMap<_, _> = cases
                    .iter()
                    .map(|(row, conv)| {
                        (
                            local_id("ep", field(row, "id")).unwrap().to_owned(),
                            Hint {
                                conversation_id: (*conv).to_owned(),
                                ..Hint::default()
                            },
                        )
                    })
                    .collect();
                project("ep", &mut rows, &hints);
                let visible: HashSet<_> = visible_ids(&rows).into_iter().collect();
                let seen: HashSet<_> = cases
                    .iter()
                    .filter(|(row, _)| visible.contains(field(row, "id")))
                    .map(|(_, conv)| *conv)
                    .collect();
                assert!(
                    seen.contains("original") && seen.contains("wrong"),
                    "conflicting conversation hidden: {rows:?}"
                );
            }
        }
    }

    #[test]
    fn prelaunch_failed_resume_does_not_hide_clean_predecessor() {
        let mut rows = vec![row("a", "", 1, false), row("b", "a", 2, false)];
        let hints = HashMap::from([
            (
                "a".into(),
                Hint {
                    conversation_id: "thread-1".into(),
                    ..Hint::default()
                },
            ),
            (
                "b".into(),
                Hint {
                    conversation_id: "thread-1".into(),
                    prelaunch_failed: true,
                    ..Hint::default()
                },
            ),
        ]);
        project("ep", &mut rows, &hints);
        assert_eq!(visible_ids(&rows), ["ep/a"]);
        assert_eq!(by_id(&rows, "a")["supersedes"], json!(["ep/b"]));
        assert_eq!(by_id(&rows, "b")["superseded_by"], json!("ep/a"));

        // A later successful retry supersedes both the clean predecessor and failed attempt.
        rows.push(row("c", "a", 3, true));
        project("ep", &mut rows, &hints);
        assert_eq!(visible_ids(&rows), ["ep/c"]);
        assert_eq!(by_id(&rows, "c")["supersedes"], json!(["ep/a", "ep/b"]));
        assert_eq!(by_id(&rows, "a")["superseded_by"], json!("ep/c"));
        assert_eq!(by_id(&rows, "b")["superseded_by"], json!("ep/c"));
    }

    #[test]
    fn lost_viewer_with_a_possible_writer_stays_visible() {
        let mut rows = vec![row("a", "", 1, false), row("b", "a", 2, true)];
        rows[0]["status"]["Process"] = json!("lost");
        let hints = HashMap::from([(
            "a".into(),
            Hint {
                unconfirmed: true,
                ..Hint::default()
            },
        )]);
        project("ep", &mut rows, &hints);
        assert_eq!(visible_ids(&rows), ["ep/a", "ep/b"]);
        project("ep", &mut rows, &HashMap::new());
        assert_eq!(visible_ids(&rows), ["ep/b"]);
    }

    #[test]
    fn existing_successor_detects_superseded_deleted_predecessor() {
        let mut rows = vec![row("b", "a", 2, true)];
        project("ep", &mut rows, &HashMap::new());
        assert_eq!(
            existing_successor("ep", &rows, "ep/a").as_deref(),
            Some("ep/b")
        );
        assert_eq!(existing_successor("ep", &rows, "ep/other"), None);
    }
}
