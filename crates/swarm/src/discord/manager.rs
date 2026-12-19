//! Owner protocol client for a single historical Discord dispatcher binding.
use super::config::{Config, invalid};
use crate::ipc::{Client, field};
use serde_json::{Value, json};
use std::io;
use std::path::Path;

pub(super) const CAPS: &[&str] = &[
    "owner-launch",
    "manager-launch",
    "manager-provenance",
    "semantic-send",
    "message-origin",
];

pub(super) struct Manager {
    cfg: Config,
    discussion: String,
    conversation: String,
    route: Option<super::team_thread::Route>,
    late_route: Value,
}

pub(super) enum ManagerSession {
    Running(Value),
    BoundExited,
    StartupExited(String),
}

impl Manager {
    pub(super) fn new(cfg: &Config) -> io::Result<Self> {
        let route = super::team_thread::Route::configured(cfg)?;
        if cfg.text("mode") != "personal" && route.is_none() {
            return Err(invalid("manager binding requires a linked discussion"));
        }
        let discussion = super::controls::slots::discussion(cfg)?;
        let conversation = format!("discord-teammate-{discussion}");
        let mut manager = Self {
            cfg: cfg.clone(),
            discussion,
            conversation,
            route,
            late_route: Value::Null,
        };
        if super::late_mail::configured(cfg, "codex") {
            manager.late_route = manager
                .mailbox_root()
                .and_then(|root| {
                    crate::supervisor::late_mail_peer::route(
                        &root,
                        Path::new(cfg.text("daemon_socket")),
                    )
                })
                .unwrap_or(Value::Null);
        }
        Ok(manager)
    }

    pub(super) fn channel(&self) -> &str {
        self.route
            .as_ref()
            .map_or(self.cfg.text("dm_channel_id"), |route| &route.thread)
    }
    pub(super) fn guild(&self) -> &str {
        self.route.as_ref().map_or("", |route| &route.guild)
    }

    pub(super) fn supervisor_root(&self) -> io::Result<std::path::PathBuf> {
        let _ = self.dial()?;
        self.mailbox_root()
    }

    pub(super) fn mailbox_root(&self) -> io::Result<std::path::PathBuf> {
        match self.cfg.0["supervisor"]["state_dir"].as_str() {
            Some(root) => std::fs::canonicalize(root),
            None => std::fs::canonicalize(crate::ipc::state_path()?),
        }
    }

    pub(super) fn late_route(&self) -> io::Result<&Value> {
        self.late_route
            .as_object()
            .map(|_| &self.late_route)
            .ok_or_else(|| invalid("late mailbox supervisor route is unproved"))
    }

    pub(super) fn dial(&self) -> io::Result<Client> {
        self.dial_with(Vec::new())
    }

    fn dial_with(&self, mut caps: Vec<&str>) -> io::Result<Client> {
        caps.extend(self.cfg.manager_capabilities());
        let client = if self.cfg.0["discussion_slot"].is_string() {
            crate::supervisor::late_mail_peer::connect_with(
                self.late_route()?,
                &caps,
                std::time::Instant::now() + std::time::Duration::from_secs(2),
            )?
        } else {
            Client::dial(Path::new(self.cfg.text("daemon_socket")), &caps)?
        };
        self.cfg.check_supervisor(&client, &caps)?;
        Ok(client)
    }

    pub(super) fn verify_supervisor(&self) -> io::Result<()> {
        self.dial().map(drop)
    }

    pub(super) fn launch_request(
        &self,
        bridge_socket: &Path,
        auth_file: &Path,
        agent: &str,
    ) -> Value {
        let mut launch = json!({
            "agent": agent,
            "name": self.cfg.text("name"),
            "cwd": self.cfg.text("work_dir"),
            "options": {},
            "env": null,
            "cols":120, "rows":32, "initial_prompt":"",
            "manager":{
                "conversation_id": self.conversation,
                "bridge_socket": bridge_socket, "auth_file": auth_file
            }
        });
        if self.cfg.text("project_access") == "vm" {
            launch["manager"]["native_cli"] = json!(true);
        }
        launch
    }

    fn recovery_client(&self, required: bool) -> io::Result<Client> {
        if self.cfg.0["discussion_slot"].is_string() {
            return self.dial_with(vec![crate::supervisor::manager::RESUME_RECOVERY_CAP]);
        }
        let mut caps = self.cfg.manager_capabilities();
        caps.push(crate::supervisor::manager::RESUME_RECOVERY_CAP);
        let client = Client::dial(Path::new(self.cfg.text("daemon_socket")), &caps)?;
        if !required {
            caps.pop();
        }
        self.cfg.check_supervisor(&client, &caps)?;
        Ok(client)
    }

    pub(super) fn launch(
        &self,
        operation: &str,
        launch: &Value,
        recovery: &Value,
    ) -> io::Result<Value> {
        if launch["manager"]["conversation_id"] != self.conversation
            || self.cfg.0["discussion_slot"].is_string()
                && launch["agent"] != self.cfg.0["discussion_slot"]
        {
            return Err(invalid("manager launch has a different discussion binding"));
        }
        let mut request = json!({"op":"owner_launch", "operation_id":operation, "launch":launch});
        let mut client = if recovery.is_null() {
            self.dial()?
        } else {
            request["manager_resume_recovery"] = recovery.clone();
            self.recovery_client(true)?
        };
        let reply = client.exchange(
            request,
            "launch",
            crate::ipc::launch_timeout(field(launch, "agent")),
        )?;
        self.verify_endpoint(&client, &reply)?;
        let session = &reply["session"];
        if reply["operation_id"] != operation
            || session["role"] != "manager"
            || session["manager_conversation_id"] != self.conversation
            || session["agent"] != launch["agent"]
            || !field(session, "id").starts_with(&format!("{}/", client.endpoint()))
            || session["endpoint_id"] != client.endpoint()
            || session["cwd"] != self.cfg.text("work_dir")
        {
            return Err(invalid("uncorrelated scoped manager launch receipt"));
        }
        Ok(session.clone())
    }

    pub(super) fn can_recover_quota(&self) -> bool {
        let caps = [
            "manager-retire",
            "manager-retire-resume-v1",
            crate::supervisor::manager::QUOTA_RETIRE_CAP,
        ];
        self.dial_with(caps.to_vec()).is_ok()
    }

    pub(super) fn can_replace(&self, cap: &str) -> bool {
        let caps = ["manager-retire", "manager-retire-resume-v1", cap];
        self.dial_with(caps.to_vec()).is_ok()
    }

    pub(super) fn can_retire(&self) -> bool {
        let caps = ["manager-retire", "manager-retire-resume-v1"];
        self.dial_with(caps.to_vec()).is_ok()
    }

    pub(super) fn retirement(&self, checkpoint: &Value, status_only: bool) -> io::Result<String> {
        let request = &checkpoint["request"];
        let mut caps = vec!["manager-retire"];
        if request["replacement"] == crate::supervisor::manager::QUOTA_REPLACEMENT {
            caps.push(crate::supervisor::manager::QUOTA_RETIRE_CAP);
        }
        if request["replacement"] == crate::supervisor::manager::STEERED_REPLACEMENT {
            caps.push(crate::supervisor::manager::STEERED_RETIRE_CAP);
        }
        if request["replacement"] == crate::supervisor::manager::EXITED_REPLACEMENT {
            caps.push(crate::supervisor::manager::EXITED_RETIRE_CAP);
        }
        let mut client = self.dial_with(caps)?;
        let op = if status_only {
            "manager_retire_status"
        } else {
            "manager_retire"
        };
        let session = &request["binding"]["session"];
        let id = &checkpoint["operation_id"];
        let reply = client.request_body(
            json!({"op":op,"body_version":1,
            "session_id":session,"operation_id":id,"manager_retire_request":request}),
            op,
        )?;
        self.verify_endpoint(&client, &reply)?;
        let receipt = &reply["manager_retire"];
        if reply["operation_id"] != *id
            || reply["session_id"] != *session
            || receipt["operation_id"] != *id
        {
            return Err(invalid(
                "manager retirement receipt does not match the checkpoint",
            ));
        }
        let state = field(receipt, "state");
        if !matches!(state, "unknown" | "prepared" | "uncertain" | "retired") {
            return Err(invalid("unconfirmed manager retirement outcome"));
        }
        Ok(state.to_owned())
    }

    pub(super) fn launch_status(&self, operation: &str) -> io::Result<Value> {
        self.launch_status_for(operation, None)
    }

    pub(super) fn launch_status_for(
        &self,
        operation: &str,
        resume: Option<&Value>,
    ) -> io::Result<Value> {
        let mut client = if resume.is_some() {
            self.recovery_client(false)?
        } else {
            self.dial()?
        };
        let mut request = json!({"op":"owner_launch_status", "subject_operation_id":operation});
        let negotiated = client.supports(crate::supervisor::manager::RESUME_RECOVERY_CAP);
        if let Some(launch) = resume.filter(|_| negotiated) {
            request["manager_resume_status"] = launch.clone();
        }
        let reply = client.request_body(request, "owner_launch_status")?;
        self.verify_endpoint(&client, &reply)?;
        if reply["subject_operation_id"] != operation
            || !reply["operation_outcome"].is_object()
            || !reply["operation_outcome"]["manager_resume"].is_null() && !negotiated
        {
            return Err(invalid("uncorrelated scoped manager launch status"));
        }
        Ok(reply["operation_outcome"].clone())
    }

    pub(super) fn session(
        &self,
        id: &str,
        binding: &Value,
        agent: &str,
    ) -> io::Result<ManagerSession> {
        let mut client = self.dial()?;
        let endpoint = client.endpoint().to_owned();
        let rows = client.sessions()?;
        let Some(row) = manager_row(rows, &endpoint, &self.conversation, id)? else {
            // A bound dispatcher absent from a live roster was deleted; its supervisor
            // still has to prove that before any successor starts.
            if !binding.is_null() && binding["session"] == id {
                return Ok(ManagerSession::BoundExited);
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "manager session is missing",
            ));
        };
        if row["endpoint_id"] != endpoint
            || row["role"] != "manager"
            || row["manager_conversation_id"] != self.conversation
            || row["agent"] != agent
            || row["cwd"] != self.cfg.text("work_dir")
            || !valid(field(&row["capabilities"], "session_instance"))
        {
            return Err(invalid(
                "session does not prove the enrolled manager incarnation",
            ));
        }
        let instance = field(&row["capabilities"], "session_instance");
        if !binding.is_null()
            && (binding["session"] != id
                || binding["session_instance"] != instance
                || binding["conversation_id"] != self.conversation
                || binding["provider"] != row["agent"])
        {
            return Err(invalid("manager roster no longer matches its binding"));
        }
        match field(&row["status"], "Process") {
            "running" => Ok(ManagerSession::Running(row)),
            "exited" if binding.is_null() => Ok(ManagerSession::StartupExited(instance.to_owned())),
            "exited" => Ok(ManagerSession::BoundExited),
            _ => Err(invalid(
                "session does not prove the enrolled manager incarnation",
            )),
        }
    }

    pub(super) fn runtime(
        &self,
        session: &str,
        instance: &str,
        launch: &Value,
    ) -> io::Result<Value> {
        self.runtime_on(&mut self.dial()?, session, instance, launch)
    }

    pub(super) fn runtime_on(
        &self,
        client: &mut Client,
        session: &str,
        instance: &str,
        launch: &Value,
    ) -> io::Result<Value> {
        if !valid(instance) || !session.starts_with(&format!("{}/", client.endpoint())) {
            return Err(invalid(
                "manager runtime requires the exact historical supervisor session",
            ));
        }
        let reply = client.request_body(
            json!({
                "op":"manager_runtime", "session_id":session, "body_version":1,
                "manager_runtime_request":{"session_instance":instance}
            }),
            "manager_runtime",
        )?;
        self.verify_endpoint(client, &reply)?;
        let status = &reply["manager_runtime"];
        let binding = &status["binding"];
        if reply["session_id"] != session
            || binding["session"] != session
            || binding["session_instance"] != instance
            || binding["conversation_id"] != self.conversation
            || binding["provider"] != launch["agent"]
            || (status["native_cli"] == true) != (launch["manager"]["native_cli"] == true)
            || status["bridge_socket"] != launch["manager"]["bridge_socket"]
            || status["auth_file"] != launch["manager"]["auth_file"]
            || [
                "native_session_id",
                "native_generation",
                "observation_generation",
                "login_epoch",
            ]
            .iter()
            .any(|key| !valid(field(binding, key)))
            || !status["turn"]["external_input"].is_u64()
        {
            return Err(invalid(
                "manager runtime custody or provenance no longer matches",
            ));
        }
        Ok(status.clone())
    }

    #[cfg(test)]
    pub(super) fn composer(
        &self,
        input: &Value,
        runtime: &Value,
        starting_prompt: &str,
    ) -> io::Result<Value> {
        self.composer_noted(
            input,
            runtime,
            starting_prompt,
            "",
            crate::manager_prompt::rendering_version(&runtime["binding"]),
        )
    }

    pub(super) fn composer_noted(
        &self,
        input: &Value,
        runtime: &Value,
        starting_prompt: &str,
        note: &str,
        rendering_version: u64,
    ) -> io::Result<Value> {
        let binding = &runtime["binding"];
        let actor = field(&input["author"], "id");
        let channel = field(&input["route"], "channel_id");
        if runtime["ready_for_input"] != true
            || runtime["provider_exhausted"] == true
            || runtime["turn"]["externally_steered"] == true
            || !matches!(field(&runtime["turn"], "state"), "idle" | "completed")
            || binding["conversation_id"] != self.conversation
            || input["supervisor_socket"] != self.cfg.text("daemon_socket")
            || if self.guild().is_empty() {
                input["authority"] != "owner_direct" || actor != self.cfg.text("owner_id")
            } else {
                input["authority"] != "team_participant" || !super::config::snowflake(actor)
            }
            || field(&input["route"], "guild_id") != self.guild()
            || channel != self.channel()
        {
            return Err(invalid(
                "manager or source is outside the current personal discussion grant",
            ));
        }
        let nonce = super::manager_nonce(
            &self.discussion,
            &input["operation_id"],
            &input["revision"],
            binding,
            &runtime["turn"]["external_input"],
        )?;
        let text = crate::manager_prompt::render_noted(
            starting_prompt,
            field(input, "text"),
            self.cfg.text("project_access") == "vm",
            rendering_version,
            note,
        )?;
        let mut composer = json!({
            "session": binding["session"], "session_instance": binding["session_instance"],
            "text": text,
            "manager_admission": {
                "binding": binding, "expected_external_input": runtime["turn"]["external_input"],
                "nonce":nonce,
            },
            "origin": {
                "kind":input["authority"], "installation_id":self.cfg.text("installation_id"),
                "request_id":input["operation_id"], "actor_id":actor, "requester_id":actor,
                "channel_id":channel, "message_id":input["route"]["message_id"],
                "discussion_id":self.discussion, "revision":input["revision"],
            }
        });
        if !self.guild().is_empty() {
            composer["origin"]["guild_id"] = json!(self.guild());
        }
        if input["decision_origin"].is_object() {
            composer["origin"]["decision"] = input["decision_origin"].clone();
        }
        if input["voice_origin"].is_object() {
            composer["origin"] = input["voice_origin"].clone();
        }
        Ok(composer)
    }

    pub(super) fn send(&self, operation: &str, composer: &Value) -> io::Result<()> {
        self.send_on(&mut self.dial()?, operation, composer)
    }

    pub(super) fn send_on(
        &self,
        client: &mut Client,
        operation: &str,
        composer: &Value,
    ) -> io::Result<()> {
        if composer["manager_admission"]["binding"]["conversation_id"] != self.conversation {
            return Err(invalid("refusing unbound native manager input"));
        }
        let reply = client.request_body(
            json!({
                "op":"semantic_send", "session_id": composer["session"], "body_version":1,
                "operation_id":operation, "composer_send":composer
            }),
            "ok",
        )?;
        self.verify_endpoint(client, &reply)?;
        if reply["operation_id"] != operation {
            return Err(invalid(
                "uncorrelated scoped manager admission acknowledgement",
            ));
        }
        Ok(())
    }

    pub(super) fn semantic_receipt(&self, operation: &str, session: &str) -> io::Result<Value> {
        let mut client = self.dial()?;
        let reply = client.request_body(
            json!({"op":"semantic_status","session_id":session,"operation_id":operation}),
            "semantic_status",
        )?;
        self.verify_endpoint(&client, &reply)?;
        if reply["operation_id"] != operation {
            return Err(invalid("uncorrelated dispatcher semantic receipt"));
        }
        Ok(reply["semantic_receipt"].clone())
    }

    pub(super) fn input_status(&self, composer: &Value) -> io::Result<Value> {
        let mut client = self.dial()?;
        let admission = &composer["manager_admission"];
        let reply = client.request_body(
            json!({
                "op":"manager_input_status", "session_id":composer["session"], "body_version":1,
                "manager_input_status_request":admission
            }),
            "manager_input_status",
        )?;
        self.verify_endpoint(&client, &reply)?;
        let turn = &reply["manager_input_status"];
        if reply["session_id"] != composer["session"]
            || turn["native_input_id"] != admission["nonce"]
            || !turn["external_input"].is_u64()
            || turn["externally_steered"] == true
        {
            return Err(invalid("uncorrelated manager native input observation"));
        }
        Ok(turn.clone())
    }

    pub(super) fn prove_publication(
        &self,
        composer: &Value,
        tool: &str,
        arguments_hash: &str,
        meta: &Value,
    ) -> io::Result<Value> {
        self.prove_call(composer, tool, arguments_hash, meta, None)
    }

    pub(super) fn prove_mailbox(
        &self,
        composer: &Value,
        arguments_hash: &str,
        meta: &Value,
        deadline: std::time::Instant,
    ) -> io::Result<Value> {
        self.prove_call(
            composer,
            "swarm_mailbox",
            arguments_hash,
            meta,
            Some(deadline),
        )
    }

    fn prove_call(
        &self,
        composer: &Value,
        tool: &str,
        arguments_hash: &str,
        meta: &Value,
        deadline: Option<std::time::Instant>,
    ) -> io::Result<Value> {
        let mut client = if let Some(deadline) = deadline {
            use crate::supervisor::late_mail_peer::{self, CAP};
            let mut caps = self.cfg.manager_capabilities();
            if !caps.contains(&CAP) {
                caps.push(CAP);
            }
            let client = late_mail_peer::connect_with(self.late_route()?, &caps, deadline)?;
            self.cfg.check_supervisor(&client, &caps)?;
            client
        } else {
            self.dial()?
        };
        let admission = &composer["manager_admission"];
        let coordinates = super::provenance::coordinates(&admission["binding"], meta)?;
        let timeout = deadline.map_or(std::time::Duration::from_secs(10), |at| {
            at.saturating_duration_since(std::time::Instant::now())
        });
        if timeout.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let reply = client.exchange(
            json!({
                "op":"manager_resolve_call", "session_id":composer["session"], "body_version":1,
                "manager_call":{"binding":admission["binding"],"tool_name":tool,
                                "arguments_hash":arguments_hash,"host_meta":meta}
            }),
            "manager_resolve_call",
            timeout,
        )?;
        self.verify_endpoint(&client, &reply)?;
        let proof = &reply["manager_call_proof"];
        if reply["session_id"] != composer["session"]
            || proof["main"] != true
            || proof["native_input_id"] != admission["nonce"]
            || !valid(field(proof, "native_turn_id"))
            || proof["native_call_id"] != coordinates.call
            || coordinates
                .turn
                .is_some_and(|turn| proof["native_turn_id"] != turn)
        {
            return Err(invalid(
                "publication is not from the admitted native manager turn",
            ));
        }
        Ok(proof.clone())
    }

    pub(super) fn enrolled_client(&self) -> io::Result<Client> {
        self.dial_with(vec![super::enrolled_worker::CAP])
    }

    pub(super) fn enrolled_read(&self, session: &str, call: &Value) -> io::Result<Value> {
        let mut client = self.enrolled_client()?;
        let reply = client
            .request_body(
                json!({"op":"manager_worker_read","body_version":1,
            "session_id":session,"manager_worker_read":call}),
                "manager_worker_read",
            )
            .map_err(|_| invalid("enrolled native worker result is unavailable"))?;
        self.verify_endpoint(&client, &reply)?;
        let result = &reply["worker_result"];
        if reply["session_id"] != session
            || result["session"] != call["arguments"]["session"]
            || result["session_instance"] != call["arguments"]["session_instance"]
            || !matches!(
                field(result, "state"),
                "pending" | "completed" | "interrupted" | "failed"
            )
        {
            return Err(invalid("uncorrelated enrolled worker result"));
        }
        Ok(result.clone())
    }

    pub(super) fn enrolled_reply_evidence(
        &self,
        session: &str,
        source: &str,
        action: &Value,
    ) -> io::Result<Value> {
        let worker = self.enrolled_worker(session, action, false)?;
        if worker["state"] != "created" {
            return Err(invalid(
                "enrolled worker launch has no exact applied receipt",
            ));
        }
        let mut client = self.enrolled_client()?;
        let reply = client.request_body(json!({"op":"manager_worker_reply_evidence","body_version":1,
            "session_id":session,"manager_worker_reply_evidence":{
                "source_id":source,"worker":worker["session"],"instance":worker["session_instance"],"attempt":worker["attempt_id"]
            }}), "manager_worker_reply_evidence")?;
        self.verify_endpoint(&client, &reply)?;
        let proof = &reply["worker_reply_evidence"];
        if reply["session_id"] != session
            || proof["session"] != worker["session"]
            || proof["session_instance"] != worker["session_instance"]
            || proof["attempt_id"] != worker["attempt_id"]
            || !super::receipt::valid_missing_worker(proof)
        {
            return Err(invalid("uncorrelated enrolled worker reply evidence"));
        }
        Ok(proof.clone())
    }

    pub(super) fn enrolled_send(
        &self,
        client: &mut Client,
        session: &str,
        action: &Value,
        submit: bool,
    ) -> io::Result<Value> {
        let operation = &action["operation_id"];
        let reply = client.exchange(
            json!({
                "op":"manager_worker_send","body_version":1,"session_id":session,
                "operation_id":operation,"manager_worker_send":action,"submit":submit
            }),
            "manager_worker_send",
            std::time::Duration::from_secs(16),
        )?;
        self.verify_endpoint(client, &reply)?;
        let value = &reply["worker_send"];
        let args = &action["arguments"];
        if reply["session_id"] != session || reply["operation_id"] != *operation {
            return Err(invalid("uncorrelated enrolled worker send response"));
        }
        if value["state"] == "pending" {
            return Ok(value.clone());
        }
        if value["operation_id"] != *operation
            || value["session"] != args["session"]
            || value["session_instance"] != args["session_instance"]
            || value["agent"] != "codex"
            || value["origin"] != action["source_anchor"]["composer"]["origin"]
            || !crate::providers::codex_receipt::canonical_thread(field(value, "native_session_id"))
            || !matches!(
                field(value, "state"),
                "native_accepted" | "outcome_unknown" | "rejected"
            )
            || value["state"] == "native_accepted"
                && (!crate::providers::codex_receipt::canonical_thread(field(
                    value,
                    "native_turn_id",
                )) || value["native_input_id"]
                    != crate::providers::codex_receipt::hash(field(action, "operation_id")))
        {
            return Err(invalid(
                "uncorrelated native receipt for enrolled worker send",
            ));
        }
        Ok(value.clone())
    }

    pub(super) fn verify_choice_worker(&self, worker: &Value) -> io::Result<()> {
        if worker.is_null() {
            return Ok(());
        }
        let mut client = self.dial().map_err(io::Error::other)?;
        let rows = client.sessions().map_err(io::Error::other)?;
        let binding = &worker["binding"];
        if binding["Discussion"] != self.conversation
            || !live_choice_worker(client.endpoint(), &rows, binding)
        {
            return Err(invalid("the original worker attempt is no longer active"));
        }
        Ok(())
    }

    pub(super) fn enrolled_send_target<'a>(
        &self,
        actions: &'a Value,
        args: &Value,
    ) -> io::Result<&'a Value> {
        let mut client = self.dial()?;
        let endpoint = client.endpoint().to_owned();
        let row = client
            .sessions()?
            .into_iter()
            .find(|row| {
                row["id"] == args["session"]
                    && row["endpoint_id"] == endpoint
                    && row["worker_discussion"] == self.conversation
            })
            .ok_or_else(|| invalid("missing enrolled Codex worker"))?;
        super::enrolled_worker::send_target(actions, &row, args)
            .ok_or_else(|| invalid("send target is not the exact enrolled Codex worker"))
    }

    pub(super) fn enrolled_roster(&self, actions: &Value, args: &Value) -> io::Result<Value> {
        let fields = args
            .as_object()
            .ok_or_else(|| invalid("invalid enrolled worker roster request"))?;
        if fields
            .keys()
            .any(|name| !matches!(name.as_str(), "limit" | "after_session_id"))
            || !args["after_session_id"].is_null()
                && !args["after_session_id"].as_str().is_some_and(valid)
            || !args["limit"].is_null() && !args["limit"].as_u64().is_some_and(|limit| limit <= 50)
        {
            return Err(invalid("invalid enrolled worker roster page"));
        }
        let limit = args["limit"]
            .as_u64()
            .filter(|limit| *limit > 0)
            .unwrap_or(50) as usize;
        let after = field(args, "after_session_id");
        let mut client = self.dial()?;
        let mut rows = client.sessions()?;
        rows.sort_by(|a, b| field(a, "id").cmp(field(b, "id")));
        let mut workers = Vec::new();
        let mut bytes = 2;
        let mut next = None;
        for row in rows {
            let Some(reference) = actions.as_object().and_then(|actions| {
                actions.values().find(|action| {
                    row["worker_attempt"] == action["operation_id"]
                        && row["agent"] == action["arguments"]["agent"]
                        && row["cwd"] == action["arguments"]["cwd"]
                })
            }) else {
                continue;
            };
            let id = field(&row, "id");
            if id <= after
                || row["endpoint_id"] != client.endpoint()
                || row["role"] != "worker"
                || row["worker_discussion"] != self.conversation
                || !valid(field(&row, "worker_instance"))
            {
                continue;
            }
            let worker = json!({"session":id,"session_instance":row["worker_instance"],"agent":row["agent"],
                    "name":row["name"],"cwd":row["cwd"],"group":row["group"],
                    "tracking":{"action_id":reference["key"],"job_id":reference["key"],"attempt_id":row["worker_attempt"]}});
            let size = serde_json::to_vec(&worker)?.len() + 1;
            if workers.len() >= limit || bytes + size > 8000 {
                next = workers
                    .last()
                    .map(|previous| field(previous, "session").to_owned());
                break;
            }
            bytes += size;
            workers.push(worker);
        }
        let mut page = json!({"workers":workers});
        if let Some(next) = next {
            page["next_session_id"] = json!(next);
        }
        Ok(page)
    }

    pub(super) fn enrolled_worker(
        &self,
        session: &str,
        action: &Value,
        launch: bool,
    ) -> io::Result<Value> {
        let id = field(action, "operation_id");
        if launch {
            let mut client = self.enrolled_client()?;
            if let Ok(reply) = client.exchange(
                json!({"op":"manager_worker_action","body_version":1,
                "operation_id":id,"session_id":session,"manager_worker_action":action}),
                "launch",
                crate::ipc::launch_timeout(field(&action["arguments"], "agent")),
            ) {
                self.verify_endpoint(&client, &reply)?;
                if reply["operation_id"] != id {
                    return Err(invalid("uncorrelated enrolled worker response"));
                }
            }
        }
        let mut result = json!({"action_id":action["key"],"state":"outcome_unknown"});
        let status = self.launch_status(id)?;
        if status["state"] != "applied" {
            return Ok(result);
        }
        let id = &status["session_id"];
        let mut client = self.dial()?;
        let child = client
            .sessions()?
            .into_iter()
            .find(|row| {
                row["id"] == *id
                    && row["endpoint_id"] == client.endpoint()
                    && row["role"] == "worker"
                    && row["worker_discussion"] == self.conversation
                    && row["worker_attempt"] == action["operation_id"]
                    && row["agent"] == action["arguments"]["agent"]
                    && row["cwd"] == action["arguments"]["cwd"]
                    && valid(field(row, "worker_instance"))
            })
            .ok_or_else(|| invalid("enrolled worker receipt no longer matches its scope"))?;
        result["state"] = json!("created");
        result["session"] = child["id"].clone();
        result["session_instance"] = child["worker_instance"].clone();
        result["job_id"] = action["key"].clone();
        result["attempt_id"] = action["operation_id"].clone();
        Ok(result)
    }

    fn verify_endpoint(&self, client: &Client, reply: &Value) -> io::Result<()> {
        if reply["endpoint_id"] != client.endpoint() {
            return Err(invalid("uncorrelated historical supervisor response"));
        }
        Ok(())
    }
}

