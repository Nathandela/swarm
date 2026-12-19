//! Keep private read commands independent of the receipt writer and the native turn.
use super::{launch, schema::Command, slots};
use crate::discord::{
    config::{Config, snowflake},
    dispatcher::Dispatcher,
    receipt::{Inbox, queue},
    service,
};
use crate::ipc::{field, spawn};
use crate::supervisor::runtime;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(5);

struct Discussion {
    at: Instant,
    route: Value,
    queue: queue::View,
    cards: Value,
}
struct Roster {
    at: Instant,
    agents: Vec<String>,
    attention: usize,
}

pub(super) struct Cache {
    pub(super) update_required: AtomicBool,
    label: String,
    channel: String,
    generation: String,
    discussions: Mutex<BTreeMap<String, Arc<Discussion>>>,
    roster: Mutex<Option<Arc<Roster>>>,
    result: Mutex<String>,
    launch: Mutex<String>,
}

#[derive(Clone)]
pub(super) struct Target {
    pub slot: String,
    pub source: Option<String>,
}

fn age(ms: u64) -> String {
    match ms {
        0..=59_999 => format!("{}s", ms / 1000),
        60_000..=3_599_999 => format!("{}m", ms / 60_000),
        _ => format!("{}h", ms / 3_600_000),
    }
}

fn safe_name<'a>(name: &'a str, fallback: &'a str) -> &'a str {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > 40
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || " -_".contains(c))
        || name.split_whitespace().any(|word| word.len() > 24)
        || ["sk-", "ghp_", "github_pat_", "xoxb-", "eyJ", "AKIA"]
            .iter()
            .any(|p| name.contains(p))
    {
        fallback
    } else {
        name
    }
}

fn safe_heading(question: &str) -> String {
    let question = question.trim();
    let heading = safe_name(question.trim_end_matches('?').trim(), "Review choice");
    if heading != "Review choice" && question.ends_with('?') {
        format!("{heading}?")
    } else {
        heading.to_owned()
    }
}

fn checked(kind: &str, elapsed: Duration) -> String {
    let seconds = spawn::now_ms().saturating_sub(elapsed.as_millis() as u64) / 1000;
    let note = if elapsed > FRESH { " · stale" } else { "" };
    format!("\n{kind} checked <t:{seconds}:T>{note}")
}

fn page(title: &str, lines: &[String], index: u8, size: usize) -> String {
    if lines.is_empty() {
        return format!("**{title}** · None");
    }
    let pages = lines.len().div_ceil(size);
    let start = usize::from(index.saturating_sub(1)) * size;
    let mut out = format!("**{title}** · {}", lines.len());
    if pages > 1 {
        out.push_str(&format!(" · Page {index}/{pages}"))
    }
    if start >= lines.len() {
        out.push_str("\nNo items on this page.");
    }
    for line in lines.iter().skip(start).take(size) {
        out.push('\n');
        out.push_str(line);
    }
    out
}

fn agent_rows(endpoint: &str, sessions: &[Value]) -> Roster {
    let mut attention = 0;
    let mut agents = Vec::new();
    for row in sessions.iter().take(512) {
        let id = field(row, "id");
        if row["endpoint_id"] != endpoint
            || !id
                .strip_prefix(&format!("{endpoint}/"))
                .is_some_and(runtime::valid_id)
        {
            continue;
        }
        let cli = field(row, "agent");
        if !matches!(cli, "codex" | "claude" | "agy" | "opencode" | "hermes") {
            continue;
        }
        let state = match field(&row["status"], "Process") {
            "exited" => "exited",
            "lost" => "unconfirmed",
            "running" => match field(row, "group") {
                "needs_input" => {
                    attention += 1;
                    "needs attention"
                }
                "working" => "working",
                "ready_for_review" => "ready",
                _ => "running",
            },
            _ => "unknown",
        };
        let name = safe_name(field(row, "name"), "Agent");
        agents.push(format!(
            "**{name}** · {cli} · {} · {state}",
            launch::short_id(id)
        ));
    }
    Roster {
        at: Instant::now(),
        agents,
        attention,
    }
}

impl Cache {
    pub(super) fn new(cfg: &Config, generation: String) -> Self {
        Self {
            update_required: Default::default(),
            label: safe_name(cfg.text("name"), "Swarm").into(),
            channel: cfg.text("dm_channel_id").into(),
            generation,
            discussions: Default::default(),
            roster: Default::default(),
            result: Default::default(),
            launch: Default::default(),
        }
    }

