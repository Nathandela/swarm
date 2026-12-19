//! One coalesced desire, one irreversible send claim and the last exact receipt per view.
use super::*;
pub(in crate::discord) use crate::discord::rest::views::matches;
use crate::discord::rest::{
    Discord, Post,
    views::{disabled_card, valid_payload},
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod delivery;
pub(super) use delivery::Worker;

const MAX_VIEWS: usize = 128;
const SECTION_BYTES: usize = 128 << 10;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    number: u64,
    nonce: String,
    payload: Value,
    due_ms: u64,
    message_id: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct View {
    generation: String,
    card: Option<String>,
    stopped: bool,
    number: u64,
    desired: Option<Revision>,
    sending: Option<Revision>,
    confirmed: Option<Revision>,
    retry_at: u64,
    digest: String,
}

fn malformed() -> io::Error {
    invalid("Discord view delivery evidence is invalid")
}

fn within_floor(data: &Value, id: &str) -> bool {
    snowflake(id)
        && data["consent_floor"].is_string()
        && id
            .parse::<u64>()
            .is_ok_and(|id| id > boundary(&data["consent_floor"]))
}

fn key_valid(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn nonce(
    data: &Value,
    key: &str,
    generation: &str,
    number: u64,
    payload: &Value,
) -> io::Result<String> {
    Ok(hash(&json!([
        "view-post-v1",
        data["identity"],
        key,
        generation,
        number,
        payload
    ]))?[..24]
        .to_owned())
}

impl View {
    fn target(&self) -> Option<&str> {
        self.card
            .as_deref()
            .or_else(|| self.confirmed.as_ref()?.message_id.as_deref())
    }

    fn seal(&mut self, data: &Value, key: &str) -> io::Result<()> {
        self.digest.clear();
        self.digest = hash(&json!(["view-v1", data["identity"], key, self]))?;
        Ok(())
    }

    fn load(data: &Value, key: &str) -> io::Result<Self> {
        let mut row: Self =
            serde_json::from_value(data["views"][key].clone()).map_err(|_| malformed())?;
        let digest = std::mem::take(&mut row.digest);
        row.seal(data, key)?;
        if !key_valid(key)
            || !runtime::valid_id(&row.generation)
            || row.digest != digest
            || row.number == 0
            || row.card.as_ref().is_some_and(|id| !within_floor(data, id))
            || row.stopped && (row.card.is_some() || row.desired.is_some())
            || row.confirmed.as_ref().is_some_and(|r| {
                r.message_id.as_ref().is_none_or(|id| {
                    !within_floor(data, id) || row.card.as_ref().is_some_and(|card| card != id)
                })
            })
            || row.desired.as_ref().is_some_and(|r| r.message_id.is_some())
            || row.sending.as_ref().is_some_and(|r| r.message_id.is_some())
        {
            return Err(malformed());
        }
        let mut previous = 0;
        for revision in [&row.confirmed, &row.sending, &row.desired]
            .into_iter()
            .flatten()
        {
            let payload = &revision.payload;
            if revision.number <= previous
                || revision.number > row.number
                || !valid_payload(payload)
                || if row.card.is_some() {
                    !disabled_card(payload)
                } else {
                    payload["flags"] != 4096
                }
                || revision.nonce != nonce(data, key, &row.generation, revision.number, payload)?
            {
                return Err(malformed());
            }
            previous = revision.number;
        }
        if previous != row.number && !row.stopped {
            return Err(malformed());
        }
        Ok(row)
    }

    fn store(mut self, data: &mut Value, key: &str) -> io::Result<()> {
        self.seal(data, key)?;
        let mut views = data["views"].clone();
        views[key] = serde_json::to_value(&self)?;
        budget(&views)?;
        data["views"] = views;
        data["version"] = json!(ROUTING_VERSION);
        Ok(())
    }
}

// Reserve room for a throttle deadline and the first receipt's quoted snowflake replacing null.
pub(super) fn reserve(views: &Value) -> usize {
    views
        .as_object()
        .into_iter()
        .flat_map(|rows| rows.values())
        .filter(|row| row["desired"].is_object() || row["sending"].is_object())
        .map(|row| {
            let id = if row["confirmed"].is_null() { 18 } else { 0 };
            id + 20
                - row["retry_at"]
                    .as_u64()
                    .unwrap_or_default()
                    .to_string()
                    .len()
        })
        .sum()
}

fn budget(views: &Value) -> io::Result<()> {
    let rows = views.as_object().ok_or_else(malformed)?;
    if rows.len() > MAX_VIEWS || serde_json::to_vec(views)?.len() + reserve(views) > SECTION_BYTES {
        return Err(invalid(
            "Discord view receipt section reached its storage limit",
        ));
    }
    Ok(())
}

pub(super) fn validate(data: &Value) -> io::Result<()> {
    let Some(views) = data.get("views") else {
        return Ok(());
    };
    budget(views)?;
    if data["version"] != ROUTING_VERSION {
        return Err(malformed());
    }
    let mut ids = HashSet::new();
    for key in views.as_object().unwrap().keys() {
        let row = View::load(data, key)?;
        if let Some(id) = row.target()
            && !ids.insert(id.to_owned())
        {
            return Err(malformed());
        }
    }
    Ok(())
}

pub(in crate::discord) fn confirmed<'a>(data: &'a Value, key: &str) -> Option<&'a Value> {
    data["views"][key]
        .get("confirmed")
        .filter(|receipt| receipt.is_object())
}

