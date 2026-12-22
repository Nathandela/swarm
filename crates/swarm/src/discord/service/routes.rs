//! Read-only projections for the private bridge. Never contact a provider while answering status.
use super::super::{dispatcher::Dispatcher, doctor};
use super::{Config, Inbox, LinkedDiscussion, QueueStatus};
use serde_json::{Value, json};

pub(super) struct View<'a> {
    pub(super) connected: bool,
    pub(super) primary: bool,
    pub(super) selected: Option<&'a Dispatcher>,
    pub(super) history_ready: bool,
    pub(super) unhealthy: bool,
    pub(super) additional: &'a [LinkedDiscussion<'a>],
}

impl From<bool> for View<'_> {
    fn from(native: bool) -> Self {
        Self {
            connected: true,
            primary: native,
            selected: None,
            history_ready: native,
            unhealthy: false,
            additional: &[],
        }
    }
}

impl View<'_> {
    pub(super) fn offline() -> Self {
        Self {
            connected: false,
            ..Self::from(false)
        }
    }

    pub(super) fn native(&self) -> bool {
        self.primary || self.additional.iter().any(|slot| slot.dispatcher.is_some())
    }

    pub(super) fn project(&self, cfg: &Config, inbox: &Inbox, status: &mut Value, sequence: u64) {
        let native = self.native();
        let mut queues = QueueStatus::default();
        let mut entries = Vec::new();
        let mut push = |cfg: &Config, inbox: &Inbox, mut row: Value| {
            if !self.connected {
                row["last_failure"] = json!("gateway_offline");
            }
            queues.add(
                inbox,
                cfg.0["team_discussion"]["thread_id"]
                    .as_str()
                    .unwrap_or_default(),
                !row["last_failure"].is_null(),
            );
            entries.push(row);
        };
        if cfg.text("mode") == "personal" || cfg.0["team_discussion"].is_object() {
            push(
                cfg,
                inbox,
                entry(
                    cfg,
                    inbox,
                    self.primary,
                    self.selected,
                    self.history_ready,
                    self.unhealthy,
                ),
            );
        }
        for slot in self.additional {
            push(
                &slot.cfg,
                &slot.inbox,
                entry(
                    &slot.cfg,
                    &slot.inbox,
                    slot.dispatcher.is_some(),
                    slot.dispatcher.as_ref(),
                    slot.history_ready,
                    super::held(&slot.dispatch_wait, slot.dispatcher.as_ref()),
                ),
            );
        }
        if entries.len() == self.additional.len() {
            // A guild may still have parent work before it links its first thread.
            queues.add(inbox, "", false);
        }
        let (prepared, sending) = (queues.prepared, queues.sending);
        status["teammate"] = json!({
            "pending": prepared + sending,
            "gateway_sequence": sequence,
            "gap_epoch": inbox.team_gap_epoch(),
            "ingress_issue": if inbox.team_gap_epoch() > 0 {
                "guild mentions outside the linked thread may have been missed during a Gateway gap"
            } else if native { "" } else { "native dispatcher reconciliation is unavailable" }
        });
        if !queues.discussions.is_empty() {
            status["teammate"]["discussions"] = json!(queues.discussions);
        }
        status["connector"] = json!({
            "state": if native { "scoped_dispatcher" } else { "receipt_only" },
            "pending_admissions": prepared + sending,
            "prepared_admissions": prepared,
            "sending_admissions": sending,
            "manager_input": queues.phase(),
            "manager_exit_held": queues.held,
            "manager_startup_exit_held": queues.startup_held,
            "blocked_discussions": queues.blocked,
            "worker_deliveries":queues.deliveries
        });

        // The backoff listener has no live secondary inboxes. Missing counts are unknown.
        if self.additional.is_empty() {
            for route in cfg.0["team_discussions"].as_array().into_iter().flatten() {
                entries.push(json!({
                    "channel_id":route["thread_id"],"guild_id":route["guild_id"],
                    "state":"unavailable","history_ready":false,"last_failure":"gateway_offline",
                    "next_action":doctor::route_action("unavailable"),
                }));
            }
        }
        status["connector"]["routes"] = Value::Array(entries);
    }
}