    pub(super) fn capture(
        &self,
        cfg: &Config,
        inbox: &Inbox,
        agent: Option<&Dispatcher>,
        tickets: &mut queue::Tickets,
        history: bool,
        held: bool,
    ) {
        let slot = slots::slot(cfg);
        let mut route = service::routes::entry(cfg, inbox, agent.is_some(), agent, history, held);
        if slot == "primary" && agent.is_none() && self.update_required.load(Ordering::Acquire) {
            service::routes::supervisor_update(&mut route);
        }
        let generation = if history { &self.generation } else { "" };
        let Ok(queue) = tickets.snapshot(inbox, cfg, slot, generation) else {
            if let Ok(mut map) = self.discussions.lock() {
                map.remove(slot);
            }
            return;
        };
        let observation = Discussion {
            at: Instant::now(),
            route,
            queue,
            cards: inbox.presentation_snapshot(generation, spawn::now_ms()),
        };
        if let Ok(mut map) = self.discussions.lock() {
            map.insert(slot.into(), Arc::new(observation));
        }
    }

    pub(super) fn update_roster(&self, endpoint: &str, rows: &[Value]) {
        let view = Arc::new(agent_rows(endpoint, rows));
        if let Ok(mut roster) = self.roster.lock() {
            *roster = Some(view);
        }
    }

    pub(super) fn result(&self, text: String) {
        if let Ok(mut result) = self.result.lock() {
            *result = text;
        }
    }

    pub(super) fn launch_result(&self, text: String) {
        if let Ok(mut result) = self.launch.lock() {
            *result = text;
        }
    }

    fn scopes(&self) -> BTreeMap<String, Arc<Discussion>> {
        self.discussions
            .try_lock()
            .map(|map| map.clone())
            .unwrap_or_default()
    }

    pub(super) fn project_routes(&self, status: &mut Value) {
        for (slot, view) in self.scopes() {
            if slot == "primary" {
                continue;
            }
            let mut row = view.route.clone();
            row["discussion_slot"] = Value::String(slot);
            if view.at.elapsed() > FRESH {
                row["state"] = "unavailable".into();
                row["last_failure"] = "stale".into();
                row["next_action"] = "Wait for a fresh supervisor check.".into();
            }
            if let Some(routes) = status["connector"]["routes"].as_array_mut() {
                routes.push(row);
            }
        }
    }

    pub(super) fn resolve(&self, command: &Command) -> Option<Target> {
        let mut matched = None;
        for (slot, view) in self.scopes() {
            if view.at.elapsed() > FRESH || view.route["history_ready"] == false {
                continue;
            }
            let mut source = None;
            let found = match command {
                Command::Cancel { code } => view
                    .queue
                    .items
                    .iter()
                    .any(|item| item.code.as_ref() == Some(code)),
                Command::Watch { code, .. } => {
                    values(&view.cards["watches"]).any(|w| w["code"] == *code)
                }
                Command::Button {
                    message_id,
                    custom_id,
                } => {
                    if let Some(card) = values(&view.cards["decisions"]).find(|c| {
                        c["message_id"] == *message_id
                            && values(&c["choices"]).any(|b| b["custom_id"] == *custom_id)
                    }) {
                        source = Some(card["source_id"].as_str()?.to_owned());
                        true
                    } else {
                        values(&view.cards["watches"]).any(|w| {
                            w["message_id"] == *message_id
                                && values(&w["controls"]).any(|b| b["custom_id"] == *custom_id)
                        })
                    }
                }
                _ => false,
            };
            if found && matched.replace(Target { slot, source }).is_some() {
                return None;
            }
        }
        matched
    }