pub(super) fn obligated(
    data: &Value,
    key: &str,
    generation: &str,
    revision: u64,
    payload: Option<&Value>,
) -> bool {
    let Ok(row) = View::load(data, key) else {
        return false;
    };
    if row.generation != generation || row.card.is_some() {
        return false;
    }
    match payload {
        Some(payload) => {
            !row.stopped
                && row.number == revision
                && row
                    .desired
                    .or(row.sending)
                    .or(row.confirmed)
                    .is_some_and(|r| r.number == revision && r.payload == *payload)
        }
        // Stopping increments the watch revision and cancels the pending display.
        None => row.stopped && row.number.checked_add(1) == Some(revision),
    }
}

#[cfg(test)]
pub(super) fn fixture_ack(data: &mut Value, key: &str, id: &str) {
    let mut row = View::load(data, key).unwrap();
    let mut revision = row.desired.take().unwrap();
    revision.message_id = Some(id.to_owned());
    row.confirmed = Some(revision);
    row.store(data, key).unwrap();
}

pub(in crate::discord) fn reserved(data: &Value, id: &str) -> bool {
    data["views"].as_object().is_some_and(|rows| {
        rows.values()
            .any(|row| row["card"] == id || row["confirmed"]["message_id"] == id)
    })
}

pub(in crate::discord) fn stage(
    data: &mut Value,
    key: &str,
    generation: &str,
    message: Option<&str>,
    payload: &Value,
    due_ms: u64,
) -> io::Result<()> {
    if !key_valid(key)
        || !runtime::valid_id(generation)
        || !valid_payload(payload)
        || match message {
            Some(id) => !within_floor(data, id) || !disabled_card(payload),
            None => payload["flags"] != 4096,
        }
    {
        return Err(malformed());
    }
    let mut row = if data["views"].get(key).is_some() {
        View::load(data, key)?
    } else {
        if message.is_some_and(|id| reserved(data, id)) {
            return Err(malformed());
        }
        View {
            generation: generation.into(),
            card: message.map(str::to_owned),
            ..Default::default()
        }
    };
    if row.generation != generation || row.card.as_deref() != message || row.stopped {
        return Err(malformed());
    }
    if message.is_some() && row.number != 0 {
        // A decision operation can only disable the immutable controls once.
        if row
            .desired
            .as_ref()
            .or(row.sending.as_ref())
            .or(row.confirmed.as_ref())
            .is_some_and(|r| r.payload == *payload)
        {
            return Ok(());
        }
        return Err(malformed());
    }
    if row
        .desired
        .as_ref()
        .is_some_and(|r| r.payload == *payload && r.due_ms == due_ms)
        || row.desired.is_none() && row.sending.as_ref().is_some_and(|r| r.payload == *payload)
    {
        return Ok(());
    }
    row.number = row.number.checked_add(1).ok_or_else(malformed)?;
    row.desired = Some(Revision {
        number: row.number,
        nonce: nonce(data, key, generation, row.number, payload)?,
        payload: payload.clone(),
        due_ms,
        message_id: None,
    });
    row.store(data, key)
}

pub(in crate::discord) fn stop(data: &mut Value, key: &str) -> io::Result<()> {
    if data["views"].get(key).is_none() {
        return Ok(());
    }
    let mut row = View::load(data, key)?;
    if row.card.is_some() {
        return Err(malformed());
    }
    row.stopped = true;
    row.desired = None;
    row.store(data, key)
}

pub(in crate::discord) fn retire(data: &mut Value, key: &str) -> bool {
    let Some(rows) = data.get_mut("views").and_then(Value::as_object_mut) else {
        return true;
    };
    if rows
        .get(key)
        .is_some_and(|row| !row["desired"].is_null() || !row["sending"].is_null())
    {
        return false;
    }
    rows.remove(key);
    true
}

#[cfg(test)]
pub(super) mod tests;