pub(in crate::discord) fn supervisor_update(route: &mut Value) {
    route["last_failure"] = json!("supervisor_update");
    route["next_action"] = json!(doctor::route_help("unavailable", "supervisor_update"));
}

pub(super) fn unconfirmed(inbox: &Inbox) -> usize {
    inbox.late_data()["outbox"]
        .as_object()
        .unwrap()
        .values()
        .filter(|message| matches!(message["state"].as_str(), Some("sending" | "uncertain")))
        .count()
}

pub(in crate::discord) fn entry(
    cfg: &Config,
    inbox: &Inbox,
    native: bool,
    selected: Option<&Dispatcher>,
    history_ready: bool,
    unhealthy: bool,
) -> Value {
    let manager = inbox.manager();
    let history_ready = history_ready && !inbox.team_gap_pending();
    let (prepared, sending) = inbox.pending_counts();
    let held = unconfirmed(inbox);
    let launch = selected.map(Dispatcher::launch);
    let (state, failure) = if !native {
        ("unavailable", Some("dispatcher_unavailable"))
    } else if !history_ready {
        ("history_incomplete", Some("history_unverified"))
    } else if inbox.ensure_healthy().is_err() {
        ("reconciling", Some("receipt_commit"))
    } else if let Some((code, _)) = selected.and_then(Dispatcher::launch_hold) {
        ("reconciling", Some(code))
    } else if inbox.manager_exit_held() {
        ("reconciling", Some("manager_exit"))
    } else if manager["authentication_failed"] == true && manager["launch"]["agent"] == "claude" {
        ("intervention", Some("authentication_failed"))
    } else if selected.is_some_and(Dispatcher::parked)
        && held == 0
        && !unhealthy
        && prepared + sending == 0
    {
        ("parked", None)
    } else if !manager["retirement"].is_null() {
        ("reconciling", Some("retirement_pending"))
    } else if !manager["binding"].is_null()
        && launch
            .as_ref()
            .is_some_and(|current| manager["launch"] != *current)
    {
        ("reconciling", Some("binding_changed"))
    } else if held > 0 {
        ("publication_unconfirmed", Some("send_unconfirmed"))
    } else if manager["activation_hold"]["cause"] == "direct_input" {
        ("intervention", Some("direct_input"))
    } else if let Some(reason) = selected.and_then(Dispatcher::claude_hold) {
        (
            if matches!(reason, "direct_input" | "composer_blocked") {
                "intervention"
            } else {
                "reconciling"
            },
            Some(reason),
        )
    } else if unhealthy || selected.is_some_and(Dispatcher::blocked) {
        ("reconciling", Some("native_hold"))
    } else if manager.is_null() {
        ("ready", None)
    } else if manager["binding"].is_null() {
        ("starting", None)
    } else if !manager["input"].is_null() {
        ("waiting_for_turn", None)
    } else {
        ("ready", None)
    };

    let provider = launch.as_ref().unwrap_or(&manager["launch"])["agent"]
        .as_str()
        .filter(|name| matches!(*name, "codex" | "claude"));
    let thread = &cfg.0["team_discussion"];
    let channel = thread["thread_id"]
        .as_str()
        .unwrap_or(cfg.text("dm_channel_id"));
    json!({
        "channel_id":channel,"guild_id":thread["guild_id"],"provider":provider,
        "state":state,"history_ready":history_ready,
        "prepared_admissions":prepared,"sending_admissions":sending,
        "held_publications":held,"last_failure":failure,
        "next_action":doctor::route_help(state,failure.unwrap_or_default()),
        "last_verified_at":selected.and_then(Dispatcher::verified_at),
        "retry_at":selected.and_then(Dispatcher::launch_hold).and_then(|(_,at)|at)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::{
        local, receipt,
        rest::Discord,
        team_thread::{Route, ThreadAudience},
    };
    use crate::supervisor::runtime;
    use std::{fs, time::Instant};

    #[test]
    fn linked_routes_stay_ordered_and_secondary_holds_do_not_replace_primary_counters() {
        let dir = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&dir).unwrap();
        let token = dir.join("fixture");
        runtime::write_atomic(&token, |file| {
            std::io::Write::write_all(file, b"local-test")
        })
        .unwrap();
        let mut cfg = Config(
            json!({"mode":"teammate","installation_id":"test","application_id":"3",
            "token_file":token,"owner_id":"4","guild_ids":["1"],
            "team_discussion":{"guild_id":"1","thread_id":"2"},
            "team_discussions":(10..26).map(|n|json!({"guild_id":"1","thread_id":n.to_string()})).collect::<Vec<_>>() }),
        );
        let api = Discord::loopback_fixture(&cfg, 1).unwrap();
        let primary = Inbox::open(&dir, &cfg).unwrap();
        let mut slots = Vec::new();
        for (route, config) in Route::additional(&cfg).unwrap() {
            let directory = route.directory(&dir).unwrap();
            runtime::private_dir(&directory).unwrap();
            let mut inbox = Inbox::open(&directory, &config).unwrap();
            let id = format!("discussion-{}", route.thread);
            inbox
                .set_manager(json!({"generation":1,
                "launch":{"manager":{"conversation_id":id},"agent":"claude"},
                "binding":{"conversation_id":id,"session":"ep/valid","session_instance":"instance"},
                "prompt":"PRIVATE"}))
                .unwrap();
            slots.push(LinkedDiscussion {
                cfg: config,
                thread: ThreadAudience { route, api: &api },
                inbox,
                dispatcher: None,
                _enrolled: None,
                dispatch_wait: Some("PRIVATE".into()),
                history_ready: true,
                next_history_check: Instant::now(),
                reprobe: Default::default(),
            });
        }
        let linked = &mut slots[0];
        let (nonce, proof) = receipt::fixture_publication("PRIVATE");
        linked
            .inbox
            .prepare_publication(&nonce, proof, linked.inbox.manager().clone())
            .unwrap();
        linked
            .inbox
            .publication_state(&nonce, "sending", None)
            .unwrap();
        assert_eq!(
            entry(&linked.cfg, &linked.inbox, true, None, false, false)["state"],
            "history_incomplete"
        );
        assert_eq!(
            entry(&linked.cfg, &linked.inbox, true, None, true, false)["state"],
            "publication_unconfirmed"
        );
        linked.inbox.hold_exited_manager();
        assert_eq!(
            entry(&linked.cfg, &linked.inbox, true, None, true, false)["last_failure"],
            "manager_exit"
        );

        let mut status = json!({"teammate":{},"connector":{"prepared_admissions":0}});
        View {
            connected: true,
            primary: true,
            selected: None,
            history_ready: true,
            unhealthy: false,
            additional: &slots,
        }
        .project(&cfg, &primary, &mut status, 1);
        let rows = status["connector"]["routes"].as_array().unwrap();
        assert_eq!(rows.len(), 17);
        assert_eq!(rows[0]["state"], "ready");
        assert_eq!(rows[1]["state"], "unavailable");
        assert_eq!(rows[1]["held_publications"], 1);
        assert_eq!(rows[1]["provider"], "claude");
        assert_eq!(rows[16]["channel_id"], "25");
        assert_eq!(status["connector"]["prepared_admissions"], 0);
        assert_eq!(status["teammate"]["discussions"][0]["id"], "discussion-10");
        assert_eq!(
            status["teammate"]["discussions"].as_array().unwrap().len(),
            16
        );
        assert_eq!(status["connector"]["blocked_discussions"], 16);
        let body = status.to_string();
        assert!(!body.contains("PRIVATE"));
        assert!(body.len() < local::MAX_RESPONSE);
        let offline = View::offline();
        assert!(!offline.connected);
        assert!(!offline.native());
        offline.project(&cfg, &primary, &mut status, 1);
        assert_eq!(
            status["connector"]["routes"][0]["last_failure"],
            "gateway_offline"
        );
        assert_eq!(
            status["connector"]["routes"][1]["last_failure"],
            "gateway_offline"
        );
        assert!(status["connector"]["routes"][1]["held_publications"].is_null());
        cfg.0["team_discussions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"guild_id":"1","thread_id":"26"}));
        assert!(Route::additional(&cfg).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