    pub(super) fn read(&self, command: &Command, voice: &str, ready: bool, vm: bool) -> String {
        let scopes = self.scopes();
        let roster = if vm {
            self.roster.try_lock().ok().and_then(|r| r.clone())
        } else {
            None
        };
        let last_check = scopes.values().map(|view| view.at.elapsed()).max();
        let incomplete = !ready
            || !scopes.contains_key("primary")
            || scopes.values().any(|v| v.route["history_ready"] == false);
        let mut out = String::new();
        if incomplete && !matches!(command, Command::Agents { .. }) {
            out.push_str("Refreshing message history. Counts may be incomplete.\n");
        }
        match command {
            Command::Agents { page: index } => {
                if !vm {
                    return "The full agent list needs VM access. Check /swarm status for this discussion.".into();
                }
                let Some(roster) = roster else {
                    return "Agent list unavailable. Check the supervisor on this machine.".into();
                };
                out.push_str(&page("Agents", &roster.agents, *index, 5));
                out.push_str(&checked("Agents", roster.at.elapsed()));
                return out;
            }
            Command::Queue { page: index } => {
                let mut rows = Vec::new();
                for (slot, d) in &scopes {
                    let elapsed = d.at.elapsed();
                    for item in &d.queue.items {
                        if !snowflake(&item.message_id) {
                            continue;
                        }
                        let state = match item.phase {
                            queue::Phase::Saved => "Saved",
                            queue::Phase::Sending => "Unconfirmed",
                            queue::Phase::Accepted => "Accepted",
                        };
                        let age = age(item.age_ms.saturating_add(elapsed.as_millis() as u64));
                        let code = item
                            .code
                            .as_ref()
                            .filter(|_| ready && elapsed <= FRESH)
                            .map(|s| format!(" · cancel `{s}`"))
                            .unwrap_or_default();
                        let jump = format!(
                            "[{slot}](https://discord.com/channels/@me/{}/{})",
                            self.channel, item.message_id
                        );
                        rows.push((
                            item.message_id.parse::<u64>().unwrap_or_default(),
                            format!("{jump} · {state} · {age}{code}"),
                        ));
                    }
                }
                rows.sort_unstable_by_key(|r| r.0);
                let lines = rows.into_iter().map(|(_, s)| s).collect::<Vec<_>>();
                if lines.is_empty() && incomplete {
                    out.push_str("**Queue** · Checking saved messages");
                } else {
                    out.push_str(&page("Queue", &lines, *index, 4));
                }
            }
            Command::Pending { page: index } => {
                let mut lines = Vec::new();
                for (slot, d) in &scopes {
                    for c in values(&d.cards["decisions"]) {
                        let confirmed = field(c, "message_id");
                        let id = if snowflake(confirmed) {
                            confirmed
                        } else {
                            field(c, "source_id")
                        };
                        if !snowflake(id) {
                            continue;
                        }
                        let state = if snowflake(confirmed) {
                            safe_name(field(c, "state"), "open")
                        } else {
                            "delivery unconfirmed"
                        };
                        let heading = safe_heading(field(c, "headline"));
                        lines.push(format!("[{heading}](https://discord.com/channels/@me/{}/{id}) · {slot} · {state}",self.channel));
                    }
                }
                if lines.is_empty() && incomplete {
                    out.push_str("**Decisions** · Checking requests");
                } else {
                    out.push_str(&page("Decisions", &lines, *index, 4));
                }
                if let Some(r) = roster {
                    match r.attention {
                        0 => {}
                        1 => out.push_str("\n1 agent needs local attention."),
                        count => out.push_str(&format!("\n{count} agents need local attention.")),
                    }
                    out.push_str(&checked("Agents", r.at.elapsed()));
                } else if vm {
                    out.push_str("\nAgent list unavailable.");
                }
            }
            _ => {
                let recover = matches!(command, Command::Recover);
                out.push_str(&format!("**{}** · Connected", self.label));
                if let Some(primary) = scopes.get("primary") {
                    let route = &primary.route;
                    let phase = field(route, "state").replace('_', " ");
                    let provider = field(route, "provider");
                    if !provider.is_empty() {
                        out.push_str(&format!(" · {provider}"));
                    }
                    out.push_str(&format!(" · {phase}"));
                    let waiting: usize = scopes.values().map(|d| d.queue.waiting).sum();
                    let uncertain: usize = scopes
                        .values()
                        .map(|d| {
                            d.queue.unconfirmed
                                + d.route["held_publications"].as_u64().unwrap_or_default() as usize
                        })
                        .sum();
                    out.push_str(&format!("\n{waiting} waiting · {uncertain} unconfirmed"));
                    if let Some(oldest) = scopes
                        .values()
                        .filter_map(|d| {
                            d.queue
                                .oldest_age_ms
                                .map(|ms| ms.saturating_add(d.at.elapsed().as_millis() as u64))
                        })
                        .max()
                    {
                        out.push_str(&format!(" · oldest {}", age(oldest)));
                    }
                    if let Some(action) = route["next_action"].as_str() {
                        out.push('\n');
                        out.push_str(action);
                    } else if waiting > 0 {
                        out.push_str("\nUse /swarm queue to review saved messages.");
                    } else if recover {
                        out.push_str("\nNo current hold on the primary discussion.");
                    }
                    if recover
                        && !incomplete
                        && primary.at.elapsed() <= FRESH
                        && let Some(id) = &primary.queue.recent_without_reply
                        && snowflake(id)
                    {
                        out.push_str(&format!("\nNo written reply recorded for [this request](https://discord.com/channels/@me/{}/{id}). Check the session before retrying.", self.channel));
                    }
                } else {
                    out.push_str("\nThe dispatcher has not reported its state yet.");
                }
                out.push_str(&format!("\nVoice · {voice}"));
                for slot in ["codex", "claude"] {
                    if let Some(d) = scopes.get(slot)
                        && (recover || d.route["last_failure"].is_string())
                    {
                        out.push_str(&format!(
                            "\n{slot} · {}",
                            field(&d.route, "state").replace('_', " ")
                        ));
                        if recover && let Some(action) = d.route["next_action"].as_str() {
                            out.push_str(&format!(" · {action}"));
                        }
                    }
                }
                for last in [&self.launch, &self.result] {
                    if let Ok(text) = last.try_lock()
                        && !text.is_empty()
                    {
                        out.push('\n');
                        out.push_str(&text);
                    }
                }
            }
        }
        if let Some(age) = last_check {
            out.push_str(&checked("Messages", age));
        }
        out
    }
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_recovery_links_a_recent_unanswered_turn_with_complete_history() {
        let cfg = Config(json!({"name":"Private","dm_channel_id":"500"}));
        let cache = Cache::new(&cfg, "grant".into());
        let row = Discussion {
            at: Instant::now(),
            route: json!({"history_ready":true}),
            queue: queue::View {
                recent_without_reply: Some("101".into()),
                ..Default::default()
            },
            cards: Value::Null,
        };
        cache
            .discussions
            .lock()
            .unwrap()
            .insert("primary".into(), Arc::new(row));
        let link = "https://discord.com/channels/@me/500/101";
        assert!(
            cache
                .read(&Command::Recover, "off", true, false)
                .contains(link)
        );
        assert!(
            !cache
                .read(&Command::Recover, "off", false, false)
                .contains(link)
        );
        assert!(
            !cache
                .read(&Command::Status, "off", true, false)
                .contains(link)
        );
    }

