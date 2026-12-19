//! Only exact, text-only worker finals can settle against a durable watch obligation.
use super::*;

const MODES: [(&str, &str); 4] = [
    ("details", "Details"),
    ("changes", "Changes only"),
    ("hourly", "Hourly digest"),
    ("stop", "Stop watching"),
];

fn code(key: &str, watch: &Value) -> io::Result<String> {
    Ok(hash(&json!(["watch-v1", key, watch["created"]]))?[..12].to_owned())
}

fn display(key: &str, watch: &Value) -> io::Result<Value> {
    let jobs = watch["jobs"].as_object().ok_or_else(bad)?;
    let count = |phase: &str| jobs.values().filter(|job| job["phase"] == phase).count();
    let code = code(key, watch)?;
    let content = format!(
        "Watching {} agents · {} running · {} waiting · {} finished\n{} · {}\nUse /swarm watch with code {code}.",
        jobs.len(),
        count("running"),
        count("waiting"),
        count("finished"),
        field(watch, "headline"),
        field(watch, "change")
    );
    let ticket = hash(&json!([key, watch["created"], watch["revision"]]))?;
    let buttons = MODES
        .iter()
        .map(|(mode, label)| button(&ticket, label, mode, false))
        .collect::<io::Result<Vec<_>>>()?;
    let content = labeled(&watch["discussion_slot"], content)?;
    Ok(message(&content, buttons, true))
}

fn seal(watch: &mut Value) -> io::Result<()> {
    watch
        .as_object_mut()
        .ok_or_else(bad)?
        .shift_remove("digest");
    watch["digest"] = json!(hash(watch)?);
    Ok(())
}

fn valid_watch(key: &str, watch: &Value) -> bool {
    let mut copy = watch.clone();
    if seal(&mut copy).is_err() || copy != *watch {
        return false;
    }
    let Some(jobs) = watch["jobs"].as_object() else {
        return false;
    };
    key.len() == 64
        && !jobs.is_empty()
        && jobs.len() <= 32
        && watch["revision"].is_u64()
        && watch["updated"].is_u64()
        && watch["created"].is_u64()
        && runtime::valid_id(field(watch, "generation"))
        && matches!(field(watch, "mode"), "changes" | "hourly" | "stop")
        && jobs.values().all(|job| {
            let worker = &job["worker"];
            job["sequence"].as_u64().is_some_and(|s| s > 0)
                && job["sequence"] == worker["sequence"]
                && job["attempt"] == worker["binding"]["Attempt"]
                && !field(job, "attempt").is_empty()
                && hash(&worker["binding"]).is_ok_and(|binding| job["producer"] == binding)
                && matches!(field(job, "phase"), "running" | "waiting" | "finished")
        })
}

fn obligated(data: &Value, key: &str, watch: &Value) -> bool {
    let Ok(expected) = (watch["mode"] != "stop")
        .then(|| display(key, watch))
        .transpose()
    else {
        return false;
    };
    watch["revision"].as_u64().is_some_and(|revision| {
        views::obligated(
            data,
            key,
            field(watch, "generation"),
            revision,
            expected.as_ref(),
        )
    })
}

pub(super) fn validate(data: &Value) -> io::Result<()> {
    if rows(&data["watches"]).count() > MAX_WATCHES
        || rows(&data["watches"]).any(|(key, w)| !valid_watch(key, w) || !obligated(data, key, w))
    {
        return Err(bad());
    }
    Ok(())
}

pub(super) fn valid_view(data: &Value, key: &str, generation: &str, payload: &Value) -> bool {
    let watch = &data["watches"][key];
    let id = field(watch, "source_id");
    let row = &data["messages"][id];
    let binding = &watch["binding"];
    let parent = crate::supervisor::mail::parent_hash(field(row, "native_input_id"));
    watch["generation"] == generation
        && watch["mode"] != "stop"
        && valid_watch(key, watch)
        && binding == &data["manager"]["binding"]
        && row["native_binding"] == *binding
        && !field(row, "native_input_id").is_empty()
        && data["manager"]["retirement"].is_null()
        && row["state"] == "accepted"
        && row["revision"] == watch["owner_revision"]
        && row["authority"] == "owner_direct"
        && row["author"]["id"] == data["identity"][2]
        && data["late_invalidations"][id] != watch["owner_revision"]
        && rows(&watch["jobs"]).all(|(_, job)| {
            let worker = &job["worker"]["binding"];
            worker["ParentInputHash"] == parent
                && worker["Discussion"] == binding["conversation_id"]
                && field(binding, "session").rsplit('/').next() == worker["Parent"].as_str()
        })
        && display(key, watch).is_ok_and(|expected| expected == *payload)
}

