//! Reconcile retained sources on their own writer. Only primary scans the shared DM history.
use super::*;
use std::collections::BTreeSet;

impl Inbox {
    pub(in crate::discord) fn history_references(&self) -> BTreeSet<u64> {
        let mut ids = BTreeSet::new();
        let mut retain = |v: &Value| {
            if let Some(id) = v.as_str().filter(|id| snowflake(id)) {
                ids.insert(id.parse::<u64>().unwrap());
            }
        };
        for row in self.data["messages"].as_object().unwrap().values() {
            if matches!(field(row, "state"), "prepared" | "sending" | "cancelled")
                || row["state"] == "accepted"
                    && row["native_completion"]["proof"]["quiet"].is_object()
                    && row["native_completion"]["quiet_at"].is_null()
            {
                retain(&row["route"]["message_id"]);
            }
        }
        let manager = self.manager();
        for input in [
            &manager["input"],
            &manager["retirement"]["exhausted_input"],
            &manager["handoff"],
            &manager["activation_hold"],
        ] {
            retain(&input["source_id"]);
        }
        for row in self.data["late_operations"]
            .as_object()
            .into_iter()
            .flat_map(|rows| rows.values())
        {
            if row["terminal_at"].is_null() {
                retain(&row["anchor"]["source"]);
                retain(&row["anchor"]["approval"]["reply"]);
                retain(&row["card"]);
            }
        }
        for (nonce, entry) in self.data["outbox"].as_object().unwrap() {
            let card = &self.data["decisions"][nonce];
            if matches!(field(entry, "state"), "prepared" | "sending" | "uncertain")
                || matches!(field(card, "state"), "open" | "manual" | "recorded")
                    && card["confirmed"].is_null()
            {
                retain(&entry["proof"]["source_id"]);
            }
        }
        for (key, watch) in self.data["watches"].as_object().into_iter().flatten() {
            if watch["mode"] != "stop" || self.data["views"][key]["sending"].is_object() {
                retain(&watch["source_id"]);
            }
        }
        if let Some(id) = self.recent_without_reply(crate::ipc::spawn::now_ms()) {
            retain(&self.message(id)["route"]["message_id"]);
        }
        ids
    }

    pub(in crate::discord) fn invalidate_owner(&mut self, id: &str) -> io::Result<()> {
        self.invalidate_late(id)?;
        self.invalidate_cards_for_source(id)
    }

    /// Never turn a change to an admitted source into new work. Its receipt remains evidence.
    pub(in crate::discord) fn refresh_personal(
        &mut self,
        id: &str,
        fresh: Option<&Value>,
        current: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<bool> {
        if fresh.is_some_and(|row| {
            row["id"] != id
                || row["channel_id"] != self.data["identity"][3]
                || !row["guild_id"].is_null()
        }) {
            return Err(invalid(
                "personal history recheck returned a different source",
            ));
        }
        self.check_card_history(id, fresh)?;
        let dependent: Vec<_> = self.data["messages"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, row)| {
                row["reply_target"]["message_id"] == id
                    && matches!(field(row, "state"), "prepared" | "accepted" | "sending")
            })
            .map(|(id, _)| id.clone())
            .collect();
        for source in dependent {
            let row = self.message(&source);
            let valid = if let Some(msg) = fresh.filter(|msg| ordinary_original(msg)) {
                let target = &row["reply_target"];
                if target["kind"] == "publication" {
                    bot_digest(&self.data["identity"], msg)?
                        .is_some_and(|digest| digest == target["digest"])
                } else {
                    matches_owner(&self.data["identity"], self.message(id), msg)?
                }
            } else {
                false
            };
            if !valid {
                if row["state"] == "prepared" {
                    self.withdraw(&source)?;
                } else {
                    self.invalidate_owner(&source)?;
                }
            }
        }
        let saved = self.message(id);
        if matches!(field(saved, "state"), "sending" | "accepted") {
            if let Some(row) = fresh
                && self.current_personal(saved, row, current)?
            {
                return Ok(true);
            }
            self.invalidate_owner(id)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(in crate::discord) fn repair_selected(
        &mut self,
        mut current: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<()> {
        self.ensure_healthy()?;
        if !matches!(self.data["identity"][6].as_str(), Some("codex" | "claude")) {
            return Err(invalid("expected a selected discussion"));
        }
        self.expire_choices(crate::ipc::spawn::now_ms())?;
        let mut ids = self.history_references();
        for id in self.active_card_ids() {
            ids.insert(
                id.parse::<u64>()
                    .map_err(|_| invalid("invalid personal decision reference"))?,
            );
        }
        for id in ids {
            let key = id.to_string();
            let fresh = current(&key)?;
            if self.refresh_personal(&key, fresh.as_ref(), &mut current)? {
                continue;
            }
            let saved = self.message(&key);
            if !matches!(field(saved, "state"), "prepared" | "cancelled") {
                continue;
            }
            let Some(source) = fresh else {
                self.withdraw(&key)?;
                continue;
            };
            if queue::cancelled_revision(saved, &source["edited_timestamp"])? {
                continue;
            }
            if self.current_personal(saved, &source, &mut current)? {
                continue;
            }
            // Only primary can commit the changed revision's destination before handing it back.
            if saved["edited_at"] != source["edited_timestamp"]
                && self.verified_target(&source, &mut current)?.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "personal edit awaiting intake",
                ));
            }
            self.withdraw(&key)?;
        }
        self.ensure_healthy()
    }
}