    #[test]
    fn pending_links_a_missing_card_to_its_source_and_hides_unsafe_headings() {
        let cfg = Config(json!({"name":"Private","dm_channel_id":"500"}));
        let cache = Cache::new(&cfg, "grant".into());
        let row = Discussion {
            at: Instant::now(),
            route: Value::Null,
            queue: queue::View::default(),
            cards: json!({"decisions":[
                {"headline":"Continue now?","source_id":"101","state":"open"},
                {"headline":"@everyone [go](http://x)","message_id":"202","source_id":"102","state":"open"}
            ]}),
        };
        cache
            .discussions
            .lock()
            .unwrap()
            .insert("primary".into(), Arc::new(row));
        let text = cache.read(&Command::Pending { page: 1 }, "off", true, false);
        assert!(text.contains("[Continue now?](https://discord.com/channels/@me/500/101)"));
        assert!(text.contains("delivery unconfirmed"));
        assert!(text.contains("Messages checked <t:") && !text.contains("stale"));
        assert!(text.contains("[Review choice](https://discord.com/channels/@me/500/202)"));
        assert!(!text.contains("everyone") && !text.contains("http://"));
    }

    #[test]
    fn unavailable_counts_are_not_empty_and_pending_marks_a_stale_roster() {
        let cache = Cache::new(&Config(serde_json::json!({})), "grant".into());
        let queue = cache.read(&Command::Queue { page: 1 }, "off", false, true);
        assert!(queue.contains("Checking saved messages") && !queue.contains("None"));
        *cache.roster.lock().unwrap() = Some(Arc::new(Roster {
            at: Instant::now() - Duration::from_secs(7),
            agents: vec!["A".into()],
            attention: 1,
        }));
        let pending = cache.read(&Command::Pending { page: 1 }, "off", false, true);
        assert!(
            pending.contains("1 agent needs local attention.")
                && pending.contains("Agents checked <t:")
                && pending.contains("stale")
        );
    }
}