// All remote and mailbox reads finish before the grant and inbox writer are taken.
pub(in crate::discord::receipt) struct WatchSource {
    digest: String,
    owner: Value,
    target: Option<Value>,
}

impl WatchSource {
    pub(in crate::discord::receipt) fn read(
        cfg: &Config,
        watch: &Value,
        mut read: impl FnMut(&str) -> io::Result<Option<Value>>,
    ) -> io::Result<Self> {
        let root = crate::discord::manager::Manager::new(cfg)?.mailbox_root()?;
        for (_, job) in rows(&watch["jobs"]) {
            let worker = &job["worker"];
            let note = mail_store::lookup(&root, &worker["binding"], field(worker, "id"))?;
            if !matches!(field(&note, "State"), "queued" | "ingested")
                || note["Kind"] == "needs-input"
                || !note["Files"].is_null()
                || worker["binding"] != mail_wake::identity(&note)
                || worker["sequence"] != note["Sequence"]
                || worker["digest"] != mail_wake::note_digest(&note)?
                || worker["key"] != mail_wake::key(&note)?
            {
                return Err(bad());
            }
        }
        let owner = read(field(watch, "source_id"))?.ok_or_else(bad)?;
        let target = super::super::replies::reply_reference(&owner)
            .map(read)
            .transpose()?
            .flatten();
        Ok(Self {
            digest: field(watch, "digest").to_owned(),
            owner,
            target,
        })
    }

    pub(in crate::discord::receipt) fn current(mut self, inbox: &Inbox, key: &str) -> bool {
        let watch = &inbox.data["watches"][key];
        let saved = inbox.message(field(watch, "source_id"));
        watch["digest"] == self.digest
            && inbox
                .current_personal(saved, &self.owner, |_| Ok(self.target.take()))
                .unwrap_or(false)
    }
}

fn stage(data: &mut Value, key: &str, now: u64, immediate: bool) -> io::Result<()> {
    let w = &data["watches"][key];
    if w["mode"] == "stop" {
        return Ok(());
    }
    let generation = field(w, "generation").to_owned();
    let due = if immediate {
        now
    } else if w["mode"] == "hourly" {
        w["next_hour"].as_u64().ok_or_else(bad)?
    } else {
        w["batch_due"].as_u64().ok_or_else(bad)?
    };
    let payload = display(key, w)?;
    views::stage(data, key, &generation, None, &payload, due)
}

