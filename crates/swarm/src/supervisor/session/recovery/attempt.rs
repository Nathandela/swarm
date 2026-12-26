//! Reconcile a single reservation against its provider, shim and launch receipt.
use super::*;

impl Session {
    /// The shim must create "claimed" exclusively before launching a provider.
    /// Taking that same claim on startup rules out even a delayed bootstrap.
    fn cancel_unclaimed(&self) -> io::Result<bool> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let claim = self.dir.join("claimed");
        let cancelled = json!({"cancelled":self.token});
        match runtime::read_private(&claim, 256) {
            Ok(bytes) if bytes.is_empty() => return Ok(false),
            Ok(bytes) => return Ok(serde_json::from_slice::<Value>(&bytes)? == cancelled),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let temp = self.dir.join("cancel-resume.json");
        runtime::write_json(&temp, &cancelled)?;
        match renameat_with(CWD, &temp, CWD, &claim, RenameFlags::NOREPLACE) {
            Ok(()) => {
                fs::File::open(&self.dir)?.sync_all()?;
                Ok(true)
            }
            Err(rustix::io::Errno::EXIST) => {
                let _ = fs::remove_file(temp);
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(in crate::supervisor) fn settle_unregistered(&self) -> io::Result<()> {
        self.finish_reservation(false)
    }

    pub(in crate::supervisor) fn fail_before_spawn(&self) -> io::Result<()> {
        self.finish_reservation(true)?;
        self.reconcile();
        Ok(())
    }

    fn finish_reservation(&self, spawn_failed: bool) -> io::Result<()> {
        if !self.ordinary_native
            || self.resumed_from.is_none()
            || self.reserved_conversation.is_none()
        {
            return Ok(());
        }
        let result = (|| {
            for name in ["owner.json", "exit.json", "ready.json"] {
                match self.dir.join(name).symlink_metadata() {
                    Ok(_) => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e),
                }
            }
            let meta = runtime::read_json(&self.dir.join("session.json"))?;
            if meta["token"] != self.token || !ordinary_viewer(&meta) {
                return Err(io::Error::other("unverified resume reservation"));
            }
            let rebooted = meta["launch_boot"]
                .as_str()
                .filter(|id| providers::claude::canonical_id(id))
                .zip(boot_id())
                .is_some_and(|(old, current)| old != current);
            if !spawn_failed
                && !rebooted
                && (meta.get("launch_boot").is_none() || !self.cancel_unclaimed()?)
            {
                return Ok(());
            }
            runtime::write_json(
                &self.dir.join("exit.json"),
                &json!({"token":self.token,"error":"Resume ended before shim registration","finished_at":now()}),
            )
        })();
        self.abandoned_resume
            .store(result.is_err(), std::sync::atomic::Ordering::Release);
        result
    }

    pub(in crate::supervisor) fn retry_abandoned(&self) -> bool {
        self.abandoned_resume
            .load(std::sync::atomic::Ordering::Acquire)
            && self.settle_unregistered().is_ok()
    }

    pub(in crate::supervisor) fn resume_operation(&self) -> io::Result<Option<String>> {
        let attempt = optional(&self.dir.join("resume-attempt.json"))?;
        if attempt.is_null() {
            return Ok(None);
        }
        let id = field(&attempt, "operation_id");
        if crate::ipc::spawn::issued_at(id).is_none()
            || attempt["instance"] != self.incarnation()
            || attempt["schema"] != 1
        {
            return Err(io::Error::other("inconsistent resume attempt"));
        }
        Ok(Some(id.into()))
    }

    pub(super) fn attempt(&self) -> io::Result<Option<Value>> {
        let Some(id) = self.resume_operation()? else {
            return Ok(None);
        };
        let root = self
            .dir
            .parent()
            .ok_or_else(|| io::Error::other("missing session root"))?;
        crate::supervisor::reliable::read_at(root, &id)?
            .filter(|record| {
                record["session_id"] == self.id
                    && self.resume_binding().as_ref() == Some(&record["resume"])
            })
            .map(Some)
            .ok_or_else(|| io::Error::other("unverified resume operation"))
    }

    pub(in crate::supervisor::session) fn failed_resume(&self) -> bool {
        self.resumed_from.is_some()
            && self
                .attempt()
                .is_ok_and(|r| r.is_some_and(|r| r["state"] == "failed"))
    }

    pub(super) fn previous_attempt(
        &self,
        source: &str,
        hash: Option<&str>,
    ) -> Option<crate::ipc::resume::Existing> {
        if self.resumed_from.as_deref() != Some(source) {
            return None;
        }
        let receipt = self.attempt().ok()??;
        let pending = receipt["state"] == "outcome_unknown";
        if hash.is_some_and(|h| receipt["request_hash"] != h)
            || !pending && (receipt["state"] != "applied" || !self.is_live())
        {
            return None;
        }
        Some(crate::ipc::resume::Existing {
            operation_id: field(&receipt, "operation_id").into(),
            successor: format!("{}/{}", source.split_once('/')?.0, self.id),
            pending,
        })
    }

    pub(in crate::supervisor::session) fn native_ready(&self, meta: &Value) -> bool {
        meta["claude_resume"]["conversation_id"]
            .as_str()
            .is_none_or(|id| self.claude_conversation().is_ok_and(|actual| actual == id))
            && meta["codex_resume"]["thread"].as_str().is_none_or(|id| {
                runtime::read_json(&self.dir.join("observation.json")).is_ok_and(|state| {
                    state["token"] == self.token
                        && state["conversation_id"] == id
                        && state["backend_available"] == true
                        && state["requests_available"] == true
                        && state["primary_changed"] != true
                        && state["side_chat"].is_null()
                })
            })
    }

    pub(in crate::supervisor::session) fn record_ready(&self, meta: &Value) -> io::Result<()> {
        if ordinary_viewer(meta) && meta.get("launch_boot").is_some() {
            runtime::write_json(
                &self.dir.join("ready.json"),
                &json!({
                    "schema":1,"token":self.token,"boot_id":meta["launch_boot"],
                    "conversation":self.reserved_conversation,"at":now()
                }),
            )?;
        }
        Ok(())
    }

    pub(in crate::supervisor::session) fn stop_recorded_or_legacy(&self) -> io::Result<bool> {
        for name in ["stop-pending.json", "stop-intent.json"] {
            let receipt = optional(&self.dir.join(name))?;
            if receipt["token"] == self.token && receipt["schema"] == 1 {
                return Ok(name == "stop-pending.json" || receipt["reason"] == "owner");
            }
        }
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        Ok(meta["token"] == self.token && meta.get("launch_boot").is_none())
    }

    pub(in crate::supervisor::session) fn record_stop(
        &self,
        carry: Option<&str>,
    ) -> io::Result<()> {
        let name = "stop-intent.json";
        if carry.is_some() {
            let prior = optional(&self.dir.join(name))?;
            if !prior.is_null() && (prior["reason"] != "upgrade" || prior["token"] != self.token) {
                return Ok(());
            }
        }
        self.record_intent(
            name,
            if carry.is_some() { "upgrade" } else { "owner" },
            carry,
        )
    }

    pub(in crate::supervisor::session) fn record_intent(
        &self,
        name: &str,
        reason: &str,
        carry: Option<&str>,
    ) -> io::Result<()> {
        runtime::write_json(
            &self.dir.join(name),
            &json!({
                "schema":1,"token":self.token,"boot_id":boot_id(),"reason":reason,"at":now(),"carry":carry
            }),
        )
    }

    pub(in crate::supervisor) fn resume_binding(&self) -> Option<Value> {
        let source = self.resumed_from.as_deref()?;
        let conversation = self.reserved_conversation.as_deref()?;
        self.ordinary_native.then(||
            json!({"instance":self.incarnation(),"agent":self.agent,"source":source,"conversation":conversation}))
    }

    /// A transport or bootstrap timeout says nothing about native readiness.
    pub(in crate::supervisor) fn resume_outcome(
        &self,
        binding: &Value,
    ) -> io::Result<Option<&'static str>> {
        if self.resume_binding().as_ref() != Some(binding) {
            return Err(io::Error::other("resume attempt identity changed"));
        }
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        if meta["token"] != self.token
            || meta["id"] != self.id
            || !ordinary_viewer(&meta)
            || meta["provider"]["name"] != self.agent
            || meta[format!("{}_resume", self.agent)][if self.agent == "codex" {
                "thread"
            } else {
                "conversation_id"
            }] != binding["conversation"]
            || resume_source(&meta) != binding["source"].as_str()
        {
            return Err(io::Error::other("resume receipt lost its session binding"));
        }
        match runtime::read_json(&self.dir.join("ready.json")) {
            Ok(proof)
                if proof["schema"] == 1
                    && proof["token"] == self.token
                    && proof["boot_id"] == meta["launch_boot"]
                    && proof["conversation"] == binding["conversation"] =>
            {
                return Ok(Some("applied"));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(io::Error::other("invalid session readiness receipt")),
        }
        if self.dial().is_ok() && self.native_ready(&meta) {
            self.record_ready(&meta)?;
            return Ok(Some("applied"));
        }
        if let Ok(exit) = self.stopped_exit()
            && (writer_released(&self.dir, &self.token).unwrap_or(false)
                || exit["error"].is_string() && owner_gone(&self.dir, &self.token)?)
        {
            if exit["error"].is_null() {
                let observed = optional(&self.dir.join("observation.json"))?;
                if observed["token"] == self.token
                    && (self.agent == "claude"
                        && observed["claude_start"] == binding["conversation"]
                        || self.agent == "codex"
                            && observed["conversation_id"] == binding["conversation"]
                            && (observed["last_requests_verified"] == true
                                || observed["requests_available"] == true))
                {
                    self.record_ready(&meta)?;
                    return Ok(Some("applied"));
                }
            }
            return Ok(Some("failed"));
        }
        Ok(None)
    }
}