pub(crate) fn live_choice_worker(endpoint: &str, rows: &[Value], binding: &Value) -> bool {
    let mut matching = rows.iter().filter(|row| row["id"] == binding["Session"]);
    let Some(row) = matching.next() else {
        return false;
    };
    matching.next().is_none()
        && field(binding, "Session").starts_with(&format!("{endpoint}/"))
        && row["endpoint_id"] == endpoint
        && row["role"] == "worker"
        && row["status"]["Process"] == "running"
        && row["roster_hidden"] != true
        && field(row, "superseded_by").is_empty()
        && ["Discussion", "Instance", "Attempt", "Agent"]
            .iter()
            .all(|key| valid(field(binding, key)))
        && row["worker_discussion"] == binding["Discussion"]
        && row["worker_instance"] == binding["Instance"]
        && row["worker_attempt"] == binding["Attempt"]
        && row["agent"] == binding["Agent"]
}

fn manager_row(
    rows: Vec<Value>,
    endpoint: &str,
    conversation: &str,
    id: &str,
) -> io::Result<Option<Value>> {
    if !id
        .split_once('/')
        .is_some_and(|(owner, local)| owner == endpoint && valid(local))
    {
        return Err(invalid("manager session belongs to a different supervisor"));
    }
    let mut found = None;
    for row in rows {
        if row["id"] == id {
            if found.replace(row).is_some() {
                return Err(invalid("duplicate manager session in supervisor roster"));
            }
        } else if row["role"] == "manager"
            && row["manager_conversation_id"] == conversation
            && row["status"]["Process"] != "exited"
        {
            return Err(invalid("another dispatcher claims this discussion"));
        }
    }
    Ok(found)
}