pub(super) fn aggregate(data: &mut Value, nonce: &str, key: &str) -> io::Result<()> {
    let entry = &data["outbox"][nonce];
    let proof = &entry["proof"];
    let p = event(proof);
    let c = &proof["control"];
    let worker = &c["worker"];
    let now = c["created"].as_u64().ok_or_else(bad)?;
    let sequence = worker["sequence"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(bad)?;
    let attempt = field(&worker["binding"], "Attempt");
    let producer = hash(&worker["binding"])?;
    let input = &data["manager"]["input"];
    let wake = &input["worker_wake"];
    if attempt.is_empty()
        || !proof["arguments"]["final"].as_bool().unwrap_or(false)
        || wake["key"] != worker["key"]
        || wake["id"] != worker["id"]
        || wake["note_digest"] != worker["digest"]
        || wake["binding"] != worker["binding"]
        || !wake["voice_origin"].is_null()
        || input["source_id"] != proof["source_id"]
        || input["turn_id"] != proof["turn_id"]
        || input["final_nonce"] != nonce
        || !input["publication_nonces"].is_null()
        || !input["selected_note"].is_null()
        || input["composer"]["manager_admission"]["nonce"]
            != proof["call_receipt"]["native_input_id"]
    {
        return Err(bad());
    }
    let mut w = data["watches"][key].clone();
    let first = w.is_null();
    if first {
        if rows(&data["watches"]).count() >= MAX_WATCHES {
            return Err(invalid("Discord watch capacity reached"));
        }
        w = json!({"generation":c["generation"],"discussion_slot":proof["discussion_slot"],"created":now,"mode":"changes","jobs":{},"revision":0,
            "binding":proof["binding"],"source_id":proof["source_id"],"owner_revision":c["owner_revision"],
            "batch_due":now.saturating_add(15_000),"next_hour":now.saturating_add(HOUR),"updated":now});
    }
    if w["discussion_slot"] != proof["discussion_slot"]
        || w["binding"] != proof["binding"]
        || w["source_id"] != proof["source_id"]
        || w["owner_revision"] != c["owner_revision"]
        || w["generation"] != c["generation"]
    {
        return Err(bad());
    }
    let job = field(p, "job");
    let prior = &w["jobs"][job];
    if prior.is_null()
        && (rows(&w["jobs"]).count() >= 32
            || rows(&w["jobs"]).any(|(_, row)| row["producer"] == producer))
    {
        return Err(bad());
    }
    let fresh = prior.is_null()
        || prior["producer"] == producer
            && prior["attempt"] == attempt
            && prior["sequence"].as_u64().is_some_and(|n| sequence > n)
            && prior["phase"] != "finished";
    let changed = fresh
        && (prior["phase"] != p["phase"]
            || prior["change"] != p["change"]
            || prior["headline"] != p["headline"]
            || prior["details"] != p["details"]);
    let material = changed && (prior["phase"] != p["phase"] || p["material"] == true);
    let mut stage_view = false;
    if fresh {
        w["jobs"][job] = json!({"sequence":sequence,"attempt":attempt,"producer":producer,"worker":worker,
            "phase":p["phase"],"headline":p["headline"],"change":p["change"],"details":p["details"]});
        w["updated"] = json!(now);
        if changed && w["mode"] != "stop" && (material || w["mode"] == "hourly") {
            w["revision"] = json!(
                w["revision"]
                    .as_u64()
                    .and_then(|n| n.checked_add(1))
                    .ok_or_else(bad)?
            );
            w["headline"] = p["headline"].clone();
            w["change"] = p["change"].clone();
            if w["batch_due"].as_u64().is_some_and(|n| n <= now) {
                w["batch_due"] = json!(now.saturating_add(15_000));
            }
            if w["next_hour"].as_u64().is_some_and(|n| n <= now) {
                w["next_hour"] = json!(now.saturating_add(HOUR));
            }
            stage_view = true;
        }
        seal(&mut w)?;
    }
    let settlement = json!({"version":1,"watch":key,"revision":w["revision"],"proof_digest":entry["proof_digest"],
        "wake_key":wake["key"],"note_digest":wake["note_digest"],"muted":w["mode"]=="stop",
        "changed":stage_view,"stale":!fresh});
    data["watches"][key] = w;
    if stage_view {
        stage(data, key, now, false)?;
    }
    let saved = &mut data["outbox"][nonce];
    saved["state"] = json!("aggregated");
    saved["settlement_digest"] = json!(hash(&settlement)?);
    saved["settlement"] = settlement;
    let input = &mut data["manager"]["input"];
    input
        .as_object_mut()
        .ok_or_else(bad)?
        .shift_remove("final_nonce");
    input["aggregated_nonce"] = json!(nonce);
    Ok(())
}

pub(in crate::discord::receipt) fn settled_locally(data: &Value, entry: &Value) -> bool {
    let s = &entry["settlement"];
    let w = &data["watches"][field(s, "watch")];
    let proof = &entry["proof"];
    let c = &proof["control"];
    s["version"] == 1
        && task(proof).is_ok_and(|key| key == s["watch"])
        && s["proof_digest"] == entry["proof_digest"]
        && s["wake_key"] == c["worker"]["key"]
        && s["note_digest"] == c["worker"]["digest"]
        && w["generation"] == c["generation"]
        && w["source_id"] == proof["source_id"]
        && w["binding"] == proof["binding"]
        && s["revision"]
            .as_u64()
            .is_some_and(|r| r > 0 && w["revision"].as_u64().is_some_and(|n| n >= r))
        && (w["mode"] == "stop" || s["muted"] == false)
        && obligated(data, field(s, "watch"), w)
}

pub(in crate::discord::receipt) fn releasable(data: &Value, entry: &Value) -> bool {
    let key = field(&entry["settlement"], "watch");
    let w = &data["watches"][key];
    w["mode"] == "stop"
        || views::confirmed(data, key)
            .is_some_and(|c| display(key, w).is_ok_and(|p| p == c["payload"]))
}

pub(super) fn compact(data: &mut Value, now: u64) {
    let stale = rows(&data["watches"])
        .filter(|(key, w)| {
            w["updated"]
                .as_u64()
                .is_some_and(|at| now.saturating_sub(at) > 24 * HOUR)
                && (w["mode"] == "stop"
                    || rows(&w["jobs"]).all(|(_, job)| job["phase"] == "finished"))
                && !rows(&data["outbox"]).any(|(_, entry)| entry["settlement"]["watch"] == **key)
        })
        .map(|(k, _)| k.clone())
        .collect::<Vec<_>>();
    for key in stale {
        if views::retire(data, &key)
            && let Some(map) = data["watches"].as_object_mut()
        {
            map.shift_remove(&key);
        }
    }
}

fn details(w: &Value) -> String {
    let mut text = String::new();
    for (_, job) in rows(&w["jobs"]) {
        let item = format!(
            "{} · {}\n{}\n",
            field(job, "headline"),
            field(job, "change"),
            field(job, "details")
        );
        if text.encode_utf16().count() + item.encode_utf16().count() > 1800 {
            text.push_str("More results are available in the local session.");
            break;
        }
        text.push_str(&item);
    }
    text
}

pub(super) fn snapshot(data: &Value, generation: &str, _now: u64) -> Vec<Value> {
    rows(&data["watches"]).filter_map(|(key,w)| {
        if w["generation"]!=generation || w["mode"]=="stop" {return None;}
        let confirmed=views::confirmed(data,key);
        let controls=confirmed.map(|receipt| {
            let payload=&receipt["payload"];
            let current=valid_view(data,key,generation,payload);
            MODES.iter().enumerate().filter(|(_, (mode,_))|current || *mode=="stop")
                .map(|(i,(mode,_))|json!({"mode":mode,"custom_id":payload["components"][0]["components"][i]["custom_id"]}))
                .collect::<Vec<_>>()
        }).unwrap_or_default();
        Some(json!({"code":code(key,w).ok()?,"mode":w["mode"],
            "message_id":confirmed.map(|r|&r["message_id"]),"controls":controls}))
    }).collect()
}

impl Inbox {
    pub(in crate::discord) fn watch_button<G>(
        &mut self,
        generation: &str,
        card: &Value,
        custom_id: &str,
        cfg: &Config,
        read: impl FnMut(&str) -> io::Result<Option<Value>>,
        authorize: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<String> {
        let (key, w) = rows(&self.data["watches"])
            .find(|(key, w)| {
                w["generation"] == generation
                    && w["mode"] != "stop"
                    && views::confirmed(&self.data, key).is_some_and(|s| {
                        s["message_id"] == card["id"]
                            && valid_watch(key, w)
                            && choices::card_matches(&self.data, card, &s["payload"])
                    })
            })
            .ok_or_else(bad)?;
        let code = code(key, w)?;
        let live = views::confirmed(&self.data, key).ok_or_else(bad)?;
        let mode = MODES
            .iter()
            .enumerate()
            .find_map(|(i, (mode, _))| {
                (live["payload"]["components"][0]["components"][i]["custom_id"] == custom_id)
                    .then_some(*mode)
            })
            .ok_or_else(bad)?;
        if mode != "stop" && !valid_view(&self.data, key, generation, &live["payload"]) {
            return Err(bad());
        }
        self.watch_action(generation, &code, mode, cfg, read, authorize)
    }

    pub(in crate::discord) fn watch_action<G>(
        &mut self,
        generation: &str,
        ticket: &str,
        mode: &str,
        cfg: &Config,
        read: impl FnMut(&str) -> io::Result<Option<Value>>,
        authorize: impl FnOnce() -> io::Result<G>,
    ) -> io::Result<String> {
        self.ensure_healthy()?;
        let mut matches = rows(&self.data["watches"]).filter(|(k, w)| {
            w["generation"] == generation
                && w["mode"] != "stop"
                && code(k, w).is_ok_and(|value| ticket == value)
        });
        let (key, w) = matches.next().ok_or_else(bad)?;
        if matches.next().is_some() {
            return Err(bad());
        }
        drop(matches);
        if mode != "stop"
            && (!valid_view(&self.data, key, generation, &display(key, w)?)
                || !WatchSource::read(cfg, w, read)?.current(self, key))
        {
            return Err(bad());
        }
        let _grant = authorize()?;
        let _writer = self.late_writer()?;
        if mode == "details" {
            return Ok(details(w));
        }
        let reply = match mode {
            "changes" => "Watching for material changes.",
            "hourly" => "Hourly digest enabled. Unchanged hours stay quiet.",
            "stop" => "Watch stopped. Job execution is unchanged.",
            _ => return Err(bad()),
        };
        if w["mode"] == mode {
            return Ok(reply.to_owned());
        }
        let key = key.clone();
        let mut next = self.data.clone();
        let w = &mut next["watches"][&key];
        let now = now_ms();
        w["mode"] = json!(mode);
        w["revision"] = json!(
            w["revision"]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(bad)?
        );
        w["next_hour"] = json!(now.saturating_add(HOUR));
        seal(w)?;
        if mode == "stop" {
            views::stop(&mut next, &key)?;
        } else {
            stage(&mut next, &key, now, true)?;
        }
        self.write_locked(next)?;
        Ok(reply.to_owned())
    }
}