fn pending_nonce(data: &Value, nonce: &str) -> bool {
    matches!(
        field(&data["outbox"][nonce], "state"),
        "sending" | "uncertain"
    ) || data["views"]
        .as_object()
        .is_some_and(|rows| rows.values().any(|v| v["sending"]["nonce"] == nonce))
        || data["late_operations"].as_object().is_some_and(|rows| {
            rows.values()
                .any(|v| v["state"] == "sending" && v["nonce"] == nonce)
        })
}

fn settled_observation(data: &Value, id: &str, nonce: &str) -> bool {
    let post = &data["outbox"][nonce];
    post["state"] == "sent" && post["message_id"] == id
        || data["views"].as_object().is_some_and(|rows| {
            rows.values()
                .any(|v| v["confirmed"]["message_id"] == id && v["confirmed"]["nonce"] == nonce)
        })
        || data["late_operations"].as_object().is_some_and(|rows| {
            rows.values()
                .any(|v| v["card"] == id && v["nonce"] == nonce)
        })
        || !data["reply_deliveries"][id].is_null()
}

impl Inbox {
    /// No writer call or second ledger lock is required to classify a shared-channel message.
    pub(in crate::discord) fn selected_snapshot(&self, slot: &str) -> io::Result<Option<Value>> {
        let root = self.place_dir().canonicalize()?;
        let Some(dir) = crate::discord::controls::slots::retained(&root, slot)? else {
            return Ok(None);
        };
        let data = runtime::read_json(&dir.join("rust-text-v1.json"))?;
        let identity = &data["identity"];
        if data["version"] != ROUTING_VERSION
            || identity[5] != "personal-command"
            || identity[6] != slot
            || !identity.as_array().is_some_and(|items| items.len() == 7)
            || (0..5).any(|i| identity[i] != self.data["identity"][i])
            || data[FLOOR] != self.data[FLOOR]
            || !data["messages"].is_object()
            || !data["outbox"].is_object()
        {
            return Err(invalid("personal discussion snapshot identity changed"));
        }
        Ok(Some(data))
    }

    pub(in crate::discord) fn pin_observation(
        &mut self,
        msg: &Value,
    ) -> io::Result<Option<String>> {
        let id = field(msg, "id");
        let nonce = field(msg, "nonce");
        if !snowflake(id)
            || boundary(&msg["id"]) <= boundary(&self.data[FLOOR])
            || self.replies_floor().is_none()
            || msg["author"]["id"] != self.data["identity"][1]
            || msg["author"]["bot"] != true
            || msg["channel_id"] != self.data["identity"][3]
            || !msg["guild_id"].is_null()
            || !msg["webhook_id"].is_null()
            || !valid_nonce(nonce)
        {
            return Ok(None);
        }
        let prior = &self.data["reply_routes"][id];
        if !prior.is_null() && (prior["state"] != "echo" || prior["nonce"] != nonce) {
            return Err(invalid("conflicting Discord delivery observation"));
        }
        let mut found = None;
        let mut uncertain = false;
        for slot in ["codex", "claude"] {
            match self.selected_snapshot(slot) {
                Ok(Some(data)) if pending_nonce(&data, nonce) => {
                    if found.replace(slot).is_some() {
                        return Err(invalid("ambiguous Discord publication nonce"));
                    }
                }
                Ok(Some(data)) if prior["slot"] == slot => {
                    if settled_observation(&data, id, nonce) {
                        self.release_observation(id)?;
                    }
                    return Ok(None);
                }
                Err(_) => uncertain = true,
                _ => {}
            }
        }
        if let Some(slot) = found {
            if prior["slot"].is_string() && prior["slot"] != slot {
                return Err(invalid("Discord publication slot changed"));
            }
            self.pin_route(id, json!({"state":"echo","slot":slot,"nonce":nonce}))?;
            return Ok(Some(slot.into()));
        }
        if uncertain && prior.is_null() {
            self.pin_route(id, json!({"state":"echo","nonce":nonce}))?;
        } else if !uncertain && prior["state"] == "echo" && prior["slot"].is_null() {
            self.release_observation(id)?;
        }
        Ok(None)
    }

    // A confirmed post can disappear from Discord before the intake writer sees the receipt.
    pub(super) fn observed_locally(&self, id: &str) -> bool {
        let pin = &self.data["reply_routes"][id];
        pin["slot"]
            .as_str()
            .and_then(|slot| self.selected_snapshot(slot).ok().flatten())
            .is_some_and(|data| settled_observation(&data, id, field(pin, "nonce")))
    }

    pub(super) fn release_observation(&mut self, id: &str) -> io::Result<()> {
        let mut next = self.data.clone();
        next["reply_routes"]
            .as_object_mut()
            .unwrap()
            .shift_remove(id);
        self.save(next)
    }
}