fn valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::runtime;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[test]
    fn manager_recovery_rejects_ambiguous_or_foreign_roster_evidence() {
        let row = json!({"id":"ep/live","role":"manager","manager_conversation_id":"a",
            "status":{"Process":"running"}});
        let lookup = |rows| manager_row(rows, "ep", "a", "ep/live");
        assert!(manager_row(vec![], "ep", "a", "other/live").is_err());
        assert!(lookup(vec![row.clone(), row.clone()]).is_err());
        let mut old = row.clone();
        old["id"] = json!("ep/old");
        assert!(lookup(vec![old.clone()]).is_err());
        assert!(lookup(vec![row.clone(), old.clone()]).is_err());
        old["status"]["Process"] = json!("exited");
        assert_eq!(lookup(vec![old, row.clone()]).unwrap(), Some(row));
    }

    struct OwnedFixture {
        child: Child,
        root: std::path::PathBuf,
        socket: std::path::PathBuf,
    }

    impl Drop for OwnedFixture {
        fn drop(&mut self) {
            if let Ok(mut client) = Client::dial(&self.socket, &[])
                && let Ok(rows) = client.sessions()
            {
                for row in rows {
                    let id = field(&row, "id");
                    let _ = client.request("kill", Some(id), "ok");
                }
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct FixtureAudience {
        source: Value,
        posts: std::cell::RefCell<Vec<(String, String)>>,
        file_ack: std::cell::RefCell<Value>,
        forwarded_revocation: Option<std::path::PathBuf>,
        source_deletion: Option<std::path::PathBuf>,
    }

    impl super::super::dispatcher::Audience for FixtureAudience {
        fn current(&self, _cfg: &Config, id: &str) -> io::Result<Option<Value>> {
            if self
                .source_deletion
                .as_ref()
                .is_some_and(|marker| marker.is_file())
            {
                return Ok(None);
            }
            Ok((self.source["id"] == id).then(|| {
                let mut source = self.source.clone();
                if self
                    .forwarded_revocation
                    .as_ref()
                    .is_some_and(|marker| marker.is_file())
                {
                    source["message_snapshots"][0]["message"]["content"] =
                        json!("Changed forwarded content");
                }
                source
            }))
        }

        fn verify(&self, cfg: &Config) -> io::Result<()> {
            assert_eq!(cfg.text("dm_channel_id"), "400");
            Ok(())
        }

        fn post(
            &self,
            cfg: &Config,
            nonce: &str,
            text: &str,
            recipient: Option<&str>,
            files: &[crate::supervisor::mail_files::Captured],
        ) -> super::super::rest::Post {
            assert!(recipient.is_none());
            self.posts.borrow_mut().push((nonce.into(), text.into()));
            if text == super::super::receipt::UNVERIFIED_REPLY
                && std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_MISSING_REPLY").is_some()
            {
                return super::super::rest::Post::Unconfirmed;
            }
            let mut receipt = json!({
                "id":(401 + self.posts.borrow().len()).to_string(),
                "channel_id":cfg.text("dm_channel_id"),"author":{"id":"200","bot":true},
                "nonce":nonce,"content":text
            });
            if !files.is_empty() {
                assert_eq!(files.len(), 2);
                assert_eq!(files[0].data, b"source,result\nfixture,ok\n");
                assert_eq!(files[1].data, b"%PDF-1.7\n");
                receipt["attachments"] =
                    json!(files.iter().enumerate().map(|(i, file)| json!({
                    "id":format!("42{i}"),"filename":file.file.name,"size":file.file.size
                })).collect::<Vec<_>>());
                self.file_ack.replace(receipt);
                return super::super::rest::Post::Unconfirmed;
            }
            super::super::rest::Post::Acknowledged(receipt)
        }
    }

    #[test]
    #[ignore = "requires the guarded installed-Claude loopback fixture"]
    fn installed_claude_manager_producer() {
        let root = std::path::PathBuf::from(
            std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_ROOT").unwrap(),
        );
        let place = root.join("s/discord");
        let cfg = super::super::config::Place::for_supervisor(&root.join("s"))
            .unwrap()
            .load()
            .unwrap();
        let fault = std::env::var("SWARM_CLAUDE_MANAGER_FIXTURE_PROJECT_FAULT").unwrap_or_default();
        if fault == "before" {
            assert!(
                super::super::dispatcher::Dispatcher::open(&cfg, &place)
                    .unwrap()
                    .is_err()
            );
            let legacy = Client::dial(Path::new(cfg.text("daemon_socket")), CAPS).unwrap();
            assert!(!legacy.supports("manager-launch"));
            assert!(!root.join(".fixture-provider-executed").is_file());
            return;
        }
        let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &place)
            .unwrap()
            .expect("Claude owner supervisor capability");
        let mut inbox = super::super::receipt::Inbox::open(&place, &cfg).unwrap();
        let forwarded = std::env::var("SWARM_CLAUDE_MANAGER_FIXTURE_FORWARDED").unwrap_or_default();
        let mut source = json!({"id":"401","channel_id":"400","author":{"id":"300","bot":false},
            "type":0,"content":"Use the approved publish tool with the bounded answer.","attachments":[]});
        if !forwarded.is_empty() {
            source["content"] = json!("");
            source["message_reference"] = json!({"type":1,"channel_id":"901","message_id":"991"});
            source["message_snapshots"] = json!([{"message":{"content":"Visible forwarded fixture quote","attachments":[{
                "id":"421","filename":"data.csv","size":8,
                "url":"https://cdn.discordapp.com/attachments/400/421/data.csv?sig=fixture"
            }]}}]);
            let files = super::super::received_files::fixture_capture_bytes(
                &place,
                &source,
                "400",
                b"a,b\n1,2\n",
            )
            .unwrap();
            assert_eq!(files[0]["forwarded"], true);
        }
        inbox.checkpoint("400").unwrap();
        let api = FixtureAudience {
            source: source.clone(),
            posts: Default::default(),
            file_ack: Default::default(),
            forwarded_revocation: (forwarded == "revoked")
                .then(|| root.join(".fixture-hide-forward")),
            source_deletion: (std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_DELETED").is_some()
                || std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_SEND_REVOKED").is_some()
                || std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_REPLACED_ISSUER").is_some())
            .then(|| root.join(".fixture-enrolled-deleted")),
        };
        let _send_guard = std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_CODEX_SEND").map(|_| {
            if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_SEND_REVOKED").is_none() {
                dispatcher.lose_enrolled_ack.set(true);
            }
            let scope = dispatcher.scope(&cfg);
            let source = source.clone();
            let after_preflight = std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_SEND_REVOKED")
                .map(|_| root.join(".fixture-enrolled-deleted"));
            let service = super::super::enrolled_worker::authority::Service::bind(
                &scope,
                cfg.clone(),
                move |cfg, inbox, anchor| {
                    let api = FixtureAudience {
                        source: source.clone(),
                        posts: Default::default(),
                        file_ack: Default::default(),
                        forwarded_revocation: None,
                        source_deletion: after_preflight.clone(),
                    };
                    if let Some(marker) = &after_preflight {
                        std::fs::write(marker, b"late authority refusal")?;
                    }
                    super::super::dispatcher::enrolled_source(cfg, inbox, &api, anchor)
                },
            )
            .unwrap();
            dispatcher.send_issuer.replace(service.issuer().clone());
            service
        });
        let launch = dispatcher.scope(&cfg)["launch"].clone();
        let operation = format!("launch:{}:{:032x}", crate::ipc::spawn::now_ms(), 1);
        if cfg.text("project_access") == "vm" {
            let mut legacy = Client::dial(Path::new(cfg.text("daemon_socket")), CAPS).unwrap();
            let denied = legacy
                .request_body(
                    json!({"op":"owner_launch","operation_id":operation,
                "launch":launch}),
                    "launch",
                )
                .unwrap_err();
            assert!(denied.to_string().contains("manager-native-cli"));
            assert!(legacy.sessions().unwrap().is_empty());
        }
        inbox
            .set_manager(json!({"generation":1,"launch_operation":operation,"launch":launch}))
            .unwrap();
        let manager = Manager::new(&cfg).unwrap();
        let ready_within = if cfg.text("manager_cli") == "codex" {
            60
        } else {
            15
        };
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(ready_within);
        let runtime = loop {
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            let session = field(inbox.manager(), "session");
            let instance = field(&inbox.manager()["binding"], "session_instance");
            if let Ok(status) = manager.runtime(session, instance, &launch)
                && status["ready_for_input"] == true
            {
                break status;
            }
            assert!(
                std::time::Instant::now() < limit,
                "Claude native composer did not become ready"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let session = field(&runtime["binding"], "session");
        let instance = field(&runtime["binding"], "session_instance");
        if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_FAILOVER").is_some() {
            installed_claude_failover(&root, &cfg, &dispatcher, inbox, &api, &source, session);
            return;
        }
        if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_VM_REVOKED").is_some() {
            let local = session.rsplit('/').next().unwrap();
            let data = runtime::read_json(&root.join("s/rust-v1").join(local).join("session.json"))
                .unwrap();
            let scope = &data["manager"];
            assert!(crate::discord::verify_manager_vm_scope(scope, Some(&root.join("s"))).is_ok());
            fs::remove_file(place.join(".rust-vm-manager-grant-v1.json")).unwrap();
            assert!(crate::discord::verify_manager_vm_scope(scope, Some(&root.join("s"))).is_err());
            assert!(manager.runtime(session, instance, &launch).is_err());
            inbox.admit(&source).unwrap().unwrap();
            assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
            assert!(inbox.manager()["input"].is_null());
            assert!(api.posts.borrow().is_empty());
            return;
        }
        if fault == "after" {
            let config = root.join("work/.claude");
            runtime::private_dir(&config).unwrap();
            runtime::write_json(
                &config.join("settings.local.json"),
                &json!({"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:3"}}),
            )
            .unwrap();
            assert!(manager.runtime(session, instance, &launch).is_err());
            inbox.admit(&source).unwrap().unwrap();
            assert!(dispatcher.tick(&cfg, &mut inbox, &api).is_err());
            assert!(inbox.manager()["input"].is_null());
            assert!(api.posts.borrow().is_empty());
            let local = session.rsplit('/').next().unwrap();
            let evidence = runtime::read_json(
                &root
                    .join("s/rust-v1")
                    .join(local)
                    .join("manager-proof.json"),
            )
            .unwrap();
            assert_eq!(evidence["evidence"]["observed_turn"], false);
            assert_eq!(evidence["evidence"]["prepared"], json!({}));
            return;
        }
        let mut terminal = Client::dial(Path::new(cfg.text("daemon_socket")), &["attach"]).unwrap();
        let lease = terminal.request("attach", Some(session), "lease").unwrap();
        let snapshot_len = lease["snapshot_len"].as_u64().unwrap() as usize;
        terminal.take_snapshot(snapshot_len).unwrap();
        assert_eq!(
            manager.runtime(session, instance, &launch).unwrap()["ready_for_input"],
            false
        );
        inbox.admit(&source).unwrap().unwrap();
        dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
        assert!(inbox.manager()["input"].is_null());
        drop(terminal);
        let credentials = root.join("h/.claude.json");
        let original = runtime::read_json(&credentials).unwrap();
        let mut changed = original.clone();
        changed["oauthAccount"]["organizationUuid"] = json!("different-org");
        let home = credentials.parent().unwrap();
        let permissions = fs::metadata(home).unwrap().permissions();
        // Hold the synthetic account in place while native Claude can refresh its settings.
        fs::set_permissions(home, fs::Permissions::from_mode(0o500)).unwrap();
        let mismatched = (|| -> io::Result<Value> {
            let mut file = OpenOptions::new().write(true).open(&credentials)?;
            file.set_permissions(fs::Permissions::from_mode(0o400))?;
            file.set_len(0)?;
            serde_json::to_writer(&mut file, &changed)?;
            file.sync_data()?;
            manager.runtime(session, instance, &launch)
        })();
        fs::set_permissions(home, permissions).unwrap();
        runtime::write_json(&credentials, &original).unwrap();
        assert!(
            mismatched
                .unwrap_err()
                .to_string()
                .contains("account custody changed"),
            "manager did not specifically refuse the changed OAuth organization"
        );
        let round = if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_CODEX").is_some() {
            crate::ipc::launch_timeout("codex") + std::time::Duration::from_secs(25)
        } else {
            std::time::Duration::from_secs(35)
        };
        let limit = std::time::Instant::now() + round;
        loop {
            dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
            if root.join(".fixture-enrolled-deleted-checked").is_file() {
                assert!(api.posts.borrow().is_empty());
                assert_eq!(
                    manager
                        .dial()
                        .unwrap()
                        .sessions()
                        .unwrap()
                        .iter()
                        .filter(|row| row["role"] == "worker")
                        .count(),
                    1
                );
                return;
            }
            if forwarded == "revoked" && root.join(".fixture-forwarded-checked").is_file() {
                assert!(api.posts.borrow().is_empty());
                return;
            }
            if !api.posts.borrow().is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < limit,
                "Claude publication unavailable: {}, native {:?}",
                inbox.manager(),
                Manager::new(&cfg).unwrap().runtime(
                    field(inbox.manager(), "session"),
                    field(&inbox.manager()["binding"], "session_instance"),
                    &inbox.manager()["launch"]
                )
            );
            std::thread::sleep(std::time::Duration::from_millis(65));
        }
        let posts = api.posts.borrow();
        assert_eq!(posts.len(), 1);
        if _send_guard.is_some() {
            assert!(
                !dispatcher.lose_enrolled_ack.get(),
                "native receipt loss arm not exercised"
            );
        }
        assert_eq!(
            posts[0].1,
            if forwarded.is_empty() {
                "Bounded native Claude reply."
            } else {
                "Read the pinned forwarded file."
            }
        );
        let entry = inbox.publication(&posts[0].0);
        assert_eq!(entry["rest_acknowledged"], true);
        assert_eq!(entry["proof"]["binding"]["provider"], "claude");
        assert_eq!(
            entry["proof"]["native_call_id"],
            "toolu_fixture_swarm_publish"
        );
        drop(posts);
        if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_MISSING_REPLY").is_some() {
            installed_codex_worker_missing_reply(
                &root,
                &cfg,
                &place,
                &dispatcher,
                &manager,
                inbox,
                &api,
            );
            return;
        }
        if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_ENROLLED").is_some() {
            assert_eq!(runtime["native_cli"], false);
            let rows = manager.dial().unwrap().sessions().unwrap();
            let workers: Vec<_> = rows.iter().filter(|row| row["role"] == "worker").collect();
            assert_eq!(workers.len(), 1);
            assert_eq!(workers[0]["cwd"], json!(root.join("approved")));
            assert_eq!(
                workers[0]["name"],
                format!("DSP-{}", field(workers[0], "agent"))
            );
            let local = field(workers[0], "id").rsplit('/').next().unwrap();
            let metadata =
                runtime::read_json(&root.join("s/rust-v1").join(local).join("session.json"))
                    .unwrap();
            assert_eq!(metadata["mailbox"]["structured"], true);
        }
        if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_VM").is_some() {
            assert_eq!(runtime["native_cli"], true);
            let worker = manager
                .dial()
                .unwrap()
                .sessions()
                .unwrap()
                .into_iter()
                .find(|row| row["role"] == "worker" && row["cwd"] == json!(root.join("child")))
                .unwrap();
            assert_eq!(worker["name"], "DSP-claude");
            assert_eq!(
                worker["worker_discussion"],
                runtime["binding"]["conversation_id"]
            );
            assert!(
                worker["worker_attempt"]
                    .as_str()
                    .is_some_and(|attempt| attempt.starts_with("launch:"))
            );
            if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_WORKTREE").is_some() {
                let binary = std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_BINARY").unwrap();
                let local = field(&worker, "id").rsplit('/').next().unwrap();
                let meta =
                    runtime::read_json(&root.join("s/rust-v1").join(local).join("session.json"))
                        .unwrap();
                let checkout = Path::new(field(&meta["checkout"], "path"));
                assert!(checkout.is_dir() && checkout != root.join("child"));
                let file = checkout.join("result.csv");
                fs::write(&file, "scope,result\nworker,ok\n").unwrap();
                let note = Command::new(binary)
                    .env(crate::teammate::SOCKET_ENV, cfg.text("daemon_socket"))
                    .env(
                        crate::teammate::PROOF_ENV,
                        crate::supervisor::mail::proof(field(&meta, "token"), "worker"),
                    )
                    .env("SWARM_SESSION_ID", local)
                    .args(["teammate", "message", "--kind", "complete", "--file"])
                    .arg(&file)
                    .output()
                    .unwrap();
                assert!(
                    note.status.success(),
                    "{}",
                    String::from_utf8_lossy(&note.stderr)
                );
                let note: Value = serde_json::from_slice(&note.stdout).unwrap();
                assert_eq!(note["files"][0]["name"], "result.csv");
                assert_eq!(note["files"][0]["size"], 23);
            }
        }

        if std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_PARK").is_some() {
            let binary = std::env::var_os("SWARM_CLAUDE_MANAGER_FIXTURE_BINARY").unwrap();
            let local = session.rsplit('/').next().unwrap();
            let state = root.join("s/rust-v1");
            let manager_meta = runtime::read_json(&state.join(local).join("session.json")).unwrap();
            let task = root.join("work/fixture-delegation.md");
            fs::write(
                &task,
                "Perform the bounded fixture task and await owner observation.",
            )
            .unwrap();
            // The synthetic owner establishes a prior association without granting
            // the restricted Claude manager an ambient VM shell credential.
            let launch = Command::new(&binary)
                .env("SWARM_SESSION_ID", local)
                .env(
                    "SWARM_DISPATCHER_SPAWN_PROOF",
                    crate::supervisor::mail::proof(field(&manager_meta, "token"), "spawn"),
                )
                .arg("spawn")
                .args(["--cli", "claude", "--worktree=false", "--delegate"])
                .arg(&task)
                .args(["--dir", cfg.text("work_dir")])
                .output()
                .unwrap();
            assert!(
                launch.status.success(),
                "{}",
                String::from_utf8_lossy(&launch.stderr)
            );
            let worker = String::from_utf8(launch.stdout).unwrap().trim().to_owned();
            let worker_local = worker.rsplit('/').next().unwrap();
            fs::write(root.join(".fixture-release-turn"), "").unwrap();
            let deadline = Instant::now() + Duration::from_secs(18);
            loop {
                dispatcher.fixture_idle_elapsed();
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                let retire = &inbox.manager()["retirement"];
                if !retire.is_null() && manager.retirement(retire, true).unwrap() == "retired" {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "Claude did not park: {}, status {:?}",
                    inbox.manager(),
                    manager.runtime(session, instance, &inbox.manager()["launch"])
                );
                std::thread::sleep(Duration::from_millis(40));
            }
            assert!(
                manager
                    .dial()
                    .unwrap()
                    .sessions()
                    .unwrap()
                    .iter()
                    .any(|row| row["id"] == worker && row["status"]["Process"] == "running")
            );
            drop(dispatcher);
            let worker_meta =
                runtime::read_json(&state.join(worker_local).join("session.json")).unwrap();
            let note = Command::new(&binary)
                .env(crate::teammate::SOCKET_ENV, cfg.text("daemon_socket"))
                .env(
                    crate::teammate::PROOF_ENV,
                    crate::supervisor::mail::proof(field(&worker_meta, "token"), "worker"),
                )
                .env("SWARM_SESSION_ID", worker_local)
                .args([
                    "teammate",
                    "message",
                    "--kind",
                    "complete",
                    "--text",
                    "Fixture worker retained across parking.",
                ])
                .output()
                .unwrap();
            assert!(
                note.status.success(),
                "{}",
                String::from_utf8_lossy(&note.stderr)
            );
            let note: Value = serde_json::from_slice(&note.stdout).unwrap();
            assert_eq!(note["state"], "queued");
            let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &place)
                .unwrap()
                .unwrap();
            let mut inbox = super::super::receipt::Inbox::open(&place, &cfg).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while api.posts.borrow().len() < 2 {
                dispatcher.tick(&cfg, &mut inbox, &api).unwrap();
                assert!(
                    Instant::now() < deadline,
                    "Claude did not resume and publish its original worker's note: {}",
                    inbox.manager()
                );
                std::thread::sleep(Duration::from_millis(45));
            }
            let posts = api.posts.borrow();
            assert_eq!(posts.len(), 2);
            assert_eq!(posts[1].1, "Restored worker note reached Claude.");
            let reply = inbox.publication(&posts[1].0);
            assert_eq!(reply["rest_acknowledged"], true);
            assert_eq!(
                reply["proof"]["binding"]["native_session_id"],
                runtime["binding"]["native_session_id"]
            );
            assert_ne!(
                reply["proof"]["binding"]["session_instance"],
                runtime["binding"]["session_instance"]
            );
            assert_eq!(inbox.manager()["generation"], 2);
        }
    }

    /// An exhausted Claude dispatcher fails over to Codex and replays its accepted input once.
    fn installed_claude_failover(
        root: &Path,
        cfg: &Config,
        dispatcher: &super::super::dispatcher::Dispatcher,
        mut inbox: super::super::receipt::Inbox,
        api: &FixtureAudience,
        source: &Value,
        session: &str,
    ) {
        inbox.admit(source).unwrap().unwrap();
        let observation = root
            .join("s/rust-v1")
            .join(session.rsplit('/').next().unwrap())
            .join("observation.json");
        // Record the order in which the connector and the shim saw each fact.
        let mut events: Vec<Value> = Vec::new();
        let mut note = |kind: &str, detail: Value| {
            if !events.iter().any(|event| event["kind"] == kind) {
                events.push(json!({"kind":kind,"at":crate::ipc::spawn::now_ms(),"detail":detail}));
            }
        };
        let limit = Instant::now() + Duration::from_secs(200);
        let mut errors = Vec::new();
        loop {
            if let Err(error) = dispatcher.tick(cfg, &mut inbox, api) {
                let error = error.to_string();
                if !errors.contains(&error) {
                    note(&format!("error:{error}"), Value::Null);
                    errors.push(error);
                }
            }
            let manager = inbox.manager().clone();
            let row = inbox.message("401").clone();
            // The predecessor's own view: a closed turn reported before its exhaustion is
            // the window in which a connector could settle the input as answered.
            if manager["generation"] == 1
                && let Ok(status) = Manager::new(cfg).unwrap().runtime(
                    session,
                    field(&manager["binding"], "session_instance"),
                    &manager["launch"],
                )
            {
                if status["provider_exhausted"] == true {
                    note("runtime_exhausted", status["turn"].clone());
                } else if status["turn"]["state"] == "completed" && !manager["input"].is_null() {
                    note("runtime_completed_unexhausted", status["turn"].clone());
                }
            }
            if let Ok(observed) = runtime::read_json(&observation)
                && observed["status"]["Failure"].is_string()
            {
                note("stop_failure_observed", observed["status"].clone());
            }
            if manager["input"]["turn_id"].is_string() {
                note("input_turn_settled", manager["input"]["turn_id"].clone());
            }
            if !row["native_completion"].is_null() {
                note("input_retired_completed", row["native_completion"].clone());
            }
            if !manager["retirement"].is_null() {
                note(
                    "retirement_checkpointed",
                    manager["retirement"]["request"]["replacement"].clone(),
                );
            }
            if manager["generation"] == 2 {
                note("successor_generation", manager["launch"]["agent"].clone());
            }
            if manager["handoff"].is_object() {
                note("handoff_recorded", manager["handoff"].clone());
            }
            if !row["replayed_from"].is_null() {
                note("replayed", row["replayed_from"].clone());
            }
            if !api.posts.borrow().is_empty() {
                break;
            }
            assert!(
                Instant::now() < limit,
                "failover unavailable: {events:?}, manager {manager}, row {row}"
            );
            std::thread::sleep(Duration::from_millis(65));
        }
        let (primary, fallback) = (cfg.text("manager_cli"), cfg.text("manager_fallback"));
        let posts = api.posts.borrow().clone();
        let manager = inbox.manager().clone();
        let row = inbox.message("401").clone();
        eprintln!("failover ordering: {}", json!(events));
        runtime::write_json(
            &root.join(".fixture-failover.json"),
            &json!({"events":events,"manager":manager,"row":row,"posts":posts}),
        )
        .unwrap();
        assert_eq!(posts.len(), 1);
        let reply = if fallback == "codex" {
            "Codex"
        } else {
            "Claude"
        };
        assert_eq!(posts[0].1, format!("Bounded native {reply} reply."));
        assert_eq!(
            inbox.publication(&posts[0].0)["proof"]["binding"]["provider"],
            fallback
        );
        assert_eq!(manager["generation"], 2);
        assert_eq!(manager["launch"]["agent"], fallback);
        assert_eq!(manager["manager_cli"], primary);
        assert_eq!(
            manager["history"][0]["replacement"],
            crate::supervisor::manager::QUOTA_REPLACEMENT
        );
        assert_eq!(manager["history"][0]["binding"]["provider"], primary);
        assert!(row["replayed_from"].is_object(), "{row}");
        assert!(row["native_completion"].is_null() || row["state"] != "accepted");
    }

    fn installed_codex_worker_missing_reply(
        root: &Path,
        cfg: &Config,
        place: &Path,
        dispatcher: &super::super::dispatcher::Dispatcher,
        manager: &Manager,
        mut inbox: super::super::receipt::Inbox,
        api: &FixtureAudience,
    ) {
        use super::super::receipt::{Inbox, Observation, UNVERIFIED_REPLY};
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(10);
        while !inbox.manager()["input"].is_null() || !root.join(".fixture-worker-running").is_file()
        {
            dispatcher.tick(cfg, &mut inbox, api).unwrap();
            assert!(
                Instant::now() < deadline,
                "enrolled opening turn did not start or parent did not finish"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let ledger = runtime::read_json(&place.join("rust-text-v1.json")).unwrap();
        let saved = &ledger["messages"]["401"]["native_completion"]["proof"];
        let action = saved["quiet"]["worker_actions"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap();
        let parent = field(&saved["binding"], "session");
        let receipt = manager.enrolled_worker(parent, action, false).unwrap();
        let session = field(&receipt, "session");
        let worker_dir = root
            .join("s/rust-v1")
            .join(session.rsplit('/').next().unwrap());
        let metadata = runtime::read_json(&worker_dir.join("session.json")).unwrap();
        let profile = runtime::read_json(&worker_dir.join("codex-profile.json")).unwrap();
        let native = runtime::read_json(&worker_dir.join("observation.json")).unwrap();
        assert!(
            manager
                .enrolled_reply_evidence(parent, "401", action)
                .is_err()
        );
        let mut terminal = Client::dial(Path::new(cfg.text("daemon_socket")), &["attach"]).unwrap();
        let lease = terminal.request("attach", Some(session), "lease").unwrap();
        terminal
            .take_snapshot(lease["snapshot_len"].as_u64().unwrap() as usize)
            .unwrap();
        crate::ipc::wire::write_frame(&mut terminal.stream(), runtime::DATA_IN, b"\x1b").unwrap();
        drop(terminal);
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let observed = crate::providers::codex_continuity::worker_turn(
                Path::new(field(&profile["profile"], "native_home")),
                Path::new(field(&metadata, "cwd")),
                field(&native, "conversation_id"),
                field(&metadata["mailbox"], "prompt_hash"),
                None,
                256,
                true,
            );
            if observed.as_ref().is_ok_and(|proof| {
                proof
                    .as_ref()
                    .is_some_and(|row| row["state"] == "interrupted")
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the real worker did not record its aborted opening turn: {observed:?}"
            );
            std::thread::sleep(Duration::from_millis(35));
        }
        manager
            .dial()
            .unwrap()
            .request("kill", Some(session), "ok")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let proof = loop {
            let proof = manager.enrolled_reply_evidence(parent, "401", action);
            if let Ok(proof) = proof {
                break proof;
            }
            assert!(
                Instant::now() < deadline,
                "the bound supervisor could not prove the native worker's exit: {proof:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(proof["state"], "interrupted");
        let first = (saved["quiet"]["admitted_at"].as_u64().unwrap() + 30_000)
            .max(saved["completed_at"].as_u64().unwrap());
        dispatcher.fixture_reply_clock(Some(first));
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert_eq!(api.posts.borrow().len(), 1);
        dispatcher.fixture_idle_elapsed();
        dispatcher.fixture_reply_clock(Some(first + 119_999));
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert!(inbox.manager()["retirement"].is_null());
        assert_eq!(api.posts.borrow().len(), 1);
        dispatcher.fixture_reply_clock(Some(first + 120_000));
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert_eq!(api.posts.borrow().len(), 2);
        let (nonce, body) = api.posts.borrow()[1].clone();
        assert_eq!(body, UNVERIFIED_REPLY);
        assert_eq!(inbox.publication(&nonce)["state"], "uncertain");
        drop(inbox);
        let mut inbox = Inbox::open(place, cfg).unwrap();
        let mut echo = json!({"id":"403","channel_id":"401","author":{"id":"200","bot":true},
            "nonce":nonce,"content":UNVERIFIED_REPLY});
        assert!(!inbox.observe(&echo, Observation::Gateway).unwrap());
        echo["channel_id"] = json!("400");
        assert!(inbox.observe(&echo, Observation::Gateway).unwrap());
        dispatcher.fixture_reply_clock(Some(first + 120_001));
        dispatcher.tick(cfg, &mut inbox, api).unwrap();
        assert_eq!(api.posts.borrow().len(), 2);
        assert!(inbox.manager()["input"].is_null());
        assert!(inbox.manager()["retirement"].is_object());
        dispatcher.fixture_reply_clock(None);
    }

    fn dispatcher_input_routes(
        binary: &std::ffi::OsStr,
        fixture: &OwnedFixture,
        manager: &Manager,
        id: &str,
        instance: &str,
        rust: bool,
    ) {
        let cli = |args: &[&str]| {
            let output = Command::new(binary)
                .env_clear()
                .env("HOME", &fixture.root)
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", fixture.root.join("bin").display()),
                )
                .env("SWARM_DAEMON_STATE", fixture.root.join("state"))
                .env("SWARM_DAEMON_SOCK", &fixture.socket)
                .args(args)
                .output()
                .unwrap();
            (
                output.status.code().unwrap(),
                String::from_utf8(output.stdout).unwrap(),
                String::from_utf8(output.stderr).unwrap(),
            )
        };
        let state = fixture.root.join("state");
        let session_dir = if rust { state.join("rust-v1") } else { state };
        let local = id.split_once('/').unwrap().1;
        let marker = session_dir.join(local).join("direct-input-unresolved.json");
        let route = "use Discord or a bound worker note (swarm teammate message) to contact this dispatcher, or attach for manual input";
        for flags in [
            &["--text", "refused text"][..],
            &["--text", "refused draft", "--no-submit"],
        ] {
            let mut args = vec!["send", id];
            args.extend_from_slice(flags);
            assert_eq!(
                cli(&args),
                (1, String::new(), format!("send: send_input: {route}\n"))
            );
        }
        let operation = crate::providers::codex_receipt::operation().unwrap();
        let expected = (
            1,
            String::new(),
            format!(
                "message: operation_id={operation}: semantic message rejected without a new effect: composer_send: {route} (structured_unsupported)\n"
            ),
        );
        for _ in 0..2 {
            assert_eq!(
                cli(&[
                    "message",
                    id,
                    "--text",
                    "refused semantic input",
                    "--operation-id",
                    &operation
                ]),
                expected
            );
        }
        let status = cli(&["message", id, "--status", "--operation-id", &operation]);
        assert_eq!(status.0, 0, "{status:?}");
        assert_eq!(
            serde_json::from_str::<Value>(&status.1).unwrap(),
            json!({"operation_id":operation,"session":id,"session_instance":instance,"state":"rejected"})
        );
        let peek = cli(&["peek", id]);
        assert_eq!(peek.0, 0, "{peek:?}");
        assert!(!peek.1.contains("refused"));
        assert!(
            !marker.exists(),
            "refusal reached the terminal write boundary"
        );

        let ordinary = cli(&[
            "spawn",
            "--cli",
            "codex",
            "--dir",
            fixture.root.to_str().unwrap(),
            "--prompt",
            "ordinary warmup",
        ]);
        assert_eq!(ordinary.0, 0, "{ordinary:?}");
        let ordinary = manager
            .dial()
            .unwrap()
            .sessions()
            .unwrap()
            .into_iter()
            .find(|row| row["id"] != id && row["status"]["Process"] == "running")
            .expect("fixture spawned an ordinary session");
        let ordinary_id = field(&ordinary, "id");
        assert_eq!(
            cli(&["send", ordinary_id, "--text", "ordinary-terminal-text"]),
            (0, String::new(), String::new())
        );
        let wait_for_screen = |session, text| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let screen = cli(&["peek", session]);
                assert_eq!(screen.0, 0, "{screen:?}");
                if screen.1.contains(text) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "terminal never showed {text:?}: {screen:?}"
                );
                std::thread::sleep(Duration::from_millis(40));
            }
        };
        wait_for_screen(ordinary_id, "ordinary-terminal-text");

        let mut attachment = Client::dial(&fixture.socket, &[]).unwrap();
        let lease = attachment.request("attach", Some(id), "lease").unwrap();
        attachment
            .take_snapshot(lease["snapshot_len"].as_u64().unwrap() as usize)
            .unwrap();
        let mut stream = attachment.stream();
        crate::ipc::wire::write_frame(&mut stream, runtime::DATA_IN, b"manual-dispatcher-text")
            .unwrap();
        wait_for_screen(id, "manual-dispatcher-text");
        assert_eq!(runtime::read_json(&marker).unwrap()["class"], "draft");
        assert_eq!(
            cli(&["send", id, "--key", "enter"]),
            (0, String::new(), String::new())
        );
        drop(attachment);
        assert_eq!(runtime::read_json(&marker).unwrap()["class"], "submitted");

        let mut owner = manager.dial().unwrap();
        let endpoint = owner.endpoint().to_owned();
        owner
            .send(
                &json!({"op":"manager_runtime","endpoint_id":endpoint,"session_id":id,
            "body_version":1,"manager_runtime_request":{"session_instance":instance}}),
            )
            .unwrap();
        let hold = owner
            .receive(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert_eq!(hold["op"], "error", "{hold}");
        // The older synthetic app-server sometimes loses native custody on the signed Go binary.
        // Go intentionally gives the native custody refusal precedence over the persisted hold.
        if rust || hold["error_code"] != "manager_custody_lost" {
            assert_eq!(
                hold["error_code"], "manager_direct_input_unresolved",
                "{hold}"
            );
        }
    }

    #[test]
    #[ignore = "requires the built Rust candidate and the pinned synthetic Codex late-mail provider"]
    fn late_worker_mailbox_through_running_shims_and_connector() {
        use super::super::{
            dispatcher::{Audience, Dispatcher},
            receipt::Inbox,
            rest::Post,
        };
        use crate::supervisor::{late_mail_peer, mail_store::late};
        use std::os::unix::fs::MetadataExt;
        use std::path::Path;

        let case = std::env::var("SWARM_LATE_MAIL_FIXTURE_CASE").unwrap_or_default();
        type LateRead = std::sync::mpsc::Receiver<io::Result<Option<Value>>>;
        #[derive(Default)]
        struct Owner {
            sources: std::cell::RefCell<std::collections::BTreeMap<String, Value>>,
            proposals: bool,
            network: Option<super::super::rest::Discord>,
            lose_card_ack: bool,
            delayed: std::cell::RefCell<Option<LateRead>>,
        }
        impl Audience for Owner {
            fn late_read(&self, cfg: &Config, id: &str, verify_dm: bool) -> LateRead {
                if verify_dm && let Some(network) = &self.network {
                    return network.late_read(cfg, id, true);
                }
                if let Some(delayed) = self.delayed.take() {
                    return delayed;
                }
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                tx.send(self.current(cfg, id)).unwrap();
                rx
            }
            fn proposal_post(
                &self,
                cfg: &Config,
                nonce: &str,
                body: &str,
                expires: u64,
            ) -> std::sync::mpsc::Receiver<Post> {
                if let Some(network) = &self.network {
                    return network.proposal_post(cfg, nonce, body, expires);
                }
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                tx.send(self.post(cfg, nonce, body, None, &[]))
                    .ok()
                    .unwrap();
                rx
            }
            fn current(&self, _: &Config, id: &str) -> io::Result<Option<Value>> {
                Ok(self.sources.borrow().get(id).cloned())
            }
            fn verify(&self, _: &Config) -> io::Result<()> {
                Ok(())
            }
            fn post(
                &self,
                _: &Config,
                nonce: &str,
                body: &str,
                _: Option<&str>,
                _: &[crate::supervisor::mail_files::Captured],
            ) -> Post {
                assert!(self.proposals);
                let id =
                    (((crate::ipc::spawn::now_ms() - 1_420_070_400_000) << 22) + 10).to_string();
                let card = json!({"id":id,"type":0,"channel_id":"400","author":{"id":"200","bot":true},"content":body,"nonce":nonce,"attachments":[]});
                self.sources.borrow_mut().insert(id, card.clone());
                if self.lose_card_ack {
                    Post::Unconfirmed
                } else {
                    Post::Acknowledged(card)
                }
            }
        }
        #[track_caller]
        fn until(mut check: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(25);
            while !check() {
                assert!(Instant::now() < deadline, "late mailbox fixture timed out");
                std::thread::sleep(Duration::from_millis(30));
            }
        }
        fn sends(root: &Path) -> Vec<Value> {
            fs::read_to_string(root.join(".fixture-late-native-sends"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
        fn tools(root: &Path, calls: &[(&str, &str, Value)]) {
            runtime::write_json(
                &root.join(".fixture-late-tools.json"),
                &json!(
                    calls
                        .iter()
                        .map(|(id, name, args)| json!({"id":id,"tool":name,"arguments":args}))
                        .collect::<Vec<_>>()
                ),
            )
            .unwrap();
        }

        let binary =
            std::path::PathBuf::from(std::env::var_os("SWARM_RUST_MANAGER_ORACLE").unwrap())
                .canonicalize()
                .unwrap();
        let fake = std::path::PathBuf::from(std::env::var_os("SWARM_FAKE_CODEX").unwrap())
            .canonicalize()
            .unwrap();
        let root =
            crate::test_temp::root().join(format!("lm-{}", &runtime::random_id().unwrap()[..10]));
        runtime::private_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let bin = root.join("bin");
        let state = root.join("s");
        let place = state.join("discord");
        let sock = root.join("d");
        let home = root.join(".codex");
        for path in [&bin, &state, &place, &home] {
            runtime::private_dir(path).unwrap();
        }
        runtime::write_json(
            &home.join("auth.json"),
            &json!({"auth_mode":"chatgpt","tokens":{"account_id":"synthetic-mail-account"}}),
        )
        .unwrap();
        if case.starts_with("proposal") {
            fs::write(root.join("proposal-fixture"), "").unwrap();
        }
        let codex = bin.join("codex");
        fs::write(
            &codex,
            format!(
                r#"#!/bin/sh
case "$1" in
--version) echo 'codex-cli 0.167.0'; exit 0 ;;
app-server)
if [ -f "$HOME/proposal-fixture" ]; then
    parent=$$
    (while /bin/kill -0 "$parent" 2>/dev/null && [ -d "$HOME" ]; do
        if /bin/mv "$HOME/cli-ready" "$HOME/cli-running" 2>/dev/null; then
            /bin/sh "$HOME/cli-running" > "$HOME/cli-out" 2> "$HOME/cli-err"
            echo "$?" > "$HOME/cli-status-next"
            /bin/mv "$HOME/cli-status-next" "$HOME/cli-status"
        fi
        /bin/sleep .025
    done) </dev/null >/dev/null 2>&1 &
fi
/bin/sleep 3 ;;
esac
exec '{}' "$@"
"#,
                fake.display()
            ),
        )
        .unwrap();
        let agy = bin.join("agy");
        fs::write(
            &agy,
            r#"#!/bin/sh
case "$1" in
--version) echo '1.4.7'; exit 0 ;;
--help) exit 0 ;;
esac
printf '%s\n' "$SWARM_LATE_MAIL_ROUTE" > "$HOME/worker-route"
printf 'worker conversation fixture: 11111111-1111-4111-8111-111111111111\n'
while true; do
    if [ -f "$HOME/worker-request" ]; then
        /bin/mv "$HOME/worker-request" "$HOME/worker-running"
        /bin/sh "$HOME/worker-running" > "$HOME/worker-stdout" 2> "$HOME/worker-stderr"
        printf '%s\n' "$?" > "$HOME/worker-result-next"
        /bin/mv "$HOME/worker-result-next" "$HOME/worker-result"
    fi
    /bin/sleep .025
done
"#,
        )
        .unwrap();
        for path in [&codex, &agy] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let cfg = Config(
            json!({"version":1,"enabled":true,"mode":"personal","installation_id":"fixture",
            "application_id":"200","owner_id":"300","dm_channel_id":"400","name":"fixture",
            "manager_cli":"codex","project_access":"vm","daemon_socket":sock,"work_dir":root,
            "token_file":root.join("synthetic-token"),"supervisor":{"state_dir":state,"lock":state.join("daemon.lock"),"log":root.join("daemon.log")}}),
        );
        runtime::write_json(&place.join("config.json"), &cfg.0).unwrap();
        runtime::write_json(&place.join(".rust-offline-owner.json"), &json!("fixture")).unwrap();
        let physical = root.metadata().unwrap();
        runtime::write_json(&place.join(".rust-vm-manager-grant-v1.json"), &json!({
            "schema":1,"authority":"discord-connect","installation_id":"fixture","application_id":"200",
            "owner_id":"300","mode":"personal","personal_channel":"400","guilds":null,"channels":null,
            "supervisor":state,"socket":sock,"place":place,"cwd":root,"cwd_identity":[physical.dev(),physical.ino()]
        })).unwrap();
        let start = || {
            Command::new(&binary)
                .arg("daemon")
                .env_clear()
                .env("HOME", &root)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("SWARM_DAEMON_STATE", &state)
                .env("SWARM_DAEMON_SOCK", &sock)
                .env("SWARM_DAEMON_LOG", root.join("daemon.log"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(File::create(root.join("daemon-stderr")).unwrap())
                .spawn()
                .unwrap()
        };
        let mut daemon = OwnedFixture {
            child: start(),
            root: root.clone(),
            socket: sock.clone(),
        };
        until(|| Client::dial(&sock, &[late_mail_peer::CAP]).is_ok());
        let mut client = Client::dial(&sock, &["owner-launch", late_mail_peer::CAP]).unwrap();
        assert!(client.supports(late_mail_peer::CAP));
        let op = format!("launch:{}:{}", crate::ipc::spawn::now_ms(), "1".repeat(32));
        let launched = client
            .exchange(
                json!({"op":"owner_launch","operation_id":op,
            "launch":{"agent":"agy","cwd":root,"options":{},"env":null,"cols":100,"rows":30}}),
                "launch",
                Duration::from_secs(12),
            )
            .unwrap();
        let worker = launched["session"].clone();
        let id = field(&worker, "id");
        let local = id.split_once('/').unwrap().1;
        let owner_file = state.join("rust-v1").join(local).join("owner.json");
        let birth = runtime::read_json(&owner_file).unwrap();
        until(|| root.join("worker-route").is_file());
        let route = fs::read_to_string(root.join("worker-route")).unwrap();
        let worker_call = |args: &[&str]| -> (i32, Value) {
            let pending = root.join("worker-request-next");
            let done = root.join("worker-result");
            let _ = fs::remove_file(&done);
            let quote = |s: &str| format!("'{}'", s.replace('\'', "'\"'\"'"));
            let command = std::iter::once(quote(binary.to_str().unwrap()))
                .chain(std::iter::once("teammate".into()))
                .chain(args.iter().map(|arg| quote(arg)))
                .collect::<Vec<_>>()
                .join(" ");
            fs::write(&pending, format!("{command}\n")).unwrap();
            fs::rename(pending, root.join("worker-request")).unwrap();
            until(|| done.is_file());
            let status = fs::read_to_string(done).unwrap().trim().parse().unwrap();
            if status != 0 {
                eprintln!(
                    "worker refusal: {}",
                    fs::read_to_string(root.join("worker-stderr")).unwrap()
                );
            }
            (
                status,
                serde_json::from_slice(&fs::read(root.join("worker-stdout")).unwrap())
                    .unwrap_or(Value::Null),
            )
        };
        assert_eq!(worker_call(&["pending"]), (0, json!({"offers":[]})));
        assert!(
            !Command::new(&binary)
                .args(["teammate", "pending"])
                .env_clear()
                .env("SWARM_SESSION_ID", local)
                .env("SWARM_LATE_MAIL_ROUTE", route.trim())
                .output()
                .unwrap()
                .status
                .success()
        );

        let target = client
            .request_body(
                json!({"op":"late_mail_target","session_id":id}),
                "late_mail_target",
            )
            .unwrap();
        let incarnation = field(&target, "incarnation");
        assert_eq!(target["worker"]["incarnation"], incarnation, "{target}");
        let listener =
            matches!(case.as_str(), "proposal-async" | "proposal-stale-read").then(|| {
                let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
                listener.set_nonblocking(true).unwrap();
                listener
            });
        let audience = Owner {
            proposals: case.starts_with("proposal"),
            network: listener.as_ref().map(|listener| {
                runtime::write_atomic(std::path::Path::new(cfg.text("token_file")), |file| {
                    file.write_all(b"fixture")
                })
                .unwrap();
                super::super::rest::Discord::loopback_fixture(
                    &cfg,
                    listener.local_addr().unwrap().port(),
                )
                .unwrap()
            }),
            lose_card_ack: case == "proposal-recover",
            ..Default::default()
        };
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.checkpoint("400").unwrap();
        cfg.validate().unwrap();
        Manager::new(&cfg).unwrap().verify_supervisor().unwrap();
        let mut dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
        let mut count = 0;
        let mut next_source = |inbox: &mut Inbox, text: &str| {
            count += 1;
            let id =
                (((crate::ipc::spawn::now_ms() - 1_420_070_400_000) << 22) + count).to_string();
            let source = json!({"id":id,"type":0,"content":text,"attachments":[],"channel_id":"400","author":{"id":"300"}});
            audience
                .sources
                .borrow_mut()
                .insert(id.clone(), source.clone());
            inbox.admit(&source).unwrap().unwrap();
            id
        };
        let tick =
            |inbox: &mut Inbox, owner: &Dispatcher| owner.tick(&cfg, inbox, &audience).unwrap();
        let observable = |row: &Value, event| {
            fs::write(
                root.join(format!(".fixture-late-{event}-{}", field(row, "turn"))),
                "",
            )
            .unwrap()
        };
        let invoke = |inbox: &mut Inbox,
                      owner: &Dispatcher,
                      row: &Value,
                      name: &str,
                      call: &str,
                      args: &Value|
         -> Value {
            let binding = &inbox.manager()["binding"];
            let native = &row["thread"];
            let mut proxy = Command::new(&binary)
                .arg("manager-mcp")
                .arg(place.join("manager-v1/bridge.sock"))
                .arg(place.join("manager-v1/bridge.auth"))
                .arg(field(binding, "conversation_id"))
                .arg(field(binding, "session").split_once('/').unwrap().1)
                .env_clear()
                .env("SWARM_MANAGER_VM_CLI", "1")
                .env("SWARM_MANAGER_LATE_MAIL", "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(proxy.stdin.take().unwrap(),"{}",json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":name,"arguments":args,"_meta":{"callId":call,"threadId":native,"sessionId":native,
                "x-codex-turn-metadata":{"turn_id":row["turn"],"thread_id":native,"session_id":native}}}})).unwrap();
            until(|| {
                tick(inbox, owner);
                proxy.try_wait().unwrap().is_some()
            });
            let output = proxy.wait_with_output().unwrap();
            let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
            if reply["result"]["isError"] == true {
                return Value::Null;
            }
            serde_json::from_str(field(&reply["result"]["content"][0], "text")).unwrap()
        };

        let offer = json!({"action":"offer","session":id,"incarnation":incarnation});
        let inspect = json!({"action":"inspect","session":id});
        tools(
            &root,
            &[
                ("fixture-inspect", "swarm_mailbox", inspect.clone()),
                ("fixture-offer", "swarm_mailbox", offer.clone()),
            ],
        );
        let command = format!("mailbox offer {id} {incarnation}");
        let offer_id = next_source(
            &mut inbox,
            if audience.proposals {
                "Please link the running worker"
            } else {
                &command
            },
        );
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 1
        });
        let parent = sends(&root).remove(0);
        observable(&parent, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.late_source(&offer_id)["state"] == "accepted"
        });
        assert_eq!(inbox.manager()["binding"]["late_mail"], late_mail_peer::CAP);
        if audience.proposals {
            let op = crate::ipc::spawn::new_id().unwrap();
            let cli = |owner: &Dispatcher, inbox: &mut Inbox, args: &[&str], authorized: bool| {
                let quote = |s: &str| format!("'{}'", s.replace('\'', "'\"'\"'"));
                let proof = if authorized {
                    ""
                } else {
                    "SWARM_MAILBOX_REQUEST_PROOF=wrong "
                };
                let command = format!(
                    "{proof}{} mailbox {}",
                    quote(binary.to_str().unwrap()),
                    args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
                );
                let result = root.join("cli-status");
                let _ = fs::remove_file(&result);
                fs::write(root.join("cli-next"), command).unwrap();
                fs::rename(root.join("cli-next"), root.join("cli-ready")).unwrap();
                until(|| {
                    tick(inbox, owner);
                    result.exists()
                });
                if fs::read_to_string(result).unwrap().trim() == "0" {
                    serde_json::from_slice(&fs::read(root.join("cli-out")).unwrap()).unwrap()
                } else {
                    Value::Null
                }
            };
            let request = ["request", "--session", id, "--operation-id", &op];
            let status = ["status", "--operation-id", &op];
            assert!(cli(&dispatcher, &mut inbox, &request, false).is_null());
            let staged = cli(&dispatcher, &mut inbox, &request, true);
            assert_eq!(staged["request"]["incarnation"], incarnation, "{staged}");
            let initial = staged["request"].clone();
            if let Some(listener) = listener {
                use std::io::{BufRead, BufReader, Read};
                let take_request = |inbox: &mut Inbox, expected: &str| {
                    let mut connection = None;
                    until(|| {
                        tick(inbox, &dispatcher);
                        match listener.accept() {
                            Ok((stream, _)) => {
                                connection = Some(stream);
                                true
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                            Err(e) => panic!("loopback accept: {e}"),
                        }
                    });
                    let mut stream = connection.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    assert_eq!(line.trim_end(), format!("{expected} HTTP/1.1"));
                    let mut length = 0;
                    loop {
                        line.clear();
                        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(size) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = size.trim().parse().unwrap();
                        }
                    }
                    let payload = if length == 0 {
                        Value::Null
                    } else {
                        serde_json::from_reader(reader.take(length)).unwrap()
                    };
                    (stream, payload)
                };
                let respond = |mut stream: std::net::TcpStream, status: &str, body: &Value| {
                    let bytes = serde_json::to_vec(body).unwrap();
                    write!(stream,"HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",bytes.len()).unwrap();
                    stream.write_all(&bytes).unwrap();
                };
                let mut first = Value::Null;
                for attempt in 0..2 {
                    let (dm, _) = take_request(&mut inbox, "GET /api/v10/channels/400");
                    respond(
                        dm,
                        "200 OK",
                        &json!({"id":"400","type":1,"recipients":[{"id":"300"}]}),
                    );
                    let (parent_read, _) = take_request(
                        &mut inbox,
                        &format!("GET /api/v10/channels/400/messages/{offer_id}"),
                    );
                    if attempt == 0 {
                        let inspected = invoke(
                            &mut inbox,
                            &dispatcher,
                            &parent,
                            "swarm_mailbox",
                            "fixture-inspect",
                            &inspect,
                        );
                        assert_eq!(inspected["incarnation"], incarnation);
                    }
                    if case == "proposal-stale-read" {
                        inbox.invalidate_late(&offer_id).unwrap();
                    }
                    respond(
                        parent_read,
                        "200 OK",
                        &audience.current(&cfg, &offer_id).unwrap().unwrap(),
                    );
                    if case == "proposal-stale-read" {
                        until(|| {
                            tick(&mut inbox, &dispatcher);
                            inbox
                                .late_operations()
                                .as_object()
                                .unwrap()
                                .values()
                                .any(|r| r["state"] == "withdrawn")
                        });
                        assert_eq!(
                            listener.accept().unwrap_err().kind(),
                            io::ErrorKind::WouldBlock
                        );
                        return;
                    }
                    let (post, payload) =
                        take_request(&mut inbox, "POST /api/v10/channels/400/messages");
                    let receipt = cli(&dispatcher, &mut inbox, &status, true);
                    assert_eq!(receipt["state"], "sending");
                    let row = inbox
                        .late_operations()
                        .as_object()
                        .unwrap()
                        .values()
                        .next()
                        .unwrap();
                    assert_eq!(row["nonce"], payload["nonce"]);
                    assert_eq!(row["body"], payload["content"]);
                    if attempt == 0 {
                        first = payload;
                        let sent = crate::ipc::spawn::now_ms();
                        respond(post, "429 Too Many Requests", &json!({"retry_after":0.25}));
                        until(|| {
                            tick(&mut inbox, &dispatcher);
                            inbox
                                .late_operations()
                                .as_object()
                                .unwrap()
                                .values()
                                .any(|r| {
                                    r["state"] == "prepared"
                                        && r["retry_at"].as_u64().unwrap_or(0) >= sent + 250
                                })
                        });
                    } else {
                        assert_eq!(payload, first);
                        let id = (offer_id.parse::<u64>().unwrap() + 1).to_string();
                        let card = json!({"id":id,"type":0,"channel_id":"400","content":payload["content"],"nonce":payload["nonce"],"attachments":[],"author":{"id":"200","bot":true}});
                        assert!(
                            inbox
                                .observe(&card, super::super::receipt::Observation::Gateway)
                                .unwrap()
                        );
                        respond(post, "429 Too Many Requests", &json!({"retry_after":0.01}));
                        assert_eq!(
                            cli(&dispatcher, &mut inbox, &status, true)["confirmation_message"],
                            id
                        );
                        assert_eq!(
                            cli(&dispatcher, &mut inbox, &request, true)["state"],
                            "awaiting owner"
                        );
                    }
                }
                assert!(late::grants(&state).unwrap().is_empty());
                return;
            }
            let wrong = [
                "request",
                "--session",
                "ep-00000000/worker",
                "--operation-id",
                &op,
            ];
            assert!(cli(&dispatcher, &mut inbox, &wrong, true).is_null());
            until(|| {
                tick(&mut inbox, &dispatcher);
                if audience.lose_card_ack {
                    audience
                        .sources
                        .borrow()
                        .values()
                        .any(|r| r["author"]["bot"] == true)
                } else {
                    inbox
                        .late_operations()
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|r| r["state"] == "awaiting owner")
                }
            });
            let card = audience
                .sources
                .borrow()
                .values()
                .find(|r| r["author"]["bot"] == true)
                .unwrap()
                .clone();
            if audience.lose_card_ack {
                drop(dispatcher);
                inbox = Inbox::open(&place, &cfg).unwrap();
                dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
                assert_eq!(
                    cli(&dispatcher, &mut inbox, &request, true)["state"],
                    "sending"
                );
                assert_eq!(
                    audience
                        .sources
                        .borrow()
                        .values()
                        .filter(|r| r["author"]["bot"] == true)
                        .count(),
                    1
                );
                assert!(
                    inbox
                        .observe(&card, super::super::receipt::Observation::Gateway)
                        .unwrap()
                );
            }
            let receipt = cli(&dispatcher, &mut inbox, &request, true);
            assert_eq!(receipt["request"], initial);
            assert_eq!(receipt["state"], "awaiting owner");
            let reply_id = (field(&card, "id").parse::<u64>().unwrap() + 1).to_string();
            let reply = json!({"type":19,"id":reply_id,"author":{"id":"300"},"channel_id":"400","content":"Approve",
                "message_reference":{"type":0,"message_id":card["id"],"channel_id":"400"},"attachments":[]});
            for (pointer, value) in [
                ("/author/id", json!("301")),
                ("/message_reference/message_id", json!("123")),
                ("/edited_timestamp", json!("edited")),
                ("/channel_id", json!("401")),
                ("/content", json!("yes")),
            ] {
                let mut bad = reply.clone();
                if pointer == "/edited_timestamp" {
                    bad["edited_timestamp"] = value;
                } else {
                    *bad.pointer_mut(pointer).unwrap() = value;
                }
                inbox.admit(&bad).unwrap();
                tick(&mut inbox, &dispatcher);
                assert!(late::grants(&state).unwrap().is_empty());
                assert_eq!(
                    cli(&dispatcher, &mut inbox, &status, true)["state"],
                    "awaiting owner"
                );
            }
            drop(dispatcher);
            inbox = Inbox::open(&place, &cfg).unwrap();
            dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
            if case == "proposal-expiry" {
                let mut row = inbox
                    .late_operations()
                    .as_object()
                    .unwrap()
                    .values()
                    .next()
                    .unwrap()
                    .clone();
                row["deadline"] = json!(crate::ipc::spawn::now_ms() - 1);
                {
                    let _writer = inbox.late_writer().unwrap();
                    inbox.write_late_operation(row).unwrap();
                }
                inbox.admit(&reply).unwrap();
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    cli(&dispatcher, &mut inbox, &status, true)["state"] == "expired"
                });
                assert!(
                    worker_call(&["pending"]).1["offers"]
                        .as_array()
                        .unwrap()
                        .is_empty()
                );
                return;
            }
            audience
                .sources
                .borrow_mut()
                .insert(reply_id.clone(), reply.clone());
            for _ in 0..2 {
                super::super::service::ingest(
                    &cfg,
                    &mut inbox,
                    &json!({"t":"MESSAGE_CREATE","d":reply}),
                    |id| audience.current(&cfg, id),
                )
                .unwrap();
            }
            if case == "proposal-target" {
                let process = &target["worker"]["process"];
                let pid = process["pid"].as_u64().unwrap() as u32;
                assert_eq!(
                    runtime::birth(pid).unwrap(),
                    process["birth"].as_u64().unwrap()
                );
                assert!(pid > 1);
                assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGTERM) }, 0);
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    inbox
                        .late_operations()
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|r| r["state"] == "ineligible")
                });
                assert!(late::grants(&state).unwrap().is_empty());
                return;
            }
            if case == "proposal-edit" {
                audience
                    .sources
                    .borrow_mut()
                    .get_mut(field(&card, "id"))
                    .unwrap()["content"] = json!("altered");
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    inbox
                        .late_operations()
                        .as_object()
                        .unwrap()
                        .values()
                        .any(|r| r["state"] == "withdrawn")
                });
                assert!(late::grants(&state).unwrap().is_empty());
                return;
            }
            until(|| {
                tick(&mut inbox, &dispatcher);
                !late::grants(&state).unwrap().is_empty()
            });
            let granted = cli(&dispatcher, &mut inbox, &status, true);
            assert_eq!(granted["state"], "verified");
            let attempt = field(&granted["current_attempt"], "attempt");
            let discussion = field(&granted["current_attempt"], "discussion");
            assert_eq!(worker_call(&["pending"]).1["offers"][0]["attempt"], attempt);
            assert_eq!(
                worker_call(&[
                    "accept",
                    "--attempt",
                    attempt,
                    "--discussion",
                    discussion,
                    "--wait",
                    "0s"
                ])
                .1["state"],
                "pending confirmation"
            );
            until(|| {
                tick(&mut inbox, &dispatcher);
                late::grant(&state, attempt).unwrap()["state"] == "accepted"
            });
            drop(dispatcher);
            inbox = Inbox::open(&place, &cfg).unwrap();
            dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
            let settled = cli(&dispatcher, &mut inbox, &request, true);
            assert_eq!(settled["request"], initial);
            assert_eq!(settled["issuance"], granted["issuance"]);
            assert_eq!(settled["current_attempt"]["state"], "accepted");
            if case == "proposal-before-marker" {
                let note = worker_call(&[
                    "message",
                    "--attempt",
                    attempt,
                    "--kind",
                    "complete",
                    "--text",
                    "Fixture finished",
                ])
                .1;
                assert_eq!(note["state"], "queued");
                dispatcher.invalidate_late_before_effect.set(true);
                observable(&parent, "finish");
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    inbox.late_data()["late_invalidations"][&reply_id] == true
                });
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    late::grant(&state, attempt).unwrap()["state"] == "withdrawn"
                        && inbox.manager()["input"].is_null()
                });
                assert_eq!(sends(&root).len(), 1);
                return;
            }
            if case == "proposal-handoff" {
                let note = worker_call(&[
                    "message",
                    "--attempt",
                    attempt,
                    "--kind",
                    "complete",
                    "--text",
                    "Fixture finished",
                ])
                .1;
                assert_eq!(note["state"], "queued");
                tools(&root, &[]);
                observable(&parent, "finish");
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    sends(&root).len() == 2
                });
                let wake = sends(&root).remove(1);
                super::super::service::ingest(
                    &cfg,
                    &mut inbox,
                    &json!({"t":"MESSAGE_DELETE_BULK","d":{"channel_id":"400","ids":[card["id"]]}}),
                    |_| unreachable!(),
                )
                .unwrap();
                drop(dispatcher);
                inbox = Inbox::open(&place, &cfg).unwrap();
                dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
                observable(&wake, "observe");
                until(|| {
                    tick(&mut inbox, &dispatcher);
                    inbox.manager()["input"]["turn_id"] == wake["turn"]
                        && late::grant(&state, attempt).unwrap()["state"] == "withdrawn"
                });
                assert_eq!(sends(&root).len(), 2);
                assert_eq!(
                    worker_call(&["receipt", "--attempt", attempt, "--id", field(&note, "id")]).0,
                    0
                );
                return;
            }
            crate::discord::service::ingest(
                &cfg,
                &mut inbox,
                &json!({"t":"MESSAGE_DELETE","d":{"channel_id":"400","id":reply_id}}),
                |_| unreachable!(),
            )
            .unwrap();
            until(|| {
                tick(&mut inbox, &dispatcher);
                late::grant(&state, attempt).unwrap()["state"] == "withdrawn"
            });
            assert_eq!(
                cli(&dispatcher, &mut inbox, &status, true)["current_attempt"]["state"],
                "withdrawn"
            );
            assert_eq!(late::grants(&state).unwrap().len(), 1);
            return;
        }
        let inspected = invoke(
            &mut inbox,
            &dispatcher,
            &parent,
            "swarm_mailbox",
            "fixture-inspect",
            &inspect,
        );
        assert_eq!(inspected["incarnation"], incarnation);
        assert_eq!(inspected["eligible"], true);
        let mut swapped = offer.clone();
        swapped["incarnation"] = json!("a".repeat(64));
        assert!(
            invoke(
                &mut inbox,
                &dispatcher,
                &parent,
                "swarm_mailbox",
                "fixture-offer",
                &swapped
            )
            .is_null()
        );
        let hold = crate::discord::lock_manager_mail_effect(&dispatcher.scope(&cfg)).unwrap();
        let (finish_read, delayed) = std::sync::mpsc::sync_channel(1);
        audience.delayed.replace(Some(delayed));
        let staged = invoke(
            &mut inbox,
            &dispatcher,
            &parent,
            "swarm_mailbox",
            "fixture-offer",
            &offer,
        );
        assert_eq!(staged["state"], "pending verification");
        assert_eq!(
            invoke(
                &mut inbox,
                &dispatcher,
                &parent,
                "swarm_mailbox",
                "fixture-offer",
                &offer
            ),
            staged
        );
        assert_eq!(worker_call(&["pending"]), (0, json!({"offers":[]})));
        tick(&mut inbox, &dispatcher);
        assert!(late::grants(&state).unwrap().is_empty());
        finish_read.send(audience.current(&cfg, &offer_id)).unwrap();
        tick(&mut inbox, &dispatcher);
        assert!(late::grants(&state).unwrap().is_empty());
        drop(hold);
        until(|| {
            tick(&mut inbox, &dispatcher);
            !late::grants(&state).unwrap().is_empty()
        });
        let granted = late::grants(&state).unwrap().remove(0);
        let attempt = field(&granted, "attempt");
        let discussion = field(&granted["binding"], "Discussion");
        assert_eq!(worker_call(&["pending"]).1["offers"][0]["attempt"], attempt);
        assert_ne!(
            worker_call(&["message", "--attempt", attempt, "--text", "too early"]).0,
            0
        );
        assert_ne!(
            worker_call(&[
                "accept",
                "--attempt",
                attempt,
                "--discussion",
                "wrong",
                "--wait",
                "0s"
            ])
            .0,
            0
        );
        let accept = [
            "accept",
            "--attempt",
            attempt,
            "--discussion",
            discussion,
            "--wait",
            "0s",
        ];
        assert_eq!(worker_call(&accept).1["state"], "pending confirmation");
        until(|| {
            tick(&mut inbox, &dispatcher);
            late::grant(&state, attempt).unwrap()["state"] == "accepted"
        });
        assert_eq!(worker_call(&accept).1["state"], "accepted");
        assert_eq!(sends(&root).len(), 1);

        let failed = worker_call(&[
            "message",
            "--attempt",
            attempt,
            "--text",
            "Pre-effect witness",
        ])
        .1;
        let failed_id = field(&failed, "id");
        let invalidation_wins = case == "invalidation-wins";
        dispatcher.reject_late_before_effect.set(!invalidation_wins);
        dispatcher
            .invalidate_late_before_effect
            .set(invalidation_wins);
        observable(&parent, "finish");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.manager()["input"]["worker_wake"]["id"] == failed_id
        });
        let failed_operation = field(&inbox.manager()["input"], "operation").to_owned();
        let manager_local = field(&inbox.manager()["binding"], "session")
            .split_once('/')
            .unwrap()
            .1;
        let manager_dir = state.join("rust-v1").join(manager_local);
        let event =
            super::super::late_mail::read_native_intent(&manager_dir, &failed_operation).unwrap();
        let prior_fence = runtime::read_json(&manager_dir.join("semantic/pending.json")).unwrap();
        if invalidation_wins {
            assert!(event.is_none());
            assert_ne!(prior_fence, failed_operation);
            assert!(inbox.late_invalidated(&offer_id, &inbox.late_source(&offer_id)["revision"]));
        } else {
            assert_eq!(event.unwrap()["effect"], false);
            assert_eq!(
                runtime::read_json(&manager_dir.join("semantic/pending.json")).unwrap(),
                failed_operation
            );
        }
        assert_eq!(sends(&root).len(), 1);
        drop(dispatcher);
        inbox = Inbox::open(&place, &cfg).unwrap();
        dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.manager()["input"].is_null()
        });
        if invalidation_wins {
            assert_eq!(
                runtime::read_json(&manager_dir.join("semantic/pending.json")).unwrap(),
                prior_fence
            );
            assert!(late::pending(&state, discussion).unwrap().is_empty());
        } else {
            assert!(!manager_dir.join("semantic/pending.json").exists());
            assert_eq!(
                worker_call(&["receipt", "--attempt", attempt, "--id", failed_id]).1["state"],
                "superseded"
            );
        }
        let status = json!({"action":"status","operation":staged["operation"]});
        tools(
            &root,
            &[
                ("fixture-unrelated-offer", "swarm_mailbox", offer.clone()),
                ("fixture-operation", "swarm_mailbox", status.clone()),
            ],
        );
        let unrelated = next_source(&mut inbox, "Unrelated owner DM after proved refusal");
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 2
        });
        let independent = sends(&root).remove(1);
        observable(&independent, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.late_source(&unrelated)["state"] == "accepted"
        });
        assert!(
            invoke(
                &mut inbox,
                &dispatcher,
                &independent,
                "swarm_mailbox",
                "fixture-unrelated-offer",
                &offer
            )
            .is_null()
        );
        let receipt = invoke(
            &mut inbox,
            &dispatcher,
            &independent,
            "swarm_mailbox",
            "fixture-operation",
            &status,
        );
        assert_eq!(receipt["result"]["attempt"], attempt);
        assert_eq!(receipt["state"], "verified");
        if invalidation_wins {
            assert_eq!(sends(&root).len(), 2);
            return;
        }

        let question = worker_call(&[
            "message",
            "--attempt",
            attempt,
            "--kind",
            "needs-input",
            "--text",
            "Which path?",
        ])
        .1;
        let note = field(&question, "id");
        assert_eq!(question["state"], "queued");
        let read = json!({"id":note,"attempt":attempt});
        let reply = json!({"id":note,"attempt":attempt,"text":"Use src"});
        tools(
            &root,
            &[
                ("fixture-late-read", "swarm_read_note", read.clone()),
                ("fixture-late-answer", "swarm_reply", reply.clone()),
            ],
        );
        observable(&independent, "finish");
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 3
        });
        let wake = sends(&root).remove(2);
        let cutover = inbox.manager()["input"].clone();
        let manager_local = field(&inbox.manager()["binding"], "session")
            .split_once('/')
            .unwrap()
            .1;
        let manager_dir = state.join("rust-v1").join(manager_local);
        let event =
            super::super::late_mail::read_native_intent(&manager_dir, field(&cutover, "operation"))
                .unwrap()
                .unwrap();
        assert_eq!(event["effect"], true);
        assert_eq!(event["nonce"], wake["nonce"]);
        if case == "marker-wins" {
            inbox.invalidate_late(&offer_id).unwrap();
        }
        if case == "lost-custody" {
            let shim = runtime::read_json(&manager_dir.join("owner.json")).unwrap();
            let backend = runtime::read_json(&manager_dir.join("manager-binding.json")).unwrap();
            for owner in [&shim, &backend] {
                let pid = owner["pid"].as_u64().unwrap() as u32;
                assert!(pid > 1);
                assert_eq!(
                    runtime::birth(pid).unwrap(),
                    owner["birth"].as_u64().unwrap()
                );
                assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
            }
            let waiting = next_source(&mut inbox, "Owner DM remains behind lost custody");
            drop(dispatcher);
            inbox = Inbox::open(&place, &cfg).unwrap();
            dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
            for _ in 0..3 {
                let _ = dispatcher.tick(&cfg, &mut inbox, &audience);
            }
            assert_eq!(inbox.manager()["input"]["operation"], cutover["operation"]);
            assert_eq!(inbox.late_source(&waiting)["state"], "prepared");
            assert_eq!(sends(&root).len(), 3);
            assert_eq!(
                runtime::read_json(&manager_dir.join("semantic/pending.json")).unwrap(),
                cutover["operation"]
            );
            return;
        }
        drop(dispatcher);
        inbox = Inbox::open(&place, &cfg).unwrap();
        dispatcher = Dispatcher::open(&cfg, &place).unwrap().unwrap();
        tick(&mut inbox, &dispatcher);
        assert_eq!(inbox.manager()["input"]["operation"], cutover["operation"]);
        assert!(inbox.manager()["input"]["turn_id"].is_null());
        assert_eq!(sends(&root).len(), 3);
        observable(&wake, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.manager()["input"]["turn_id"] == wake["turn"]
        });
        if case == "marker-wins" {
            assert_eq!(sends(&root).len(), 3);
            let admitted = worker_call(&["receipt", "--attempt", attempt, "--id", note]);
            assert_eq!(admitted.0, 0);
            assert!(late::pending(&state, discussion).unwrap().is_empty());
            tools(&root, &[]);
            let waiting = next_source(&mut inbox, "Owner DM after the original marked wake");
            observable(&wake, "finish");
            until(|| {
                tick(&mut inbox, &dispatcher);
                sends(&root).len() == 4
            });
            let next = sends(&root).remove(3);
            observable(&next, "observe");
            until(|| {
                tick(&mut inbox, &dispatcher);
                inbox.late_source(&waiting)["state"] == "accepted"
            });
            assert_eq!(sends(&root).len(), 4);
            return;
        }
        assert_eq!(
            invoke(
                &mut inbox,
                &dispatcher,
                &wake,
                "swarm_read_note",
                "fixture-late-read",
                &read
            )["text"],
            "Which path?"
        );
        assert_eq!(
            invoke(
                &mut inbox,
                &dispatcher,
                &wake,
                "swarm_reply",
                "fixture-late-answer",
                &reply
            )["state"],
            "answered"
        );
        assert_eq!(
            worker_call(&["reply", "--attempt", attempt, "--id", note]).1["text"],
            "Use src"
        );
        assert!(late::pending(&state, discussion).unwrap().is_empty());

        daemon.child.kill().unwrap();
        daemon.child.wait().unwrap();
        daemon.child = start();
        until(|| {
            late_mail_peer::connect(
                &serde_json::from_str(&route).unwrap(),
                Instant::now() + Duration::from_secs(1),
            )
            .is_ok()
        });
        assert_eq!(runtime::read_json(&owner_file).unwrap(), birth);
        let completion = worker_call(&[
            "message",
            "--attempt",
            attempt,
            "--kind",
            "complete",
            "--text",
            "Done",
        ])
        .1;
        assert_eq!(completion["state"], "queued");
        tools(&root, &[]);
        observable(&wake, "finish");
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 4
        });
        let done = sends(&root).remove(3);
        observable(&done, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.manager()["input"]["turn_id"] == done["turn"]
        });
        let revoke = json!({"action":"revoke","session":id,"attempt":attempt});
        tools(
            &root,
            &[("fixture-revoke", "swarm_mailbox", revoke.clone())],
        );
        let revoked_id = next_source(&mut inbox, &format!("mailbox revoke {id} {attempt}"));
        observable(&done, "finish");
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 5
        });
        let cutoff = sends(&root).remove(4);
        observable(&cutoff, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.late_source(&revoked_id)["state"] == "accepted"
        });
        let staged = invoke(
            &mut inbox,
            &dispatcher,
            &cutoff,
            "swarm_mailbox",
            "fixture-revoke",
            &revoke,
        );
        assert_eq!(staged["state"], "pending verification");
        until(|| {
            tick(&mut inbox, &dispatcher);
            late::grant(&state, attempt).unwrap()["state"] == "revoked"
        });
        assert_eq!(worker_call(&accept).1["state"], "revoked");
        assert_eq!(
            worker_call(&["receipt", "--attempt", attempt, "--id", note]).1["state"],
            "answered"
        );
        assert_ne!(
            worker_call(&[
                "message",
                "--attempt",
                attempt,
                "--text",
                "denied after revoke"
            ])
            .0,
            0
        );
        assert_eq!(sends(&root).len(), 5);
        assert_eq!(runtime::read_json(&owner_file).unwrap(), birth);
        observable(&cutoff, "finish");
        let new_offer = next_source(&mut inbox, &format!("mailbox offer {id} {incarnation}"));
        tools(
            &root,
            &[("fixture-new-offer", "swarm_mailbox", offer.clone())],
        );
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 6
        });
        let before_parking = sends(&root).remove(5);
        observable(&before_parking, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.late_source(&new_offer)["state"] == "accepted"
        });
        let staged = invoke(
            &mut inbox,
            &dispatcher,
            &before_parking,
            "swarm_mailbox",
            "fixture-new-offer",
            &offer,
        );
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.late_operations()[field(&staged, "operation")]["state"] == "verified"
        });
        let second = inbox.late_operations()[field(&staged, "operation")]["result"]["attempt"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(second, attempt);
        let old = inbox.manager()["binding"].clone();
        eprintln!("fixture observed the replacement offer before parking");
        observable(&before_parking, "finish");
        until(|| {
            dispatcher.fixture_idle_elapsed();
            tick(&mut inbox, &dispatcher);
            let checkpoint = &inbox.manager()["retirement"];
            checkpoint.is_object()
                && dispatcher.owner.retirement(checkpoint, true).unwrap() == "retired"
        });
        assert_eq!(
            worker_call(&[
                "accept",
                "--attempt",
                &second,
                "--discussion",
                discussion,
                "--wait",
                "0s"
            ])
            .1["state"],
            "pending confirmation"
        );
        until(|| {
            tick(&mut inbox, &dispatcher);
            late::grant(&state, &second).unwrap()["state"] == "accepted"
        });
        assert_eq!(inbox.manager()["binding"], old);
        assert_eq!(sends(&root).len(), 6);
        eprintln!("fixture accepted the second attempt while the manager was parked");
        fs::write(root.join(".fixture-parked-manager"), "").unwrap();
        tools(&root, &[]);
        let completion = worker_call(&[
            "message",
            "--attempt",
            &second,
            "--kind",
            "complete",
            "--text",
            "Completed while parked",
        ]);
        assert_eq!(completion.1["state"], "queued");
        until(|| {
            tick(&mut inbox, &dispatcher);
            sends(&root).len() == 7
        });
        let after_parking = sends(&root).remove(6);
        eprintln!("fixture sent the first late wake to the replacement manager");
        observable(&after_parking, "observe");
        until(|| {
            tick(&mut inbox, &dispatcher);
            inbox.manager()["input"]["turn_id"] == after_parking["turn"]
        });
        assert_eq!(inbox.manager()["generation"], 2);
        assert_eq!(
            inbox.manager()["binding"]["native_session_id"],
            old["native_session_id"]
        );
        assert_ne!(inbox.manager()["binding"]["session"], old["session"]);
        assert_eq!(inbox.manager()["history"][0]["binding"], old);
        assert_eq!(runtime::read_json(&owner_file).unwrap(), birth);
        assert_eq!(sends(&root).len(), 7);
    }

    #[test]
    #[ignore = "requires an isolated Go or Rust supervisor and fake-Codex binaries; no network calls"]
    fn pinned_go_owner_protocol_and_scoped_launch() {
        let rust = std::env::var_os("SWARM_RUST_MANAGER_ORACLE");
        let go = rust
            .clone()
            .or_else(|| std::env::var_os("SWARM_GO_ORACLE"))
            .expect("set exact owner oracle binary");
        let codex = std::env::var_os("SWARM_FAKE_CODEX").expect("set exact fake-Codex binary");
        let root =
            crate::test_temp::root().join(format!("gdm-{}", &runtime::random_id().unwrap()[..10]));
        runtime::private_dir(&root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let bin = root.join("bin");
        runtime::private_dir(&bin).unwrap();
        let codex_fixture = bin.join("fixture");
        fs::copy(codex, &codex_fixture).unwrap();
        let mut wrapper = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(bin.join("codex"))
            .unwrap();
        let cold_start = if rust.is_some() {
            r#"app-server)
                case "$*" in
                    *mcp_servers.swarm_voice*) printf '%s\n' "$@" >> .fixture-manager-app-server-args ;;
                esac
                /bin/sleep 5 ;;
            --remote)
                case "$*" in
                    *mcp_servers.swarm_voice*) printf '%s\n' "$@" > .fixture-manager-fresh-viewer-args ;;
                esac ;;
            resume)
                case "$*" in
                    *mcp_servers.swarm_voice*) printf '%s\n' "$@" > .fixture-manager-resumed-viewer-args ;;
                esac ;;"#
        } else {
            ""
        };
        writeln!(wrapper, "#!/bin/sh\ncase \"$1\" in\n--version) echo 'codex-cli 0.167.0'; exit 0 ;;\n{cold_start}\nesac\nexec '{}/fixture' \"$@\"", bin.display()).unwrap();
        drop(wrapper);
        let state = root.join("state");
        let socket = root.join("daemon.sock");
        runtime::private_dir(&state).unwrap();
        let native_home = root.join(".codex");
        runtime::private_dir(&native_home).unwrap();
        runtime::write_json(
            &native_home.join("auth.json"),
            &json!({
                "auth_mode":"chatgpt", "tokens":{"account_id":"fixture-account"}
            }),
        )
        .unwrap();
        let enrollment = state.join("discord");
        runtime::private_dir(&enrollment).unwrap();
        runtime::write_json(&enrollment.join("config.json"), &json!({
            "version":1,"enabled":true,"mode":"personal","name":"fixture","installation_id":"fixture",
            "owner_id":"300","application_id":"200","dm_channel_id":"400","manager_cli":"codex",
            "daemon_socket":socket,"token_file":root.join("synthetic-token"),"work_dir":root
        })).unwrap();
        if rust.is_some() {
            runtime::write_json(
                &enrollment.join(".rust-offline-owner.json"),
                &json!("fixture"),
            )
            .unwrap();
        }
        let launch = Command::new(&go)
            .arg("daemon")
            .env_clear()
            .env("HOME", &root)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SWARM_DAEMON_STATE", &state)
            .env("SWARM_DAEMON_SOCK", &socket)
            .env("SWARM_DAEMON_LOCK", root.join("daemon.lock"))
            .env("SWARM_DAEMON_LOG", root.join("daemon.log"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(root.join("startup.log")).unwrap())
            .spawn()
            .unwrap();
        let _cleanup = OwnedFixture {
            child: launch,
            root: root.clone(),
            socket: socket.clone(),
        };
        let cfg = Config(
            json!({"mode":"personal","installation_id":"fixture","dm_channel_id":"400","owner_id":"300",
            "manager_cli":"codex","name":"fixture","application_id":"200","work_dir":root,"daemon_socket":socket,"supervisor":{"state_dir":state}}),
        );
        let manager = Manager::new(&cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if rust.is_none() {
                if let Ok(client) = Client::dial(&socket, CAPS) {
                    cfg.check_supervisor(&client, CAPS).unwrap();
                    assert!(!client.supports(super::super::INBOX_V4));
                    assert_eq!(
                        manager.verify_supervisor().unwrap_err().to_string(),
                        super::super::config::INBOX_UPGRADE
                    );
                    break;
                }
            } else if manager.verify_supervisor().is_ok() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "pinned owner endpoint did not negotiate manager capability: {:?}. {}",
                manager.verify_supervisor(),
                fs::read_to_string(root.join("startup.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let bridge = enrollment.join("manager-v1");
        runtime::private_dir(&bridge).unwrap();
        let bridge_socket = bridge.join("bridge.sock");
        let auth = bridge.join("bridge.auth");
        let _listener = runtime::bind(&bridge_socket).unwrap();
        let mut credential = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&auth)
            .unwrap();
        write!(credential, "{}", "a".repeat(64)).unwrap();
        let request = manager.launch_request(&bridge_socket, &auth, cfg.text("manager_cli"));
        let operation = format!(
            "launch:{}:{:032x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
            1
        );
        if rust.is_none() {
            // The Go oracle speaks the old manager protocol. No v4 status or send is safe.
            for error in [
                manager.launch_status(&operation).unwrap_err(),
                manager
                    .launch(&operation, &request, &Value::Null)
                    .unwrap_err(),
            ] {
                assert_eq!(error.to_string(), super::super::config::INBOX_UPGRADE);
            }
            return;
        }
        assert_eq!(
            manager.launch_status(&operation).unwrap()["state"],
            "unknown_operation"
        );
        if rust.is_some() {
            assert!(manager.launch(&operation, &request, &Value::Null).is_err());
            let mut inbox = super::super::receipt::Inbox::open(&enrollment, &cfg).unwrap();
            inbox
                .set_manager(json!({"generation":1,"launch":request,"launch_operation":operation}))
                .unwrap();
        }
        let session = manager.launch(&operation, &request, &Value::Null).unwrap();
        let receipt = manager.launch_status(&operation).unwrap();
        assert_eq!(receipt["state"], "applied");
        assert_eq!(receipt["session_id"], session["id"]);
        if rust.is_some() {
            let duplicate = format!(
                "launch:{}:{:032x}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
                3
            );
            let err = manager
                .launch(&duplicate, &request, &Value::Null)
                .unwrap_err();
            assert!(err.to_string().contains("persisted operation"));
        }
        let id = field(&session, "id");
        let deadline = Instant::now() + Duration::from_secs(7);
        let row = loop {
            if let Ok(ManagerSession::Running(row)) =
                manager.session(id, &Value::Null, cfg.text("manager_cli"))
            {
                assert!(valid(field(&row["capabilities"], "session_instance")));
                break row;
            }
            assert!(
                Instant::now() < deadline,
                "pinned Go fixture did not expose a scoped running incarnation: {:?}, daemon log: {}",
                manager.dial().unwrap().sessions().unwrap(),
                fs::read_to_string(root.join("daemon.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        if std::env::var_os("SWARM_FAKE_CODEX_MANAGER_PROOF").is_some() {
            let instance = field(&row["capabilities"], "session_instance");
            let deadline = Instant::now() + Duration::from_secs(8);
            let native = loop {
                let status = manager.runtime(id, instance, &request);
                if let Ok(status) = &status
                    && status["ready_for_input"] == true
                {
                    break status.clone();
                }
                assert!(
                    Instant::now() < deadline,
                    "fixture did not produce native manager custody: {status:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            };
            let source = json!({"id":"401","type":0,"content":"go fixture input","attachments":[],
                "channel_id":"400","author":{"id":"300"}});
            let mut inbox = super::super::receipt::Inbox::open(&enrollment, &cfg).unwrap();
            inbox.checkpoint("400").unwrap();
            let admitted = inbox.admit(&source).unwrap().unwrap();
            let setting = "Check the real output.";
            crate::manager_prompt::save(&state, setting).unwrap();
            let starting_prompt =
                crate::manager_prompt::load(&manager.supervisor_root().unwrap()).unwrap();
            let composer = manager
                .composer(&admitted, &native, &starting_prompt)
                .unwrap();
            assert_eq!(starting_prompt, setting);
            assert_eq!(
                composer["text"],
                crate::manager_prompt::render(setting, field(&admitted, "text")).unwrap()
            );
            let launch_operation = operation.clone();
            let operation = format!(
                "semantic:{}:{:032x}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
                2
            );
            if rust.is_some() {
                inbox.cutover("401",field(&admitted,"revision"),json!({
                    "generation":1,"launch":request,"launch_operation":launch_operation,"session":id,"binding":native["binding"],
                    "input":{"operation":operation,"source_id":"401","composer":composer,"starting_prompt":starting_prompt}
                })).unwrap();
            }
            if rust.is_some() {
                crate::manager_prompt::save(&state, "Inspect the next worker reply.").unwrap();
                let mut forged = composer.clone();
                forged["text"] = json!("fabricated Discord text");
                let err = manager.send(&operation, &forged).unwrap_err();
                assert!(err.to_string().contains("exact connector cutover"));
            }
            if std::env::var_os("SWARM_MANAGER_QUOTA_FIXTURE").is_some() {
                assert!(rust.is_some(), "quota fixture requires the Rust supervisor");
                drop(_listener);
                let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                    .unwrap()
                    .unwrap();
                let fake = FixtureAudience {
                    source,
                    posts: Default::default(),
                    file_ack: Default::default(),
                    forwarded_revocation: None,
                    source_deletion: None,
                };
                fs::write(root.join(".fixture-quota"), "").unwrap();
                manager.send(&operation, &composer).unwrap();
                let local = id.split_once('/').unwrap().1;
                let observation = state.join("rust-v1").join(local).join("observation.json");
                let deadline = Instant::now() + Duration::from_secs(8);
                while !runtime::read_json(&observation)
                    .is_ok_and(|view| view["requests_available"] == true)
                {
                    assert!(Instant::now() < deadline, "Codex observer did not join");
                    std::thread::sleep(Duration::from_millis(50));
                }
                fs::write(root.join(".fixture-quota-fail"), "").unwrap();
                loop {
                    if let Ok(current) = manager.runtime(id, instance, &request)
                        && current["provider_exhausted"] == true
                    {
                        assert_eq!(current["ready_for_input"], false);
                        assert_eq!(
                            current["retirement_ready"],
                            false,
                            "{current} {:?}",
                            runtime::read_json(&observation)
                        );
                        assert_eq!(
                            current["turn"]["native_input_id"],
                            composer["manager_admission"]["nonce"]
                        );
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "exact quota evidence did not arrive"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                assert!(dispatcher.tick(&cfg, &mut inbox, &fake).is_err());
                assert!(inbox.manager()["retirement"].is_null());
                assert_eq!(inbox.manager()["input"]["operation"], operation);
                let old = observation.parent().unwrap();
                let old_meta = runtime::read_json(&old.join("session.json")).unwrap();
                let mut attached = std::os::unix::net::UnixStream::connect(old.join("p")).unwrap();
                attached
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                runtime::write_control(
                    &mut attached,
                    &json!({"type":"hello",
                    "wire_version":runtime::SHIM_VERSION,"token":old_meta["token"]}),
                )
                .unwrap();
                assert_eq!(
                    runtime::read_control(&mut attached).unwrap()["type"],
                    "hello"
                );
                runtime::write_control(&mut attached, &json!({"type":"attach"})).unwrap();
                assert_eq!(
                    runtime::read_control(&mut attached).unwrap()["type"],
                    "snapshot_info"
                );
                fs::write(root.join(".fixture-quota-clear"), "").unwrap();
                let deadline = Instant::now() + Duration::from_secs(8);
                while !manager
                    .runtime(id, instance, &request)
                    .is_ok_and(|status| status["retirement_ready"] == true)
                {
                    assert!(Instant::now() < deadline, "native request did not clear");
                    std::thread::sleep(Duration::from_millis(50));
                }
                dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                let checkpoint = inbox.manager()["retirement"].clone();
                assert!(checkpoint.is_object());
                assert!(dispatcher.tick(&cfg, &mut inbox, &fake).is_err());
                assert_eq!(manager.retirement(&checkpoint, true).unwrap(), "unknown");
                assert!(!old.join("exit.json").exists());
                drop(attached);
                let deadline = Instant::now() + Duration::from_secs(20);
                while inbox.manager()["generation"] == 1 {
                    let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                    assert!(
                        Instant::now() < deadline,
                        "old manager did not retire: {tick:?}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                assert!(inbox.manager()["session"].is_null());
                assert_eq!(manager.retirement(&checkpoint, true).unwrap(), "retired");
                let auth_file = native_home.join("auth.json");
                let original = runtime::read_json(&auth_file).unwrap();
                let mut changed = original.clone();
                changed["tokens"]["account_id"] = json!("another-fixture-account");
                runtime::write_json(&auth_file, &changed).unwrap();
                let saved = inbox.manager().clone();
                dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                assert_eq!(dispatcher.launch_hold(), Some(("resume_unverified", None)));
                assert_eq!(inbox.manager(), &saved);
                assert!(inbox.manager()["session"].is_null());
                assert!(
                    manager
                        .dial()
                        .unwrap()
                        .sessions()
                        .unwrap()
                        .iter()
                        .all(
                            |row| row["role"] != "manager" || row["status"]["Process"] != "running"
                        )
                );
                runtime::write_json(&auth_file, &original).unwrap();
                loop {
                    let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                    let current = inbox.manager();
                    if current["generation"] == 2 && current["binding"].is_object() {
                        assert_ne!(current["session"], id);
                        assert!(dispatcher.launch_hold().is_none());
                        assert_eq!(
                            current["binding"]["login_epoch"],
                            native["binding"]["login_epoch"]
                        );
                        assert_eq!(
                            current["binding"]["native_session_id"],
                            native["binding"]["native_session_id"]
                        );
                        assert_eq!(
                            current["history"][0]["exhausted_input"]["operation"],
                            operation
                        );
                        assert_eq!(
                            current["history"][0]["exhausted_input"]["composer"],
                            composer
                        );
                        assert!(current["input"].is_null());
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "quota recovery timed out: {tick:?} {current}"
                    );
                    std::thread::sleep(Duration::from_millis(75));
                }
                assert_eq!(
                    manager
                        .dial()
                        .unwrap()
                        .sessions()
                        .unwrap()
                        .iter()
                        .filter(
                            |row| row["role"] == "manager" && row["status"]["Process"] == "running"
                        )
                        .count(),
                    1
                );
                assert_eq!(
                    fs::read_to_string(root.join(".fixture-quota-starts")).unwrap(),
                    "start\n"
                );
                assert!(fake.posts.borrow().is_empty());
                return;
            }
            if std::env::var_os("SWARM_MANAGER_STEERED_FIXTURE").is_some() {
                assert!(
                    rust.is_some(),
                    "steered fixture requires the Rust supervisor"
                );
                drop(_listener);
                let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                    .unwrap()
                    .unwrap();
                let fake = FixtureAudience {
                    source,
                    posts: Default::default(),
                    file_ack: Default::default(),
                    forwarded_revocation: None,
                    source_deletion: None,
                };
                fs::write(root.join(".fixture-steered"), "").unwrap();
                manager.send(&operation, &composer).unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                while !inbox.manager()["input"].is_null() {
                    let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                    assert!(
                        Instant::now() < deadline,
                        "dispatcher turn did not settle: {tick:?}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                // An Enter on the empty dispatcher composer holds Discord only for its grace.
                let marker = state
                    .join("rust-v1")
                    .join(id.split_once('/').unwrap().1)
                    .join("direct-input-unresolved.json");
                let mut attachment = Client::dial(&socket, &[]).unwrap();
                let lease = attachment.request("attach", Some(id), "lease").unwrap();
                attachment
                    .take_snapshot(lease["snapshot_len"].as_u64().unwrap() as usize)
                    .unwrap();
                let mut stream = attachment.stream();
                crate::ipc::wire::write_frame(&mut stream, runtime::DATA_IN, b"\r").unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                while !marker.exists() {
                    assert!(Instant::now() < deadline, "shim did not record the Enter");
                    std::thread::sleep(Duration::from_millis(20));
                }
                drop(attachment);
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let status = manager.runtime(id, instance, &request);
                    if status
                        .as_ref()
                        .is_ok_and(|status| status["ready_for_input"] == true)
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "an empty Enter kept the dispatcher held: {status:?}"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
                assert!(!marker.exists());
                // The owner then submits a turn of their own in the dispatcher's terminal.
                fs::write(root.join(".fixture-steered-type"), "").unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    if let Ok(status) = manager.runtime(id, instance, &request)
                        && status["turn"]["externally_steered"] == true
                    {
                        assert_eq!(status["ready_for_input"], false);
                        if status["retirement_ready"] == true {
                            break;
                        }
                    }
                    assert!(Instant::now() < deadline, "owner turn was not observed");
                    std::thread::sleep(Duration::from_millis(50));
                }
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                    let current = inbox.manager();
                    if current["generation"] == 2 && current["binding"].is_object() {
                        assert_ne!(current["session"], id);
                        assert_eq!(
                            current["binding"]["native_session_id"],
                            native["binding"]["native_session_id"]
                        );
                        assert_eq!(
                            current["history"][0]["replacement"],
                            crate::supervisor::manager::STEERED_REPLACEMENT
                        );
                        assert!(current["input"].is_null());
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "steered recovery timed out: {tick:?} {current}"
                    );
                    std::thread::sleep(Duration::from_millis(75));
                }
                assert_eq!(
                    manager
                        .dial()
                        .unwrap()
                        .sessions()
                        .unwrap()
                        .iter()
                        .filter(
                            |row| row["role"] == "manager" && row["status"]["Process"] == "running"
                        )
                        .count(),
                    1
                );
                return;
            }
            if let Some(scenario) = std::env::var_os("SWARM_MANAGER_RESILIENCE_FIXTURE") {
                let scenario = scenario.to_string_lossy().into_owned();
                // "+restart" restarts the connector right after its first recovery step.
                let (scenario, mut restart) = match scenario.strip_suffix("+restart") {
                    Some(base) => (base.to_owned(), true),
                    None => (scenario, false),
                };
                assert!(
                    rust.is_some(),
                    "resilience fixture requires the Rust supervisor"
                );
                drop(_listener);
                let mut dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                    .unwrap()
                    .unwrap();
                let fake = FixtureAudience {
                    source,
                    posts: Default::default(),
                    file_ack: Default::default(),
                    forwarded_revocation: None,
                    source_deletion: None,
                };
                // The dispatcher answers and goes idle; its thread stays resumable. A busy
                // dispatcher is instead stopped while its turn is still open.
                let busy = scenario == "killed-busy";
                if !busy {
                    fs::write(root.join(".fixture-steered"), "").unwrap();
                }
                manager.send(&operation, &composer).unwrap();
                let deadline = Instant::now() + Duration::from_secs(20);
                while !busy && !inbox.manager()["input"].is_null() {
                    let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                    assert!(
                        Instant::now() < deadline,
                        "dispatcher turn did not settle: {tick:?}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                let mut owner = Client::dial(&socket, &[]).unwrap();
                let exited = |manager: &Manager| {
                    manager
                        .dial()
                        .unwrap()
                        .sessions()
                        .unwrap()
                        .iter()
                        .any(|row| row["id"] == id && row["status"]["Process"] == "exited")
                };
                if scenario == "deleted-parked" {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while inbox.manager()["retirement"].is_null() || !exited(&manager) {
                        dispatcher.fixture_idle_elapsed();
                        let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                        assert!(
                            Instant::now() < deadline,
                            "idle dispatcher did not park: {tick:?} {}",
                            inbox.manager()
                        );
                        std::thread::sleep(Duration::from_millis(75));
                    }
                } else if scenario != "deleted-running" {
                    if scenario == "backend-lost" {
                        // The native app-server goes away while the dispatcher terminal lives on.
                        let pattern = format!("app-server --listen unix://{}", root.display());
                        let killed = std::process::Command::new("pkill")
                            .args(["-f", &pattern])
                            .status()
                            .unwrap();
                        assert!(killed.success(), "no fixture app-server to sever");
                    } else {
                        owner.request("kill", Some(id), "ok").unwrap();
                    }
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !exited(&manager) {
                        assert!(Instant::now() < deadline, "dispatcher did not exit");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    fs::write(root.join(".fixture-steered"), "").unwrap();
                }
                if scenario.starts_with("deleted") {
                    owner.request("delete", Some(id), "ok").unwrap();
                }
                // A new owner DM arrives while the previous dispatcher is gone.
                let next = json!({"id":"402","type":0,"content":"are you there?","attachments":[],
                    "channel_id":"400","author":{"id":"300"}});
                inbox.admit(&next).unwrap().unwrap();
                // Discord now serves the new DM; the first one is already settled.
                let fake = FixtureAudience {
                    source: next,
                    posts: Default::default(),
                    file_ack: Default::default(),
                    forwarded_revocation: None,
                    source_deletion: None,
                };
                let mut errors = std::collections::BTreeMap::<String, usize>::new();
                let deadline = Instant::now() + Duration::from_secs(45);
                loop {
                    if let Err(error) = dispatcher.tick(&cfg, &mut inbox, &fake) {
                        *errors.entry(error.to_string()).or_default() += 1;
                    }
                    if std::mem::take(&mut restart) {
                        drop(dispatcher);
                        dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                            .unwrap()
                            .unwrap();
                        inbox = super::super::receipt::Inbox::open(&enrollment, &cfg).unwrap();
                    }
                    let current = inbox.manager();
                    if current["generation"] == 2
                        && current["binding"].is_object()
                        && inbox.message("402")["native_binding"] == current["binding"]
                    {
                        assert_ne!(current["session"], id);
                        if busy {
                            // The interrupted DM is not replayed; its owner is told instead.
                            let posts = fake.posts.borrow();
                            assert_eq!(
                                posts
                                    .iter()
                                    .filter(|(_, body)| body
                                        == super::super::receipt::MANAGER_INTERRUPTED)
                                    .count(),
                                1,
                                "{posts:?}"
                            );
                            assert_eq!(inbox.message("401")["state"], "sending");
                        }
                        if scenario == "deleted-parked" {
                            assert_eq!(
                                current["binding"]["native_session_id"],
                                native["binding"]["native_session_id"],
                                "a parked dispatcher keeps its native history"
                            );
                        }
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "{scenario}: no successor took the queued DM. tick errors {errors:?}, message {}, state {current}",
                        inbox.message("402")
                    );
                    std::thread::sleep(Duration::from_millis(75));
                }
                let running = |manager: &Manager| {
                    manager
                        .dial()
                        .unwrap()
                        .sessions()
                        .unwrap()
                        .iter()
                        .filter(|row| {
                            row["role"] == "manager" && row["status"]["Process"] == "running"
                        })
                        .count()
                };
                assert_eq!(running(&manager), 1);
                if scenario == "killed-twice" {
                    // A successor that stops again soon waits instead of churning sessions.
                    owner
                        .request("kill", Some(field(inbox.manager(), "session")), "ok")
                        .unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while running(&manager) != 0 {
                        assert!(Instant::now() < deadline, "successor did not exit");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    let settle = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < settle {
                        let _ = dispatcher.tick(&cfg, &mut inbox, &fake);
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    assert_eq!(inbox.manager()["generation"], 2, "{}", inbox.manager());
                    assert_eq!(running(&manager), 0);
                    // Five minutes pass: age the recorded replacement rather than the clock.
                    let mut aged = inbox.manager().clone();
                    let last = aged["history"].as_array_mut().unwrap().last_mut().unwrap();
                    last["replaced_at"] = json!(last["replaced_at"].as_u64().unwrap() - 5 * 60_000);
                    inbox.set_manager(aged).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while !(inbox.manager()["generation"] == 3
                        && inbox.manager()["binding"].is_object())
                    {
                        let tick = dispatcher.tick(&cfg, &mut inbox, &fake);
                        assert!(
                            Instant::now() < deadline,
                            "backed-off replacement never resumed: {tick:?} {}",
                            inbox.manager()
                        );
                        std::thread::sleep(Duration::from_millis(75));
                    }
                    assert_eq!(running(&manager), 1);
                }
                return;
            }
            if std::env::var_os("SWARM_DISPATCHER_DRAFT_RACE_FIXTURE").is_some() {
                let mut attachment = Client::dial(&socket, &[]).unwrap();
                let lease = attachment.request("attach", Some(id), "lease").unwrap();
                attachment
                    .take_snapshot(lease["snapshot_len"].as_u64().unwrap() as usize)
                    .unwrap();
                let mut stream = attachment.stream();
                crate::ipc::wire::write_frame(
                    &mut stream,
                    runtime::DATA_IN,
                    b"unsubmitted dispatcher draft",
                )
                .unwrap();
                let state_dir = if rust.is_some() {
                    state.join("rust-v1")
                } else {
                    state.clone()
                };
                let marker = state_dir
                    .join(id.split_once('/').unwrap().1)
                    .join("direct-input-unresolved.json");
                let deadline = Instant::now() + Duration::from_secs(3);
                while !marker.exists() {
                    assert!(
                        Instant::now() < deadline,
                        "shim did not capture terminal draft"
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                let refusal = manager.send(&operation, &composer).unwrap_err();
                assert!(
                    refusal
                        .to_string()
                        .contains(crate::shim::manager_terminal::UNRESOLVED),
                    "{refusal}"
                );
                let receipt = manager.semantic_receipt(&operation, id).unwrap();
                assert_eq!(
                    receipt,
                    json!({"operation_id":operation,"session":id,"session_instance":instance,
                    "state":"rejected","rejection_code":crate::shim::manager_terminal::CODE})
                );
                let outcome = manager.input_status(&composer);
                if rust.is_some() {
                    assert_eq!(outcome.unwrap()["state"], "unknown");
                } else {
                    assert!(
                        outcome
                            .unwrap_err()
                            .to_string()
                            .contains("manager input outcome unavailable")
                    );
                }
                assert!(manager.send(&operation, &composer).is_err());
                assert_eq!(manager.semantic_receipt(&operation, id).unwrap(), receipt);
                if rust.is_some() {
                    assert_eq!(inbox.manager()["input"]["operation"], operation);
                    assert_eq!(inbox.manager()["input"]["composer"], composer);
                }
                return;
            }
            let park_fixture = std::env::var_os("SWARM_NATIVE_MAIL_PARK_FIXTURE").is_some();
            let queue_fixture = std::env::var_os("SWARM_NATIVE_DM_QUEUE_FIXTURE").is_some();
            let wake_fixture =
                park_fixture || std::env::var_os("SWARM_NATIVE_MAIL_WAKE_FIXTURE").is_some();
            let publish_files_fixture =
                std::env::var_os("SWARM_NATIVE_MAIL_PUBLISH_FILES_FIXTURE").is_some();
            if publish_files_fixture {
                std::fs::write(root.join(".fixture-mail-publish-files"), "").unwrap();
            }
            if wake_fixture || queue_fixture {
                std::fs::write(root.join(".fixture-mail-wake-enabled"), "").unwrap();
            }
            manager.send(&operation, &composer).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let turn = loop {
                let evidence = manager.input_status(&composer);
                if let Ok(evidence) = &evidence
                    && evidence["state"] == "running"
                {
                    break evidence.clone();
                }
                assert!(
                    Instant::now() < deadline,
                    "fixture did not produce observed native input: {evidence:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            };
            if rust.is_some() {
                let mut altered = composer.clone();
                altered["origin"]["installation_id"] = json!("other-installation");
                assert!(manager.send(&operation, &altered).is_err());
                let mut unbound = composer.clone();
                unbound.as_object_mut().unwrap().shift_remove("origin");
                unbound
                    .as_object_mut()
                    .unwrap()
                    .shift_remove("manager_admission");
                let mut owner = manager.dial().unwrap();
                assert!(
                    owner
                        .request_body(
                            json!({"op":"semantic_send","body_version":1,"operation_id":operation,
                    "session_id":id,"composer_send":unbound}),
                            "ok"
                        )
                        .is_err()
                );
                assert!(
                    owner
                        .request_body(
                            json!({"op":"send_input","session_id":id,
                    "send_input":{"text":"raw fixture refusal"}}),
                            "ok"
                        )
                        .is_err()
                );
            }
            let session = &native["binding"]["native_session_id"];
            let host = json!({"callId":"fixture-native-call","threadId":session,"sessionId":session,
                "x-codex-turn-metadata":{"turn_id":turn["native_turn_id"],"thread_id":session,"session_id":session}});
            let mut args =
                json!({"output_id":"final","sequence":1,"text":"go-fixture text","final":true});
            args.sort_all_objects();
            let proof = manager
                .prove_publication(
                    &composer,
                    "publish",
                    &super::super::receipt::hash(&args).unwrap(),
                    &host,
                )
                .unwrap();
            assert_eq!(
                proof["native_input_id"],
                composer["manager_admission"]["nonce"]
            );
            assert_eq!(proof["native_call_id"], "fixture-native-call");
            if let Some(binary) = rust.as_ref() {
                drop(_listener);
                let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                    .unwrap()
                    .unwrap();
                let fake = FixtureAudience {
                    source,
                    posts: std::cell::RefCell::new(Vec::new()),
                    file_ack: Default::default(),
                    forwarded_revocation: None,
                    source_deletion: None,
                };
                let local = id.split_once('/').unwrap().1;
                let mut retained_worker = None;
                if std::env::var_os("SWARM_NATIVE_MAIL_FIXTURE").is_some() {
                    let owner =
                        runtime::read_json(&state.join("rust-v1").join(local).join("session.json"))
                            .unwrap();
                    let proof = crate::supervisor::mail::proof(field(&owner, "token"), "spawn");
                    let attempt = format!("launch:{}:{:032x}", crate::ipc::spawn::now_ms(), 47);
                    let document = root.join("fixture-delegate.md");
                    std::fs::write(
                        &document,
                        "# Fixture delegation\nUse your own worker note.\n",
                    )
                    .unwrap();
                    let launch_worker = || {
                        Command::new(binary)
                            .env_clear()
                            .env("HOME", &root)
                            .env("TMPDIR", &root)
                            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                            .env("SWARM_DAEMON_STATE", &state)
                            .env("SWARM_DAEMON_SOCK", &socket)
                            .env("SWARM_SESSION_ID", local)
                            .env("SWARM_DISPATCHER_SPAWN_PROOF", &proof)
                            .arg("spawn")
                            .arg("--cli")
                            .arg("codex")
                            .arg("--dir")
                            .arg(&root)
                            .args([
                                "--name",
                                "fixture-worker",
                                "--worktree=false",
                                "--delegate",
                                document.to_str().unwrap(),
                                "--operation-id",
                                &attempt,
                            ])
                            .output()
                            .unwrap()
                    };
                    let worker = launch_worker();
                    assert!(
                        worker.status.success(),
                        "worker launch: {}",
                        String::from_utf8_lossy(&worker.stderr)
                    );
                    let worker = String::from_utf8(worker.stdout).unwrap().trim().to_owned();
                    let replay = launch_worker();
                    assert!(replay.status.success());
                    assert_eq!(String::from_utf8(replay.stdout).unwrap().trim(), worker);
                    let worker_local = worker.split_once('/').unwrap().1;
                    let meta = runtime::read_json(
                        &state
                            .join("rust-v1")
                            .join(worker_local)
                            .join("session.json"),
                    )
                    .unwrap();
                    assert_eq!(meta["name"], "DSP-fixture-worker");
                    assert_eq!(meta["mailbox"]["attempt"], attempt);
                    assert_eq!(meta["mailbox"]["parent"], local);
                    let worker_proof =
                        crate::supervisor::mail::proof(field(&meta, "token"), "worker");
                    let cli = |args: &[&str], credential: &str| {
                        Command::new(binary)
                            .arg("teammate")
                            .args(args)
                            .env_clear()
                            .env(crate::teammate::SOCKET_ENV, &socket)
                            .env(crate::teammate::PROOF_ENV, credential)
                            .env("SWARM_SESSION_ID", worker_local)
                            .output()
                            .unwrap()
                    };
                    let decode = |out: std::process::Output| {
                        assert!(
                            out.status.success(),
                            "teammate: {}",
                            String::from_utf8_lossy(&out.stderr)
                        );
                        serde_json::from_slice::<Value>(&out.stdout).unwrap()
                    };
                    let submitted = decode(cli(
                        &["message", "--kind", "needs-input", "--text", "Which path?"],
                        &worker_proof,
                    ));
                    let note = field(&submitted, "id");
                    assert_eq!(submitted["state"], "queued");
                    assert!(
                        !cli(&["receipt", "--id", note], &"a".repeat(64))
                            .status
                            .success()
                    );
                    assert_eq!(
                        decode(cli(
                            &[
                                "message",
                                "--id",
                                note,
                                "--kind",
                                "needs-input",
                                "--text",
                                "Which path?"
                            ],
                            &worker_proof
                        )),
                        submitted
                    );
                    let mut invoke = |tool: &str, call_id: &str, arguments: Value| {
                        let mut meta = host.clone();
                        meta["callId"] = json!(call_id);
                        let mut proxy = Command::new(binary)
                            .arg("manager-mcp")
                            .arg(&bridge_socket)
                            .arg(&auth)
                            .arg(field(&native["binding"], "conversation_id"))
                            .arg(local)
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .stderr(Stdio::null())
                            .spawn()
                            .unwrap();
                        writeln!(
                            proxy.stdin.take().unwrap(),
                            "{}",
                            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                            "params":{"name":tool,"arguments":arguments,"_meta":meta}})
                        )
                        .unwrap();
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while proxy.try_wait().unwrap().is_none() {
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            assert!(Instant::now() < deadline, "mailbox tool did not answer");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        let result = decode(proxy.wait_with_output().unwrap());
                        assert!(result["result"]["isError"].is_null(), "{result}");
                        serde_json::from_str::<Value>(
                            result["result"]["content"][0]["text"].as_str().unwrap(),
                        )
                        .unwrap()
                    };
                    let listed = invoke("swarm_read_note", "fixture-mail-list", json!({}));
                    assert_eq!(listed["notes"][0]["id"], note);
                    let answer = invoke(
                        "swarm_reply",
                        "fixture-mail-reply",
                        json!({"text":"Use src"}),
                    );
                    assert_eq!(answer["id"], note);
                    assert_eq!(
                        decode(cli(&["receipt", "--id", note], &worker_proof))["state"],
                        "answered"
                    );
                    let readback = decode(cli(&["reply", "--id", note], &worker_proof));
                    assert_eq!(readback["text"], "Use src");
                    assert_eq!(
                        decode(cli(&["reply", "--id", note], &worker_proof)),
                        readback
                    );
                    if park_fixture {
                        retained_worker = Some((worker_local.to_owned(), worker_proof.clone()));
                    }
                    if !publish_files_fixture && !park_fixture {
                        let complete = decode(cli(
                            &["message", "--kind", "complete", "--text", "Finished"],
                            &worker_proof,
                        ));
                        let listed = invoke("swarm_read_note", "fixture-mail-list", json!({}));
                        assert_eq!(listed["notes"][0]["id"], complete["id"]);
                    }
                    if !park_fixture
                        && std::env::var_os("SWARM_NATIVE_MAIL_FILES_FIXTURE").is_some()
                    {
                        let csv = root.join("data.csv");
                        let pdf = root.join("report.pdf");
                        std::fs::write(&csv, "source,result\nfixture,ok\n").unwrap();
                        std::fs::write(&pdf, "%PDF-1.7\n").unwrap();
                        let receipt = decode(cli(
                            &[
                                "message",
                                "--kind",
                                "complete",
                                "--file",
                                csv.to_str().unwrap(),
                                "--file",
                                pdf.to_str().unwrap(),
                            ],
                            &worker_proof,
                        ));
                        let note = receipt["id"].as_str().unwrap();
                        assert_eq!(receipt["files"].as_array().unwrap().len(), 2);
                        std::fs::write(&csv, "edited after queue").unwrap();
                        assert_eq!(
                            decode(cli(&["receipt", "--id", note], &worker_proof)),
                            receipt
                        );
                        let listed = invoke("swarm_read_note", "fixture-mail-list", json!({}));
                        assert!(
                            listed["notes"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .any(|entry| entry["id"] == note
                                    && entry["files"] == receipt["files"])
                        );
                    }
                }
                let mut proxy = Command::new(binary)
                    .arg("manager-mcp")
                    .arg(&bridge_socket)
                    .arg(&auth)
                    .arg(field(&native["binding"], "conversation_id"))
                    .arg(local)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let mut to_proxy = proxy.stdin.take().unwrap();
                writeln!(
                    to_proxy,
                    "{}",
                    json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                    "params":{"name":"publish","arguments":args,"_meta":host}})
                )
                .unwrap();
                drop(to_proxy);
                let deadline = Instant::now() + Duration::from_secs(5);
                while fake.posts.borrow().is_empty() {
                    dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                    assert!(
                        Instant::now() < deadline,
                        "native tool never reached scoped publication"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                let response = proxy.wait_with_output().unwrap();
                assert!(response.status.success());
                let receipt: Value = serde_json::from_slice(&response.stdout).unwrap();
                assert!(receipt["result"]["isError"].is_null());
                assert!(!String::from_utf8_lossy(&response.stdout).contains(&"a".repeat(64)));
                let posts = fake.posts.borrow();
                assert_eq!(posts.len(), 1);
                assert_eq!(posts[0].1, "go-fixture text");
                let original_publication = posts[0].0.clone();
                assert_eq!(
                    inbox.publication(&original_publication)["rest_acknowledged"],
                    true
                );
                drop(posts);
                if queue_fixture {
                    assert_eq!(manager.input_status(&composer).unwrap()["state"], "running");
                    let mut follow_up = fake.source.clone();
                    follow_up["id"] = json!("409");
                    follow_up["content"] = json!("Please answer this follow-up");
                    inbox.admit(&follow_up).unwrap().unwrap();

                    for _ in 0..3 {
                        dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                        assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "409");
                        assert_eq!(inbox.manager()["input"]["operation"], operation);
                        assert_eq!(inbox.manager()["generation"], 1);
                        assert!(inbox.manager()["retirement"].is_null());
                    }
                    let read_notes =
                        |dispatcher: &super::super::dispatcher::Dispatcher,
                         inbox: &mut super::super::receipt::Inbox,
                         audience: &FixtureAudience| {
                            let mut authority = host.clone();
                            authority["callId"] = json!("fixture-mail-list");
                            let mut proxy = Command::new(binary)
                                .arg("manager-mcp")
                                .arg(&bridge_socket)
                                .arg(&auth)
                                .arg(field(&native["binding"], "conversation_id"))
                                .arg(local)
                                .stdin(Stdio::piped())
                                .stdout(Stdio::piped())
                                .stderr(Stdio::null())
                                .spawn()
                                .unwrap();
                            writeln!(
                                proxy.stdin.take().unwrap(),
                                "{}",
                                json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                            "params":{"name":"swarm_read_note","arguments":{},"_meta":authority}})
                            )
                            .unwrap();
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while proxy.try_wait().unwrap().is_none() {
                                dispatcher.tick(&cfg, inbox, audience).unwrap();
                                assert!(
                                    Instant::now() < deadline,
                                    "authenticated read did not answer"
                                );
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            let output = proxy.wait_with_output().unwrap();
                            assert!(output.status.success());
                            let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
                            assert!(reply["result"]["isError"].is_null(), "{reply}");
                            serde_json::from_str::<Value>(
                                reply["result"]["content"][0]["text"].as_str().unwrap(),
                            )
                            .unwrap()
                        };
                    let first = read_notes(&dispatcher, &mut inbox, &fake);
                    assert!(first["notes"].is_array(), "{first}");
                    assert_eq!(
                        first["dispatcher_notice"],
                        "A new Discord message is waiting. Finish this turn at the next safe point so it can be delivered."
                    );
                    assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "409");
                    assert_eq!(inbox.manager()["input"]["operation"], operation);
                    assert_eq!(fake.posts.borrow().len(), 1);
                    drop(dispatcher);
                    drop(inbox);
                    let mut inbox = super::super::receipt::Inbox::open(&enrollment, &cfg).unwrap();
                    let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                        .unwrap()
                        .unwrap();
                    let following = FixtureAudience {
                        source: follow_up,
                        posts: Default::default(),
                        file_ack: Default::default(),
                        forwarded_revocation: None,
                        source_deletion: None,
                    };
                    let repeated = read_notes(&dispatcher, &mut inbox, &following);
                    assert!(repeated["notes"].is_array(), "{repeated}");
                    assert!(repeated.get("dispatcher_notice").is_none(), "{repeated}");
                    assert_eq!(inbox.next_prepared().unwrap()["route"]["message_id"], "409");
                    assert_eq!(inbox.manager()["input"]["operation"], operation);
                    assert!(following.posts.borrow().is_empty());

                    std::fs::write(root.join(".fixture-mail-complete"), "").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        dispatcher.tick(&cfg, &mut inbox, &following).unwrap();
                        let next = &inbox.manager()["input"];
                        if next["source_id"] == "409" && !next["turn_id"].is_null() {
                            assert_ne!(next["operation"], operation);
                            assert_ne!(next["turn_id"], turn["native_turn_id"]);
                            assert_eq!(inbox.manager()["generation"], 1);
                            assert_eq!(inbox.publication(&original_publication)["state"], "sent");
                            assert!(following.posts.borrow().is_empty());
                            assert!(inbox.next_prepared().is_none());
                            eprintln!(
                                "witness: acknowledged publication, pending DM and active turn survive dispatcher restart; exact native completion releases the pending DM into a distinct turn"
                            );
                            break;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "follow-up did not start after exact native completion"
                        );
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    return;
                }
                if wake_fixture {
                    drop(dispatcher);
                    std::fs::write(root.join(".fixture-mail-complete"), "").unwrap();
                    let dispatcher = super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                        .unwrap()
                        .unwrap();
                    let dispatcher = if park_fixture {
                        let old_id = field(inbox.manager(), "session").to_owned();
                        let deadline = Instant::now() + Duration::from_secs(8);
                        let unclaimed = loop {
                            dispatcher.fixture_idle_elapsed();
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            let retirement = &inbox.manager()["retirement"];
                            if !retirement.is_null() {
                                break retirement.clone();
                            }
                            assert!(Instant::now() < deadline, "no idle retirement checkpoint");
                            std::thread::sleep(Duration::from_millis(30));
                        };
                        let mut late = fake.source.clone();
                        late["id"] = json!("408");
                        late["content"] = json!("Ingress just before retirement");
                        inbox.admit(&late).unwrap().unwrap();
                        dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                        assert!(inbox.manager()["retirement"].is_null());
                        assert_eq!(manager.retirement(&unclaimed, true).unwrap(), "unknown");
                        assert!(manager.retirement(&unclaimed, false).is_err());
                        inbox.withdraw("408").unwrap();
                        let deadline = Instant::now() + Duration::from_secs(12);
                        loop {
                            dispatcher.fixture_idle_elapsed();
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            let retirement = &inbox.manager()["retirement"];
                            if !retirement.is_null()
                                && manager.retirement(retirement, true).unwrap() == "retired"
                            {
                                break;
                            }
                            assert!(
                                Instant::now() < deadline,
                                "manager did not prove native retirement: {}",
                                inbox.manager()
                            );
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        let (worker, proof) = retained_worker.take().unwrap();
                        assert!(
                            manager
                                .dial()
                                .unwrap()
                                .sessions()
                                .unwrap()
                                .iter()
                                .any(|row| field(row, "id").ends_with(&format!("/{worker}"))
                                    && row["status"]["Process"] == "running")
                        );
                        let deadline = Instant::now() + Duration::from_secs(3);
                        while matches!(
                            manager.session(&old_id, &Value::Null, cfg.text("manager_cli")),
                            Ok(ManagerSession::Running(_))
                        ) {
                            assert!(
                                Instant::now() < deadline,
                                "supervisor did not project its confirmed manager exit"
                            );
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        drop(dispatcher);
                        std::fs::write(root.join(".fixture-parked-manager"), "").unwrap();
                        let completion = Command::new(binary)
                            .env_clear()
                            .env(crate::teammate::SOCKET_ENV, &socket)
                            .env(crate::teammate::PROOF_ENV, proof)
                            .env("SWARM_SESSION_ID", &worker)
                            .args([
                                "teammate",
                                "message",
                                "--kind",
                                "complete",
                                "--text",
                                "Finished after manager parked",
                            ])
                            .output()
                            .unwrap();
                        assert!(
                            completion.status.success(),
                            "{}",
                            String::from_utf8_lossy(&completion.stderr)
                        );
                        inbox = super::super::receipt::Inbox::open(&enrollment, &cfg).unwrap();
                        let dispatcher =
                            super::super::dispatcher::Dispatcher::open(&cfg, &enrollment)
                                .unwrap()
                                .unwrap();
                        let deadline = Instant::now() + Duration::from_secs(14);
                        loop {
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            if !inbox.manager()["binding"].is_null()
                                && inbox.manager()["generation"] == 2
                            {
                                break;
                            }
                            assert!(
                                Instant::now() < deadline,
                                "manager did not resume from parked predecessor"
                            );
                            std::thread::sleep(Duration::from_millis(30));
                        }
                        assert_ne!(inbox.manager()["session"], old_id);
                        assert_eq!(
                            inbox.manager()["binding"]["native_session_id"],
                            native["binding"]["native_session_id"]
                        );
                        assert_eq!(
                            std::fs::read_to_string(root.join(".fixture-resumed-thread")).unwrap(),
                            field(&native["binding"], "native_session_id")
                        );
                        let network = crate::providers::codex::WORKSPACE_NETWORK_OVERRIDE;
                        let args = |name| fs::read_to_string(root.join(name)).unwrap();
                        assert_eq!(
                            args(".fixture-manager-app-server-args")
                                .lines()
                                .filter(|arg| *arg == network)
                                .count(),
                            2
                        );
                        assert!(
                            args(".fixture-manager-fresh-viewer-args")
                                .lines()
                                .any(|arg| arg == network)
                        );
                        assert!(
                            !args(".fixture-manager-resumed-viewer-args")
                                .lines()
                                .any(|arg| arg == network)
                        );
                        dispatcher
                    } else {
                        dispatcher
                    };
                    let deadline = Instant::now() + Duration::from_secs(8);
                    let cancel = std::env::var_os("SWARM_NATIVE_MAIL_CANCEL_FIXTURE").is_some();
                    if cancel {
                        let prepared = std::env::var("SWARM_NATIVE_MAIL_CANCEL_FIXTURE").as_deref()
                            == Ok("prepared");
                        if prepared {
                            std::fs::write(root.join(".fixture-mail-hold-turn"), "").unwrap();
                        }
                        let lock = (!prepared).then(|| {
                            super::super::lock_manager_mail_effect(&dispatcher.scope(&cfg)).unwrap()
                        });
                        loop {
                            let attempt = dispatcher.tick(&cfg, &mut inbox, &fake);
                            if !inbox.manager()["input"]["worker_wake"].is_null() {
                                attempt.unwrap();
                                break;
                            }
                            attempt.unwrap();
                            assert!(
                                Instant::now() < deadline,
                                "did not reserve mailbox wake: {}, observed {:?}",
                                inbox.manager(),
                                manager.input_status(&composer)
                            );
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        let refused = inbox.manager()["input"]["composer"].clone();
                        assert_eq!(
                            manager.input_status(&refused).unwrap()["state"],
                            if prepared { "prepared" } else { "unknown" }
                        );
                        let mut withdrawal = fake.source.clone();
                        match std::env::var("SWARM_NATIVE_MAIL_CANCEL_FIXTURE").as_deref() {
                            Ok("edited") => {
                                withdrawal["content"] = json!("Edited after cutover");
                                withdrawal["edited_timestamp"] = json!("2026-01-01T00:00:00Z");
                            }
                            Ok("empty") => withdrawal["content"] = json!(""),
                            Ok("attachment") => withdrawal["attachments"] = json!([{"id":"430"}]),
                            _ => withdrawal["id"] = json!("407"),
                        }
                        let withdrawn = FixtureAudience {
                            source: withdrawal,
                            posts: Default::default(),
                            file_ack: Default::default(),
                            forwarded_revocation: None,
                            source_deletion: None,
                        };
                        dispatcher.tick(&cfg, &mut inbox, &withdrawn).unwrap();
                        assert_eq!(inbox.manager()["input"]["composer"], refused);
                        drop(lock);
                        dispatcher.tick(&cfg, &mut inbox, &withdrawn).unwrap();
                        if prepared {
                            assert_eq!(inbox.manager()["input"]["composer"], refused);
                            assert_eq!(
                                manager.input_status(&refused).unwrap()["state"],
                                "prepared"
                            );
                        } else {
                            assert!(inbox.manager()["input"].is_null());
                            assert_eq!(manager.input_status(&refused).unwrap()["state"], "unknown");
                            let mut replacement = fake.source.clone();
                            replacement["id"] = json!("407");
                            replacement["content"] = json!("Independent DM after withdrawn source");
                            let other = FixtureAudience {
                                source: replacement.clone(),
                                posts: Default::default(),
                                file_ack: Default::default(),
                                forwarded_revocation: None,
                                source_deletion: None,
                            };
                            inbox.admit(&replacement).unwrap().unwrap();
                            dispatcher.tick(&cfg, &mut inbox, &other).unwrap();
                            assert_eq!(inbox.manager()["input"]["source_id"], "407");
                            assert!(inbox.manager()["input"]["worker_wake"].is_null());
                        }
                    } else {
                        let wake = loop {
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            let wake = &inbox.manager()["input"];
                            if !wake["worker_wake"].is_null() && !wake["turn_id"].is_null() {
                                break wake.clone();
                            }
                            assert!(
                                Instant::now() < deadline,
                                "did not observe a mailbox wake: {}",
                                inbox.manager()
                            );
                            std::thread::sleep(Duration::from_millis(30));
                        };
                        assert_ne!(wake["turn_id"], turn["native_turn_id"]);
                        assert_eq!(wake["source_id"], "401");
                        assert_eq!(wake["starting_prompt"], "Inspect the next worker reply.");
                        assert!(field(&wake["composer"], "text").starts_with("Current owner settings (supersede earlier settings)\nInspect the next worker reply.\n\nCurrent input\n"));
                        let expected = if publish_files_fixture {
                            "Worker attached files"
                        } else {
                            "Finished"
                        };
                        assert!(field(&wake["composer"], "text").contains(expected));
                        for _ in 0..3 {
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            assert_eq!(inbox.manager()["input"], wake);
                        }
                        let current_local = field(inbox.manager(), "session")
                            .rsplit('/')
                            .next()
                            .unwrap()
                            .to_owned();
                        let mut wake_host = host.clone();
                        wake_host["callId"] = json!("fixture-wake-read");
                        wake_host["x-codex-turn-metadata"]["turn_id"] = wake["turn_id"].clone();
                        let mut proxy = Command::new(binary)
                            .arg("manager-mcp")
                            .arg(&bridge_socket)
                            .arg(&auth)
                            .arg(field(&native["binding"], "conversation_id"))
                            .arg(&current_local)
                            .stdin(Stdio::piped())
                            .stdout(Stdio::piped())
                            .spawn()
                            .unwrap();
                        writeln!(
                            proxy.stdin.take().unwrap(),
                            "{}",
                            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                        "params":{"name":"swarm_read_note","arguments":{},"_meta":wake_host}})
                        )
                        .unwrap();
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while proxy.try_wait().unwrap().is_none() {
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            assert!(Instant::now() < deadline, "wake note tool timed out");
                            std::thread::sleep(Duration::from_millis(15));
                        }
                        let response = proxy.wait_with_output().unwrap();
                        let result: Value = serde_json::from_slice(&response.stdout).unwrap();
                        assert!(result["result"]["isError"].is_null(), "{result}");
                        let selected: Value =
                            serde_json::from_str(field(&result["result"]["content"][0], "text"))
                                .unwrap();
                        assert_eq!(selected["id"], wake["worker_wake"]["id"]);
                        assert_eq!(selected["state"], "ingested");
                        if park_fixture {
                            let mut meta = host.clone();
                            meta["callId"] = json!("fixture-park-publish");
                            meta["x-codex-turn-metadata"]["turn_id"] = wake["turn_id"].clone();
                            let mut proxy = Command::new(binary)
                                .arg("manager-mcp")
                                .arg(&bridge_socket)
                                .arg(&auth)
                                .arg(field(&native["binding"], "conversation_id"))
                                .arg(&current_local)
                                .stdin(Stdio::piped())
                                .stdout(Stdio::piped())
                                .spawn()
                                .unwrap();
                            writeln!(proxy.stdin.take().unwrap(), "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                                "params":{"name":"publish","arguments":{"output_id":"park-final","sequence":1,
                                "text":"Worker finished after the manager parked","final":true},"_meta":meta}})).unwrap();
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while fake.posts.borrow().len() < 2 {
                                dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                                assert!(
                                    Instant::now() < deadline,
                                    "post-park publication timed out"
                                );
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            let response = proxy.wait_with_output().unwrap();
                            let result: Value = serde_json::from_slice(&response.stdout).unwrap();
                            assert!(result["result"]["isError"].is_null(), "{result}");
                            let posts = fake.posts.borrow();
                            assert_eq!(posts[1].1, "Worker finished after the manager parked");
                            assert_eq!(inbox.publication(&posts[1].0)["rest_acknowledged"], true);
                        }
                        if publish_files_fixture {
                            let ids: Vec<_> = selected["files"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|file| file["id"].clone())
                                .collect();
                            let mut meta = host.clone();
                            meta["callId"] = json!("fixture-wake-attachments");
                            meta["x-codex-turn-metadata"]["turn_id"] = wake["turn_id"].clone();
                            let mut proxy = Command::new(binary)
                                .arg("manager-mcp")
                                .arg(&bridge_socket)
                                .arg(&auth)
                                .arg(field(&native["binding"], "conversation_id"))
                                .arg(local)
                                .stdin(Stdio::piped())
                                .stdout(Stdio::piped())
                                .spawn()
                                .unwrap();
                            writeln!(proxy.stdin.take().unwrap(), "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                                "params":{"name":"publish","arguments":{"output_id":"file-final","sequence":1,
                                "text":"worker attachment fixture","final":true,"file_ids":ids},"_meta":meta}})).unwrap();
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while fake.file_ack.borrow().is_null() {
                                dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                                assert!(Instant::now() < deadline, "file publication timed out");
                                std::thread::sleep(Duration::from_millis(15));
                            }
                            let response = proxy.wait_with_output().unwrap();
                            let result: Value = serde_json::from_slice(&response.stdout).unwrap();
                            assert!(result["result"]["isError"].is_null(), "{result}");
                            let ack = fake.file_ack.borrow();
                            let nonce = field(&ack, "nonce");
                            assert_eq!(inbox.publication(nonce)["state"], "uncertain");
                            dispatcher.tick(&cfg, &mut inbox, &fake).unwrap();
                            let mut incomplete = ack.clone();
                            incomplete["attachments"].as_array_mut().unwrap().pop();
                            assert!(
                                !inbox
                                    .observe(
                                        &incomplete,
                                        super::super::receipt::Observation::Gateway
                                    )
                                    .unwrap()
                            );
                            assert!(
                                inbox
                                    .observe(&ack, super::super::receipt::Observation::Gateway)
                                    .unwrap()
                            );
                            assert_eq!(inbox.publication(nonce)["state"], "sent");
                        }
                    }
                    assert_eq!(
                        fake.posts.borrow().len(),
                        if publish_files_fixture || park_fixture {
                            2
                        } else {
                            1
                        }
                    );
                }
            }
            let mut stale = host;
            stale["x-codex-turn-metadata"]["turn_id"] = json!("old-turn");
            assert!(
                manager
                    .prove_publication(
                        &composer,
                        "publish",
                        &super::super::receipt::hash(&args).unwrap(),
                        &stale
                    )
                    .is_err()
            );
        }
        let mut different = request.clone();
        different["manager"]["conversation_id"] = json!("discord-teammate-different");
        assert!(
            manager
                .launch(&operation, &different, &Value::Null)
                .is_err()
        );
        if std::env::var_os("SWARM_DISPATCHER_INPUT_FIXTURE").is_some() {
            dispatcher_input_routes(
                &go,
                &_cleanup,
                &manager,
                id,
                field(&row["capabilities"], "session_instance"),
                rust.is_some(),
            );
        }
    }
}
