pub(crate) mod agy_handoff;
mod handoff;
mod hermes;
pub(super) use hermes::unknown_native_status as hermes_viewer_unavailable_status;
pub(super) mod maintenance;
pub(super) mod manager_recovery;
mod manager_retire;
pub(super) use manager_retire::retire_deleted;
mod manager_runtime;
mod opencode_handoff;
pub(crate) mod recovery;
pub(super) mod roster;
pub(crate) use roster::resume_source;

use super::runtime::{self, IO_TIMEOUT, SHIM_VERSION};
use crate::ipc::field;
use crate::providers::{self, LaunchPlan, codex_receipt, opencode};
use crate::schedule::{Launch, Result as ScheduleResult, WorkerState, worker};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::env;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Includes the time to load a large native conversation and prove its identity.
pub(crate) const NATIVE_READY: Duration = Duration::from_secs(85);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Running,
    Exited,
    Lost,
}

/// Reusable admission checks. Constructing a provider launch can execute its binary,
/// so previews stop here and never serialize the request or its environment.
struct CheckedResume {
    request: Value,
    binding: Value,
    history: fs::File,
    version: String,
}

pub(super) struct Prepared {
    pub(super) lineage: Value,
    isolated: bool,
    pub(super) durable_checkout: bool,
    pub cwd: PathBuf,
    label: String,
    tag: String,
    cols: u16,
    rows: u16,
    pub(super) provider: LaunchPlan,
    pub(super) resume: Value,
    pub(super) claude_resume: Value,
    pub(super) claude_profile: Value,
    pub(super) codex_resume: Value,
    codex_options: Value,
    agy_launch: Value,
    pub(super) go_rollback: Value,
    scheduled: Option<(worker::Binding, Value)>,
    mailbox: Value,
    manager: Value,
}

impl Prepared {
    pub(super) fn bind_go_rollback(&mut self, request: &Value) -> io::Result<()> {
        if !matches!(self.provider.agent, "claude" | "agy" | "codex")
            || !self.agy_launch["options"]["resume_conversation_id"].is_null()
            || !self.agy_launch["resumed_from"].is_null()
            || self.isolated
            || self.lineage != json!({})
            || !self.manager.is_null()
            || !self.mailbox.is_null()
            || self.scheduled.is_some()
            || !self.claude_resume.is_null()
            || !self.resume.is_null()
            || !self.codex_resume.is_null()
        {
            return Err(io::Error::other(
                "stopped rollback supports fresh ordinary, non-worktree Claude, agy or Codex launches",
            ));
        }
        self.go_rollback = json!({"schema":1, "options":request["launch"]["options"],
            "env":self.provider.env.iter().map(|(key,value)| format!("{key}={value}")).collect::<Vec<_>>()});
        if self.provider.agent == "codex" {
            if !self.provider.stable_release {
                return Err(io::Error::other(
                    "Codex rollback requires a stable qualified release",
                ));
            }
            if self.provider.env.iter().any(|(key, value)| {
                matches!(key.as_str(), "OPENAI_API_KEY" | "CODEX_HOME") && !value.is_empty()
            }) {
                return Err(io::Error::other(
                    "Codex rollback requires the default native account origin",
                ));
            }
            self.go_rollback["cli_identity"] = super::stopped_go::export::codex::legacy_identity(
                &self.provider.executable,
                &self.provider.version,
                &self.provider.identity,
            )?;
            self.go_rollback["codex_profile"] = providers::codex_continuity::profile(
                &self.provider.env,
                &self.cwd,
                &self.codex_options,
            )?;
        }
        Ok(())
    }

    pub(super) fn bind_mail(&mut self, scope: Value) {
        self.mailbox = scope;
    }
    pub(super) fn bind_manager(&mut self, mut scope: Value) -> io::Result<()> {
        let claude = self.provider.agent == "claude";
        if !providers::manager_version(self.provider.agent, &self.provider.version) {
            return Err(io::Error::other(
                "manager requires a qualified native-turn runtime",
            ));
        }
        let home = self
            .provider
            .env
            .iter()
            .find(|(name, _)| name == "HOME")
            .map(|(_, home)| PathBuf::from(home))
            .ok_or_else(|| io::Error::other("manager requires native account HOME"))?;
        scope["account"] = json!(if claude {
            if self.provider.env.iter().any(|(key, value)| {
                !value.is_empty()
                    && matches!(
                        key.as_str(),
                        "ANTHROPIC_API_KEY"
                            | "ANTHROPIC_AUTH_TOKEN"
                            | "ANTHROPIC_BASE_URL"
                            | "CLAUDE_CODE_OAUTH_TOKEN"
                    )
            }) {
                return Err(io::Error::other(
                    "Claude manager refuses explicit API credential substitution",
                ));
            }
            providers::claude::manager_account(&home, &scope["claude_gateway"])?
        } else {
            super::manager::account(&home)?
        });
        let resume = super::manager::native_resume(&scope).cloned();
        if scope["discussion_slot"].is_string()
            && !scope["resume_request"].is_null()
            && (scope["resume_request"]["replacement"] == super::manager::QUOTA_REPLACEMENT
                || scope["resume_request"]["binding"]["login_epoch"] != scope["account"]
                || scope["resume_request"]["binding"]["provider"] != self.provider.agent)
        {
            return Err(io::Error::other(
                "voice discussion cannot switch native accounts or providers",
            ));
        }
        if !claude
            && resume
                .as_ref()
                .is_some_and(|resume| resume["replacement"] == super::manager::QUOTA_REPLACEMENT)
            && self.provider.env.iter().any(|(key, value)| {
                matches!(key.as_str(), "OPENAI_API_KEY" | "CODEX_HOME") && !value.is_empty()
            })
        {
            return Err(io::Error::other(
                "quota recovery requires the ambient Codex login",
            ));
        }
        if let Some(resume) = resume {
            let predecessor = &resume["binding"];
            let native = field(predecessor, "native_session_id");
            if predecessor["login_epoch"] != scope["account"]
                || !codex_receipt::canonical_thread(native)
            {
                return Err(io::Error::other(
                    "manager successor cannot resume a different native account or thread",
                ));
            }
            if claude {
                let retained = scope["claude_resume"].clone();
                if retained["conversation_id"] != native
                    || retained["resumed_from"] != predecessor["session"]
                {
                    return Err(io::Error::other(
                        "Claude successor lacks its exact retained transcript",
                    ));
                }
                self.claude_resume = retained;
                self.provider
                    .argv
                    .extend(["--resume".to_owned(), native.to_owned()]);
            } else {
                self.provider
                    .argv
                    .splice(0..0, ["resume".to_owned(), native.to_owned()]);
            }
        }
        scope["account_home"] = json!(home);
        if claude {
            providers::claude::verify_manager_origin(&scope, &self.cwd)?;
        }
        self.manager = scope;
        Ok(())
    }
}

struct Labels {
    name: String,
    tag: String,
    schedule_projected: bool,
    scheduled_completed: bool,
}

pub(super) fn sanitize_name(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(64).collect()
}

pub(super) struct Session {
    pub id: String,
    pub(super) dir: PathBuf,
    pub(super) notification_gate: Mutex<()>,
    pub(super) recovery_gate: Mutex<()>,
    pub(super) supervision_pending: std::sync::atomic::AtomicBool,
    token: String,
    mailbox: Value,
    manager: Value,
    pub(super) agent: String,
    resumed_from: Option<String>,
    reserved_conversation: Option<String>,
    ordinary_native: bool,
    abandoned_resume: std::sync::atomic::AtomicBool,
    stopped_hint: OnceLock<super::discussions::Hint>,
    worker_native_installation: Option<String>,
    hermes_native: bool,
    hermes_authority: Mutex<()>,
    cwd: String,
    effective: PathBuf,
    pub(super) lineage: Value,
    pub(super) owner_interactive: bool,
    labels: Mutex<Labels>,
    created: String,
    state: Mutex<(Phase, String)>,
    proven_owner: OnceLock<(u32, u64)>,
    launch_plan: Mutex<Option<(LaunchPlan, Value)>>,
    pub(super) schedule: Option<worker::Binding>,
    observed_status: Mutex<Option<Value>>,
    context_guard_view: Mutex<Option<Value>>,
    opened: Instant,
}

pub(super) enum LiveSessionState {
    Inactive,
    Starting,
    Blocked(String),
    Live(crate::upgrade::live_journal::ExpectedSession),
}

impl Session {
    pub(super) fn load(dir: PathBuf) -> io::Result<Self> {
        runtime::check_private_dir(&dir)?;
        let data = runtime::read_json(&dir.join("session.json"))?;
        let id = field(&data, "id");
        let token = field(&data, "token");
        let created = field(&data, "created_at");
        let name = field(&data, "name");
        let cwd = field(&data, "cwd");
        let hermes_native =
            data["provider"]["name"] == "hermes" && data["provider"]["mode"] == "shared-native";
        if data["schema"] != (if hermes_native { 2 } else { 1 })
            || !runtime::valid_id(id)
            || dir.file_name().and_then(|name| name.to_str()) != Some(id)
            || !runtime::valid_id(token)
            || created.is_empty()
            || !data["name"].is_string()
            || cwd.is_empty()
        {
            return Err(io::Error::other("unproven Rust session reservation"));
        }
        let schedule = worker::read_binding(&data)?;
        Ok(Self {
            dir,
            notification_gate: Mutex::new(()),
            recovery_gate: Mutex::new(()),
            supervision_pending: std::sync::atomic::AtomicBool::new(false),
            id: id.into(),
            token: token.into(),
            manager: data["manager"].clone(),
            mailbox: data["mailbox"].clone(),
            agent: match field(&data["provider"], "name") {
                "codex" => "codex",
                "agy" => "agy",
                "opencode" => "opencode",
                "hermes" => "hermes",
                _ => "claude",
            }
            .into(),
            resumed_from: resume_source(&data).map(str::to_owned),
            stopped_hint: OnceLock::new(),
            ordinary_native: ordinary_viewer(&data)
                && matches!(field(&data["provider"], "name"), "claude" | "codex"),
            abandoned_resume: std::sync::atomic::AtomicBool::new(false),
            reserved_conversation: data["codex_resume"]["thread"]
                .as_str()
                .or_else(|| data["claude_resume"]["conversation_id"].as_str())
                .or_else(|| data["schedule_claude_conversation"].as_str())
                .or_else(|| data["opencode_resume"]["rootID"].as_str())
                .or_else(|| data["agy_launch"]["options"]["resume_conversation_id"].as_str())
                .or_else(|| data["lineage"]["classic_hermes_resume"]["conversation"].as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            worker_native_installation: data["provider"][if data["provider"]["name"] == "claude" {
                "claude_native_installation"
            } else {
                "agy_native_installation"
            }]
            .as_str()
            .map(str::to_owned),
            hermes_native,
            hermes_authority: Mutex::new(()),
            cwd: cwd.into(),
            lineage: data["lineage"].clone(),
            owner_interactive: unrestricted_owner(&data),
            effective: PathBuf::from(data["checkout"]["path"].as_str().unwrap_or(cwd)),
            labels: Mutex::new(Labels {
                name: name.into(),
                tag: field(&data, "tag").into(),
                schedule_projected: data["schedule_projected"] == true,
                scheduled_completed: data["scheduled_completed"] == true,
            }),
            created: created.into(),
            state: Mutex::new((Phase::Lost, created.into())),
            proven_owner: OnceLock::new(),
            launch_plan: Mutex::new(None),
            schedule,
            observed_status: Mutex::new(None),
            context_guard_view: Mutex::new(None),
            opened: Instant::now(),
        })
    }

    pub(super) fn prepare(request: &Value) -> io::Result<Prepared> {
        Self::prepare_bound(request, None)
    }

    pub(super) fn prepare_bound(request: &Value, source: Option<&Self>) -> io::Result<Prepared> {
        Self::prepare_with_executable(request, source, None)
    }

    pub(super) fn prepare_go_codex(
        request: &Value,
        executable: Option<&Path>,
    ) -> io::Result<Prepared> {
        Self::prepare_with_executable(request, None, executable)
    }

    fn prepare_with_executable(
        request: &Value,
        source: Option<&Self>,
        executable: Option<&Path>,
    ) -> io::Result<Prepared> {
        let req = &request["launch"];
        if !req.is_object() {
            return Err(io::Error::other("missing request"));
        }
        let valid_optional =
            |key, valid: fn(&Value) -> bool| req[key].is_null() || valid(&req[key]);
        if ![
            "agent",
            "cwd",
            "name",
            "tag",
            "profile",
            "initial_prompt",
            "resume_from",
        ]
        .into_iter()
        .all(|key| valid_optional(key, Value::is_string))
            || !valid_optional("worktree", Value::is_boolean)
            || !valid_optional("env", |value| {
                value
                    .as_array()
                    .is_some_and(|env| env.iter().all(Value::is_string))
            })
            || !valid_optional("options", Value::is_object)
            || !(request["operation_id"].is_null() || request["operation_id"].is_string())
        {
            return Err(io::Error::other("invalid launch field type"));
        }
        if !["cols", "rows"].into_iter().all(|key| {
            valid_optional(key, |value| {
                value
                    .as_u64()
                    .is_some_and(|n| n <= u64::from(runtime::MAX_PTY_DIMENSION))
            })
        }) {
            return Err(io::Error::other("cols/rows out of range"));
        }
        if !field(request, "operation_id").is_empty()
            || req.as_object().unwrap().iter().any(|(key, value)| {
                !matches!(
                    key.as_str(),
                    "agent"
                        | "cwd"
                        | "spawned_from"
                        | "spawn_intent"
                        | "supervision"
                        | "name"
                        | "tag"
                        | "profile"
                        | "env"
                        | "initial_prompt"
                        | "cols"
                        | "rows"
                        | "options"
                        | "worktree"
                ) && !value.is_null()
            })
            || req["options"].as_object().is_some_and(|options| {
                options.iter().any(|(key, value)| {
                    let agent = field(req, "agent");
                    let supported = key == "model"
                        || (agent == "codex" && key == "sandbox")
                        || (agent == "opencode" && key == "agent")
                        || (agent == "agy"
                            && matches!(key.as_str(), "mode" | "resume_conversation_id"))
                        || (agent == "hermes"
                            && (providers::hermes::OPTIONS.contains(&key.as_str())
                                || key == "resume_from"
                                || (key == "resume_relocate"
                                    && source.is_some()
                                    && value == "true")))
                        || (matches!(agent, "agy" | "claude" | "claude-code")
                            && key == "dangerously-skip-permissions");
                    !supported || !value.is_string()
                })
            })
        {
            return Err(io::Error::other("unsupported launch options"));
        }
        let requested = Path::new(field(req, "cwd"));
        let cwd = match source {
            Some(source) if req["options"]["resume_relocate"].is_null() => {
                source.resume_directory()?
            }
            Some(_) if !requested.is_absolute() => {
                return Err(io::Error::other(
                    "resume: relocation directory must be absolute",
                ));
            }
            _ => requested,
        };
        if !cwd.is_dir() {
            return Err(io::Error::other("cwd is not an existing directory"));
        }
        let mut cwd = fs::canonicalize(cwd)?;
        if cwd.to_str().is_none() {
            return Err(io::Error::other("cwd is not representable as UTF-8"));
        }
        let mut label = sanitize_name(field(req, "name"));
        let mut launch = req.clone();
        if let Some(source) = source {
            if field(req, "agent") != "hermes" || source.agent != "hermes" {
                return Err(io::Error::other(
                    "unsupported saved-session resume provider",
                ));
            }
            source.hermes_resume(&mut launch, &mut cwd)?;
            if label.is_empty() {
                label = source.labels.lock().unwrap().name.clone();
            }
        }
        let mut environment = runtime::launch_env(&req["env"]);
        let mut lineage = json!({});
        if let Some(name) = req["profile"].as_str() {
            if !matches!(field(req, "agent"), "claude" | "claude-code") {
                return Err(io::Error::other("launch profiles require Claude"));
            }
            environment.retain(|(key, _)| key != "ANTHROPIC_API_KEY");
            lineage["launch_profile"] = crate::launch_profiles::bind(&environment, name)?;
        }
        let provider = providers::prepare_with_executable(
            field(req, "agent"),
            &cwd,
            &label,
            &launch,
            environment,
            executable,
        )?;
        let claude_profile = if let Some(saved) = lineage.get("launch_profile") {
            let profile = providers::claude::launch_profile(
                &provider.env,
                &req["env"],
                &req["options"],
                Some(saved),
            )?;
            providers::claude::settings_authority(Path::new(field(&profile, "home")), &cwd, true)?;
            profile
        } else if provider.agent == "claude" {
            providers::claude::profile(&provider.env, &req["env"], &req["options"])
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let (cols, rows) = runtime::dims(req);
        let isolated = req["worktree"] == true;
        if isolated && !crate::workspace::is_repo(&cwd) {
            return Err(io::Error::other("worktree: cwd is not a git repository"));
        }
        let mut tag = sanitize_name(field(req, "tag")).trim().to_owned();
        if let Some(original) = source {
            if tag.is_empty() {
                tag = original.labels.lock().unwrap().tag.clone();
            }
            if original.hermes_native {
                lineage["hermes_native_resume"] = json!({"source": original.id});
            } else {
                lineage["classic_hermes_resume"] = json!({"conversation":launch["resume_conversation_id"],
                    "source":original.id,"instance":original.incarnation(),
                    "relocated":req["options"]["resume_relocate"] == "true"});
            }
        }

        for key in ["spawned_from", "spawn_intent", "supervision"] {
            if !field(req, key).is_empty() {
                lineage[key] = req[key].clone();
            }
        }
        Ok(Prepared {
            lineage,
            isolated,
            durable_checkout: false,
            tag,
            cwd,
            label,
            cols,
            rows,
            agy_launch: if provider.agent == "agy" {
                json!({"options": req["options"], "resumed_from": request["resolved_agy_source"]})
            } else {
                Value::Null
            },
            go_rollback: Value::Null,
            resume: Value::Null,
            claude_resume: Value::Null,
            claude_profile,
            codex_resume: Value::Null,
            codex_options: if provider.agent == "codex" {
                req["options"].clone()
            } else {
                Value::Null
            },
            provider,
            scheduled: None,
            manager: Value::Null,
            mailbox: Value::Null,
        })
    }

    pub(super) fn scheduled_provider_available(agent: &str, cwd: &Path) -> ScheduleResult<()> {
        let plan = Self::prepare(&json!({"launch":{"agent":agent,"cwd":cwd}}))?;
        Self::qualify_scheduled(&plan.provider)
    }

    fn qualify_scheduled(provider: &LaunchPlan) -> ScheduleResult<()> {
        match provider.agent {
            "codex" if providers::codex::managed(&provider.version) => Ok(()),
            "codex" => Err("scheduled Codex requires its managed App Server".into()),
            "claude" if providers::claude::scheduled(&provider.version) => Ok(()),
            "claude" => {
                Err("scheduled Claude requires a qualified terminal and hook version".into())
            }
            "agy" if provider.agy_acp => Ok(()),
            "agy" => Err(
                "scheduled agy runs require Antigravity CLI 1.5.12 or newer on the executor".into(),
            ),
            _ => Err("provider has no qualified schedule runtime".into()),
        }
    }

    pub(super) fn prepare_scheduled(
        launch: &Launch<'_>,
        socket: &Path,
    ) -> ScheduleResult<Prepared> {
        let binding = worker::Binding::new(launch)?;
        if launch.agent == "claude" && !providers::claude::scheduled_text(launch.prompt) {
            return Err("scheduled Claude cannot preserve tabs, carriage returns, or other terminal control characters".into());
        }
        let mut plan = Self::prepare(&json!({"launch":{
            "agent":launch.agent,"cwd":launch.workspace,"name":launch.name,"cols":100,"rows":32,
        }}))?;
        Self::qualify_scheduled(&plan.provider)?;
        if plan.cwd != Path::new(launch.workspace) {
            return Err("scheduled provider must launch in the exact occurrence workspace".into());
        }
        if matches!(launch.agent, "agy" | "claude") && binding.authority != "agent-default" {
            return Err(format!(
                "{} requires configured agent permissions for scheduled runs",
                launch.agent
            )
            .into());
        }
        let binary = env::current_exe()?;
        // The remote TUI inherits App Server authority and rejects local overrides.
        if launch.agent != "claude" {
            plan.provider.argv.clear();
        }
        plan.scheduled = Some((
            binding,
            json!({"proof":launch.token,"socket":socket,"binary":binary}),
        ));
        Ok(plan)
    }

    pub(super) fn prepare_claude_external(
        launch: &Value,
        require_stopped: bool,
    ) -> io::Result<Prepared> {
        use providers::claude;
        let options = &launch["options"];
        let id = field(options, "resume_conversation_id");
        if !claude::canonical_id(id)
            || !options.as_object().is_some_and(|opts| opts.len() == 1)
            || launch.as_object().is_none_or(|keys| {
                keys.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "agent" | "name" | "cwd" | "env" | "options" | "cols" | "rows"
                    )
                })
            })
        {
            return Err(io::Error::other(
                "invalid external Claude resume parameters",
            ));
        }
        let mut request = launch.clone();
        request["options"] = Value::Null;
        let mut prepared = Self::prepare(&json!({"launch":request}))?;
        if !prepared.claude_profile.is_object() {
            return Err(io::Error::other(
                "external Claude resume requires a verified native profile",
            ));
        }
        let home = Path::new(field(&prepared.claude_profile, "home"));
        let authority = claude::project_authority(home, &prepared.cwd)?;
        let source = claude::external_proof(
            &prepared.provider.executable,
            &prepared.cwd,
            &prepared.provider.env,
            home,
            id,
            require_stopped,
        )?;
        request["claude_retained_conversation"] = json!(id);
        prepared.provider.argv = claude::argv(&sanitize_name(field(launch, "name")), &request)?;
        prepared.claude_resume = json!({
            "conversation_id":id,"transcript":source["transcript"],"project_authority":authority,
            "external_source":source,
        });
        Ok(prepared)
    }

    pub(super) fn prepare_claude_resume(
        &self,
        launch: &Value,
        source: &str,
    ) -> io::Result<Prepared> {
        let CheckedResume {
            mut request,
            binding,
            version,
            ..
        } = self.check_claude_resume(launch, source, true)?;
        let selected = self.lineage.get("launch_profile");
        if let Some(saved) = selected {
            // Only the checked predecessor can select the profile on resume.
            request["profile"] = saved["name"].clone();
        }
        let mut prepared = Self::prepare(&json!({"launch":request}))?;
        if let Some(saved) = selected {
            if prepared.lineage["launch_profile"] != *saved {
                return Err(io::Error::other("original launch profile changed"));
            }
            // Keep the link without reissuing the old handoff prompt or
            // re-enrolling the successor in a delivery workflow.
            for key in ["spawned_from", "spawn_intent", "source_instance"] {
                if let Some(value) = self.lineage.get(key) {
                    prepared.lineage[key] = value.clone();
                }
            }
        }
        request["claude_retained_conversation"] = binding["conversation_id"].clone();
        prepared.provider.argv = providers::claude::argv(field(&request, "name"), &request)?;
        if providers::claude::release(&prepared.provider.version)
            .zip(providers::claude::release(&version))
            .is_none_or(|(current, original)| current < original)
        {
            return Err(io::Error::other(
                "installed Claude CLI is older than the source runtime",
            ));
        }
        prepared.tag = self.labels.lock().unwrap().tag.clone();
        prepared.claude_resume = binding;
        Ok(prepared)
    }

    fn check_claude_resume(
        &self,
        launch: &Value,
        source: &str,
        audit: bool,
    ) -> io::Result<CheckedResume> {
        use crate::ipc::resume::repair;
        if self.agent != "claude"
            || !self.owner_interactive
            || self.schedule.is_some()
            || !self.stopped_exit()?["error"].is_null()
            || !writer_released(&self.dir, &self.token)?
        {
            return Err(io::Error::other(
                "Claude resume requires a confirmed stopped ordinary worker",
            ));
        }
        let relocate = launch["options"].get("resume_relocate").is_some();
        if launch["options"].as_object().is_none_or(|opts| {
            opts.len()
                != 1 + usize::from(relocate) + usize::from(opts.contains_key("resume_choice"))
                || relocate && opts["resume_relocate"] != "true"
        }) || launch.as_object().is_none_or(|fields| {
            fields.iter().any(|(key, value)| {
                !matches!(
                    key.as_str(),
                    "agent" | "cwd" | "env" | "name" | "cols" | "rows" | "options"
                ) && !value.is_null()
            })
        }) {
            return Err(io::Error::other("unsupported Claude resume parameters"));
        }
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        if meta["token"] != self.token || meta["id"] != self.id || meta["cwd"] != self.cwd {
            return Err(io::Error::other("unproved Claude session identity"));
        }
        let (observed, changed) = claude_observation(&self.dir, &self.token)
            .map_err(|_|repair("identity_unverified","Claude conversation identity is missing or inconsistent. Inspect its native sessions."))?;
        let previous = &meta["claude_resume"];
        let active = field(&observed, "conversation_id");
        let mut id = observed["claude_start"]
            .as_str()
            .unwrap_or(active)
            .to_owned();
        if !providers::claude::canonical_id(&id)
            || previous.is_object() && previous["conversation_id"] != id
        {
            return Err(io::Error::other("unverified Claude conversation change"));
        }
        let changed = changed
            || active != id
            || observed["claude_previous"]
                .as_array()
                .is_some_and(|v| !v.is_empty());
        let ordinary = !relocate && ordinary_viewer(&meta);
        if changed && !ordinary {
            return Err(io::Error::other(
                "Claude conversation changed inside its terminal",
            ));
        }
        let info = &meta["claude_profile"];
        if !info.is_object() {
            return Err(io::Error::other("original Claude profile is unproven"));
        }
        let mut environment = runtime::launch_env(&launch["env"]);
        let selected = self.lineage.get("launch_profile");
        if meta["lineage"].get("launch_profile") != selected {
            return Err(io::Error::other("Claude launch profile record changed"));
        }
        if let Some(saved) = selected {
            crate::launch_profiles::verify(&environment, saved)?;
        }
        let current = providers::claude::launch_profile(
            &environment,
            &launch["env"],
            &info["options"],
            selected,
        )?;
        if !providers::claude::same_resume_profile(info, &current) {
            return Err(io::Error::other("Claude native profile changed"));
        }
        if audit && info["origin"] != current["origin"] {
            eprintln!(
                "daemon: resume accepted native account change for {} (claude)",
                self.id
            );
        }
        if audit && info["settings"] != current["settings"] {
            eprintln!(
                "daemon: resume accepted native configuration drift for {} (claude settings)",
                self.id
            );
        }
        let home = Path::new(field(info, "home"));
        let original =
            previous
                .get("source_cwd")
                .map_or(Ok(self.effective.as_path()), |value| {
                    value
                        .as_str()
                        .map(Path::new)
                        .filter(|p| p.is_absolute())
                        .ok_or_else(|| {
                            io::Error::other("Claude saved transcript directory is invalid")
                        })
                })?;
        let cwd = if relocate {
            let selected = Path::new(field(launch, "cwd"));
            if !selected.is_absolute() || !selected.is_dir() {
                return Err(io::Error::other(
                    "resume: relocation requires an existing absolute directory",
                ));
            }
            match self.effective.symlink_metadata() {
                Ok(_) => {
                    self.resume_directory()?;
                    self.claude_project_authority(home, &self.effective)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    self.saved_claude_authority(home, &self.effective)?;
                }
                Err(error) => return Err(error),
            }
            selected.canonicalize()?
        } else {
            self.resume_directory()?.to_owned()
        };
        let mut missing_settings = false;
        let authority = if relocate {
            providers::claude::settings_authority(home, &cwd, selected.is_some())?
        } else {
            let authority = providers::claude::settings_authority(home, &cwd, selected.is_some()).map_err(|err| {
                if err.get_ref().is_some_and(|e|e.is::<crate::ipc::resume::Repair>()) {
                    err
                } else {
                    repair("project_unverified",format!("Claude project settings cannot be verified. Review the checkout before resuming. {err}"))
                }
            })?;
            match self.saved_claude_authority(home, &cwd) {
                Ok(saved) if saved == authority => {}
                Ok(_) => {
                    return Err(repair(
                        "project_changed",
                        "Claude project settings or ancestor identity changed",
                    ));
                }
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        && meta["claude_resume"].is_null()
                        && ordinary =>
                {
                    missing_settings = true
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Err(repair(
                        "project_receipt_missing",
                        "Claude has no saved project authority for this launch. Inspect the original checkout and its project settings.",
                    ));
                }
                Err(e) => return Err(e),
            }
            authority
        };
        let mut moved = relocate || previous.get("source_cwd").is_some();
        let record = if moved {
            providers::claude::relocation::transcript(home, original, &id)
        } else {
            providers::claude::transcript(home, &cwd, &id)
        };
        let blank = ordinary
            && previous.is_null()
            && record.as_ref().is_err_and(|e| {
                matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                )
            });
        let (mut transcript_path, mut transcript) = if blank {
            (PathBuf::new(), Value::Null)
        } else {
            record.map_err(|e| if e.kind()==io::ErrorKind::NotFound {
                repair("history_unavailable","Claude transcript missing from the original project. Check the native history and backups.")
            }else{repair("history_unverified",e.to_string())})?
        };
        if previous.is_object() && previous["transcript"] != transcript {
            return Err(repair(
                "history_changed",
                "original Claude transcript was replaced after acquisition",
            ));
        }
        if changed || blank || missing_settings {
            let mut alternatives = Vec::new();
            if changed || blank {
                let hints = if changed && observed.get("claude_start").is_none() {
                    providers::claude::resume_hints(home, &cwd, &id).unwrap_or_default()
                } else {
                    Vec::new()
                };
                for candidate in std::iter::once(active)
                    .chain(observed["native_registration"].as_str())
                    .chain(
                        ["claude_previous", "claude_candidates"]
                            .into_iter()
                            .flat_map(|key| {
                                observed[key]
                                    .as_array()
                                    .into_iter()
                                    .flatten()
                                    .rev()
                                    .filter_map(Value::as_str)
                            }),
                    )
                    .chain(hints.iter().map(String::as_str))
                {
                    if candidate != id
                        && !alternatives.iter().any(|(seen, _)| *seen == candidate)
                        && let Ok(file) = providers::claude::transcript(home, &cwd, candidate)
                    {
                        alternatives.push((candidate.to_owned(), file));
                    }
                }
            }
            if blank && alternatives.is_empty() {
                return Err(repair(
                    "history_unavailable",
                    "Claude saved no matching transcript. Open Claude in this checkout and use /resume to choose a conversation.",
                ));
            }
            let selected = crate::ipc::resume::Choice::select(
                &launch["options"],
                &cwd,
                (!blank).then_some((id.as_str(), transcript_path.as_path())),
                alternatives
                    .iter()
                    .map(|(id, (path, _))| (id.as_str(), path.as_path())),
                changed || blank,
                missing_settings,
                &json!([
                    observed,
                    changed,
                    transcript,
                    alternatives,
                    authority,
                    current
                ]),
            )?;
            if selected != id {
                (transcript_path, transcript) = alternatives
                    .into_iter()
                    .find(|(id, _)| id == &selected)
                    .ok_or_else(|| io::Error::other("Claude selection no longer available"))?
                    .1;
                id = selected;
                moved = false;
            }
        } else if launch["options"].get("resume_choice").is_some() {
            return Err(io::Error::other(
                "Claude resume selection no longer matches this session",
            ));
        }
        let history = providers::native_writer::claude(home, &id, &transcript_path, &transcript)?;
        let saved_path = info["path"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("saved Claude launch path is unproven"))?;
        environment.retain(|(key, _)| key != "PATH" && key != "HOME");
        environment.extend([
            ("PATH".into(), saved_path.into()),
            ("HOME".into(), field(info, "home").into()),
        ]);
        let env: Vec<_> = environment
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let label = sanitize_name(field(launch, "name"));
        let label = if label.is_empty() {
            self.labels.lock().unwrap().name.clone()
        } else {
            label
        };
        let mut request = launch.clone();
        request["cwd"] = json!(cwd);
        request["options"] = info["options"].clone();
        request["env"] = json!(env);
        request["name"] = json!(label);
        let mut binding = json!({"conversation_id":id,"resumed_from":source,"transcript":transcript,"project_authority":authority});
        if moved {
            binding["source_cwd"] = json!(original);
        }
        Ok(CheckedResume {
            request,
            binding,
            history,
            version: field(&meta["provider"], "version").to_owned(),
        })
    }

    pub(super) fn claude_conversation(&self) -> io::Result<String> {
        let (observed, changed) = claude_observation(&self.dir, &self.token)?;
        if changed {
            return Err(io::Error::other(
                "Claude conversation changed inside its terminal; source is ambiguous",
            ));
        }
        Ok(field(&observed, "conversation_id").to_owned())
    }

    fn claude_project_authority(&self, home: &Path, cwd: &Path) -> io::Result<Value> {
        let authority = self.saved_claude_authority(home, cwd)?;
        providers::claude::verify_project_authority(home, cwd, &authority)?;
        Ok(authority)
    }

    fn saved_claude_authority(&self, home: &Path, cwd: &Path) -> io::Result<Value> {
        let proof = runtime::read_json(&self.dir.join("claude-authority.json"))?;
        if proof["token"] != self.token
            || !proof["authority"].is_string()
            || Path::new(field(&proof, "home")) != home
            || Path::new(field(&proof, "cwd")) != cwd
        {
            return Err(io::Error::other(
                "Claude project authority provenance is unproved",
            ));
        }
        Ok(proof["authority"].clone())
    }

    fn released_native_writer(&self) -> bool {
        match self.exit() {
            Ok(exit) if exit["error"].is_string() => {
                owner_gone(&self.dir, &self.token).unwrap_or(false)
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => false,
            _ => writer_released(&self.dir, &self.token).unwrap_or(false),
        }
    }

    pub(super) fn owns_claude_conversation(&self, id: &str) -> bool {
        if self.agent != "claude" || self.released_native_writer() {
            return false;
        }
        if self.reserved_conversation.as_deref() == Some(id)
            || runtime::read_json(&self.dir.join("observation.json")).is_ok_and(|observed| {
                observed["token"] == self.token
                    && (observed["conversation_id"] == id
                        || observed["claude_start"] == id
                        || ["claude_previous", "claude_candidates"].iter().any(|key| {
                            observed[key]
                                .as_array()
                                .is_some_and(|ids| ids.iter().any(|candidate| candidate == id))
                        }))
            })
        {
            return true;
        }
        // Older shims kept the startup ID after /resume. The live CLI registers its current ID.
        self.registered_claude_thread().as_deref() == Some(id)
            || native_claude_id(&self.dir, &self.token).is_ok_and(|v| v == id)
    }

    fn registered_claude_thread(&self) -> Option<String> {
        let owner = runtime::read_json(&self.dir.join("owner.json")).ok()?;
        let pid = u32::try_from(owner["worker_pid"].as_u64()?).ok()?;
        let birth = owner["worker_birth"].as_u64()?;
        if owner["token"] != self.token
            || previous_boot(&owner)
            || runtime::birth(pid).ok()? != birth
        {
            return None;
        }
        let meta = runtime::read_json(&self.dir.join("session.json")).ok()?;
        let home = Path::new(meta["claude_profile"]["home"].as_str()?);
        let registered =
            runtime::read_json(&home.join(format!(".claude/sessions/{pid}.json"))).ok()?;
        let id = field(&registered, "sessionId");
        (meta["token"] == self.token
            && registered["pid"] == pid
            && registered["kind"] == "interactive"
            && field(&registered, "procStart").parse() == Ok(birth)
            && providers::claude::canonical_id(id))
        .then(|| id.to_owned())
    }

    pub(super) fn prepare_codex_external(launch: &Value) -> io::Result<Prepared> {
        use providers::codex_continuity;
        let options = &launch["options"];
        let thread = field(options, "resume_conversation_id");
        let app_server = options.get("resume_app_server").is_some();
        let sandbox = options.get("sandbox").filter(|_| app_server);
        if !options.as_object().is_some_and(|options| {
            options.len() == 1 + usize::from(app_server) + usize::from(sandbox.is_some())
        }) || app_server && options["resume_app_server"] != "true"
            || launch.as_object().is_none_or(|keys| {
                keys.keys().any(|key| {
                    !matches!(
                        key.as_str(),
                        "agent" | "name" | "cwd" | "env" | "options" | "cols" | "rows"
                    )
                })
            })
            || !codex_receipt::canonical_thread(thread)
        {
            return Err(io::Error::other("invalid external Codex resume request"));
        }
        let mut request = launch.clone();
        request["options"] = sandbox.map_or(Value::Null, |mode| json!({"sandbox":mode}));
        let mut prepared = Self::prepare(&json!({"launch":request}))?;
        let profile = codex_continuity::profile(
            &prepared.provider.env,
            &prepared.cwd,
            &prepared.codex_options,
        )?;
        let native = Path::new(field(&profile, "native_home"));
        if native != Path::new(field(&profile, "home")).join(".codex") {
            return Err(io::Error::other(
                "external Codex resume requires the default native home",
            ));
        }
        let proof = codex_continuity::discover_external(native, true, thread, app_server)?
            .into_iter()
            .next()
            .filter(|record| record["archived"] == false)
            .ok_or_else(|| io::Error::other("external Codex rollout is missing or archived"))?;
        if proof["cwd"] != json!(prepared.cwd)
            || !providers::codex::managed(&prepared.provider.version)
            || !codex_continuity::newer_or_same(
                &prepared.provider.version,
                field(&proof, "version"),
            )
        {
            return Err(io::Error::other(
                "external Codex checkout or runtime is unqualified",
            ));
        }
        providers::native_writer::codex(&proof)?;
        prepared.provider.argv = codex_resume_args(thread, &prepared.cwd, "");
        prepared.codex_resume = json!({
            "thread":thread,"profile":profile,"external_rollout":proof,
        });
        Ok(prepared)
    }

    pub(super) fn prepare_codex_resume(
        &self,
        launch: &Value,
        source: &str,
    ) -> io::Result<Prepared> {
        self.prepare_codex_resume_with_relogin(launch, source, None)
    }

    pub(super) fn prepare_codex_resume_with_relogin(
        &self,
        launch: &Value,
        source: &str,
        relogin: Option<&Value>,
    ) -> io::Result<Prepared> {
        let CheckedResume {
            request,
            binding,
            version,
            ..
        } = self.check_codex_resume(launch, source, relogin, true)?;
        let mut prepared = Self::prepare(&json!({"launch":request}))?;
        if !providers::codex::managed(&prepared.provider.version)
            || !providers::codex_continuity::newer_or_same(&prepared.provider.version, &version)
        {
            return Err(io::Error::other(
                "Codex resume refuses an older or unqualified runtime",
            ));
        }
        prepared.provider.argv = codex_resume_args(
            field(&binding, "thread"),
            &prepared.cwd,
            field(&request["options"], "model"),
        );
        prepared.codex_resume = binding;
        prepared.tag = self.labels.lock().unwrap().tag.clone();
        Ok(prepared)
    }

    fn check_codex_resume(
        &self,
        launch: &Value,
        source: &str,
        relogin: Option<&Value>,
        audit: bool,
    ) -> io::Result<CheckedResume> {
        use providers::codex_continuity;
        if self.agent != "codex"
            || !self.owner_interactive
            || self.schedule.is_some()
            || !self.stopped_exit()?["error"].is_null()
            || !writer_released(&self.dir, &self.token)?
        {
            return Err(io::Error::other(
                "Codex resume requires a confirmed stopped ordinary managed viewer",
            ));
        }
        let relocate = launch["options"].get("resume_relocate").is_some();
        if launch["options"].as_object().is_none_or(|options| {
            options.len()
                != 1 + usize::from(relocate) + usize::from(options.contains_key("resume_choice"))
                || relocate && (options["resume_relocate"] != "true" || relogin.is_some())
        }) || launch.as_object().is_none_or(|keys| {
            keys.iter().any(|(key, value)| {
                !matches!(
                    key.as_str(),
                    "agent" | "name" | "cwd" | "env" | "cols" | "rows" | "options"
                ) && !value.is_null()
            })
        }) {
            return Err(io::Error::other("unsupported Codex resume parameters"));
        }
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        if meta["token"] != self.token
            || meta["id"] != self.id
            || meta["cwd"] != self.cwd
            || meta["provider"]["mode"] != "managed"
        {
            return Err(io::Error::other("unproved Codex thread custody"));
        }
        let previous = &meta["codex_resume"];
        if launch["options"].get("resume_choice").is_some() && !ordinary_viewer(&meta) {
            return Err(io::Error::other(
                "only an ordinary viewer can select a thread",
            ));
        }
        let origin = runtime::read_json(&self.dir.join("codex-profile.json"))?;
        if origin["token"] != self.token || !origin["profile"].is_object() {
            return Err(io::Error::other("original Codex profile is unproven"));
        }
        let old = &origin["profile"];
        providers::codex::refuse_unqualified_origin(&launch["env"])?;
        let mut env = runtime::launch_env(&launch["env"]);
        let home = env
            .iter()
            .rev()
            .find(|(key, _)| key == "HOME")
            .map_or(Path::new(""), |(_, value)| Path::new(value));
        if let Some(native) = providers::codex::explicit_home(&launch["env"], home)? {
            env.push(("CODEX_HOME".into(), native.to_string_lossy().into_owned()));
        }
        let cwd = if relocate {
            let selected = Path::new(field(launch, "cwd"));
            if !selected.is_absolute() || !selected.is_dir() {
                return Err(io::Error::other(
                    "Codex relocation requires an existing absolute directory",
                ));
            }
            match self.effective.symlink_metadata() {
                Ok(_) => {
                    let previous =
                        codex_continuity::profile(&env, self.resume_directory()?, &old["options"])?;
                    if !codex_continuity::same_origin(old, &previous) {
                        return Err(io::Error::other("Codex source project authority changed"));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if old["project"][0][0].as_str().map(Path::new) != Some(&self.effective) {
                        return Err(io::Error::other(
                            "Codex saved project directory is unproved",
                        ));
                    }
                }
                Err(error) => return Err(error),
            }
            selected.canonicalize()?
        } else {
            self.resume_directory()?.to_owned()
        };
        let current = codex_continuity::profile(&env, &cwd, &old["options"])?;
        let (thread, observed) = codex_continuity::resume_thread(
            &self.dir,
            &self.token,
            previous,
            &launch["options"],
            (ordinary_viewer(&meta) && relogin.is_none()).then_some((&cwd, &current)),
        )?;
        // A selected second root has its own rollout proof and no relocation from the first.
        let previous = if previous["thread"] == thread {
            previous
        } else {
            &Value::Null
        };
        let mut changes =
            codex_continuity::origin_changes(old, &current, relocate && cwd != self.effective);
        if codex_continuity::account_refused(old, &current)
            && !relogin.is_some_and(|proof| {
                proof["from"] == old["account"]
                    && proof["to"] == current["account"]
                    && proof["thread"] == thread
            })
        {
            changes.push("account");
        }
        if !changes.is_empty() {
            return Err(codex_continuity::origin_refusal(&changes));
        }
        if audit && old["account"] != current["account"] {
            eprintln!(
                "daemon: resume accepted native account change for {} (codex)",
                self.id
            );
        }
        let drift = codex_continuity::config_drift(old, &current);
        if audit && !drift.is_empty() {
            eprintln!(
                "daemon: resume accepted native configuration drift for {} (codex {})",
                self.id,
                drift.join(", ")
            );
        }
        let path = old["path"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("saved Codex PATH is unproved"))?;
        env.retain(|(key, _)| key != "PATH");
        env.push(("PATH".into(), path.into()));
        let native_home = Path::new(field(old, "native_home"));
        let rollout = if relocate {
            codex_continuity::relocating_rollout(native_home, &self.effective, &thread, previous)?
        } else {
            codex_continuity::retained_rollout(native_home, &cwd, &thread, previous).map_err(
                |error| {
                    if error.kind() != io::ErrorKind::NotFound {
                        return error;
                    }
                    let unwritten = previous.is_null()
                        && observed.is_null()
                        && runtime::read_json(&self.dir.join("observation.json")).is_ok_and(|v| {
                            v["token"] == self.token
                                && v["conversation_id"] == thread
                                && v["no_rollout_before_turn"] == true
                        });
                    codex_continuity::history_help(native_home, &thread, unwritten)
                },
            )?
        };
        if !observed.is_null() && !codex_continuity::matches_rollout(&observed, &rollout) {
            return Err(io::Error::other(
                "original Codex rollout differs from the observed worker",
            ));
        }
        if relocate && cwd != self.effective && previous.is_null() && observed.is_null() {
            return Err(io::Error::other(
                "Codex relocation requires the original rollout proof",
            ));
        }
        let history = providers::native_writer::codex(&rollout)?;
        if relogin.is_some_and(|proof| proof["rollout"] != rollout) {
            return Err(io::Error::other(
                "original Codex rollout changed during relogin",
            ));
        }
        let mut request = launch.clone();
        request["cwd"] = json!(cwd);
        request["env"] = json!(
            env.iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
        );
        request["options"] = old["options"].clone();
        if field(&request, "name").is_empty() {
            request["name"] = json!(self.labels.lock().unwrap().name)
        }
        let mut continuation = current;
        continuation["path"] = json!(path);
        let mut binding =
            json!({"thread":thread,"resumed_from":source,"profile":continuation,"rollout":rollout});
        if launch["options"].get("resume_choice").is_some() {
            binding["selected"] = json!(true);
        }
        if relocate || previous["source_cwd"].is_string() {
            binding["source_cwd"] = previous["source_cwd"]
                .as_str()
                .map_or_else(|| json!(self.effective), |original| json!(original));
        }
        Ok(CheckedResume {
            request,
            binding,
            history,
            version: field(&meta["provider"], "version").to_owned(),
        })
    }

    pub(super) fn owns_codex_thread(&self, id: &str) -> bool {
        self.agent == "codex"
            && !self.released_native_writer()
            && (self.semantic_thread().is_ok_and(|thread| thread == id)
                || runtime::read_json(&self.dir.join("observation.json")).is_ok_and(|observed| {
                    observed["token"] == self.token
                        && (observed["opened"].get(id).is_some()
                            || observed["first_change"]["candidate"] == id
                            || observed["side_chat"] == id)
                })
                || runtime::read_json(&self.dir.join("session.json"))
                    .ok()
                    .is_some_and(|meta| {
                        meta["token"] == self.token && meta["codex_resume"]["thread"] == id
                    }))
    }

    pub(super) fn prepare_opencode_resume(
        &self,
        request: &Value,
        source: &str,
    ) -> io::Result<Prepared> {
        if self.agent != "opencode" || self.is_live() || !self.opencode_stopped()? {
            return Err(io::Error::other(
                "OpenCode resume requires a confirmed stopped worker",
            ));
        }
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        if meta["token"] != self.token || !meta["checkout"].is_null() {
            return Err(io::Error::other(
                "OpenCode resume requires the original non-worktree checkout",
            ));
        }
        self.verify_effective()?;
        if request.get("cwd").is_some_and(|cwd| {
            cwd.as_str()
                .and_then(|path| fs::canonicalize(path).ok())
                .as_deref()
                != Some(&self.effective)
        }) || request["env"]
            .as_array()
            .is_none_or(|entries| entries.iter().any(|entry| !entry.is_string()))
        {
            return Err(io::Error::other(
                "OpenCode resume requires the original checkout and an explicit environment",
            ));
        }
        let native = self.opencode_native()?;
        opencode::initial::verify_resume(&self.dir, &self.token, &native, &meta)?;
        let mut launch = json!({"agent":"opencode","cwd":self.cwd,"env":request["env"],"name":meta["name"],"tag":meta["tag"],"rows":meta["rows"],"cols":meta["cols"]});
        for key in ["cols", "rows", "name"] {
            if let Some(value) = request
                .get(key)
                .filter(|value| !value.is_null() && (key != "name" || value != &""))
            {
                launch[key] = value.clone();
            }
        }
        let mut prepared = Self::prepare(&json!({"launch":launch}))?;
        prepared.lineage = self.lineage.clone();
        if opencode::profile(&prepared.provider.env) != meta["opencode_profile"]
            || meta["provider"]["executable"].as_str().map(Path::new)
                != Some(&prepared.provider.executable)
            || meta["provider"]["identity"] != prepared.provider.identity
            || meta["provider"]["version"] != prepared.provider.version
            || prepared.cwd != self.effective
        {
            return Err(io::Error::other(
                "OpenCode native profile, checkout or installed executable changed",
            ));
        }
        prepared.resume = json!({"rootID":native["rootID"],"nativeCreatedAtMS":native["nativeCreatedAtMS"],"resumed_from":source});
        Ok(prepared)
    }

    pub(super) fn opencode_owns(&self, root: &Value) -> bool {
        if self.agent != "opencode" {
            return false;
        }
        let reserved = runtime::read_json(&self.dir.join("session.json")).is_ok_and(|meta| {
            meta["token"] == self.token && meta["opencode_resume"]["rootID"] == *root
        });
        let bound = self
            .opencode_native()
            .is_ok_and(|native| native["rootID"] == *root);
        (reserved || bound) && (self.is_live() || !self.opencode_stopped().unwrap_or(false))
    }

    fn opencode_stopped(&self) -> io::Result<bool> {
        if !owner_gone(&self.dir, &self.token)? {
            return Ok(false);
        }
        // An abruptly lost shim is not evidence that its former native TUI exited.
        match runtime::read_json(&self.dir.join("owner.json")) {
            Ok(record) if record["token"] == self.token => {
                let pid = record["worker_pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .filter(|pid| *pid > 1);
                let birth = record["worker_birth"].as_u64().filter(|birth| *birth > 0);
                let (Some(pid), Some(birth)) = (pid, birth) else {
                    return Err(io::Error::other("OpenCode worker birth proof unavailable"));
                };
                match runtime::birth(pid) {
                    Ok(actual) => Ok(actual != birth),
                    Err(err)
                        if err.kind() == io::ErrorKind::NotFound
                            || err.raw_os_error() == Some(libc::ESRCH) =>
                    {
                        Ok(true)
                    }
                    Err(err) => Err(err),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
            _ => Err(io::Error::other("OpenCode worker custody is unverified")),
        }
    }

    pub(super) fn reserve(
        root: &Path,
        prepared: Prepared,
        mut guarded: Option<&mut super::guarded::Reservation>,
    ) -> io::Result<Self> {
        let Prepared {
            lineage,
            isolated,
            durable_checkout,
            tag,
            cwd,
            label,
            cols,
            rows,
            provider,
            agy_launch,
            scheduled,
            manager,
            mailbox,
            resume,
            go_rollback,
            claude_profile,
            claude_resume,
            codex_options,
            codex_resume,
        } = prepared;
        use std::os::unix::fs::MetadataExt;
        let physical = cwd.metadata()?;
        let workspace_label = &label;
        let label = if label.is_empty() {
            match provider.agent {
                "agy" => "agy",
                "codex" => "Codex",
                "opencode" => "OpenCode",
                "hermes" => "Hermes",
                _ => "Claude Code",
            }
        } else {
            &label
        };
        let initial = if provider.agent == "opencode" && !field(&provider.native, "text").is_empty()
        {
            opencode::initial::intent(&opencode::nonce()?, &provider.native)
        } else {
            Value::Null
        };
        let hermes_installation = if !provider.hermes.is_null() {
            root.parent().and_then(|supervisor| {
                let socket = crate::ipc::socket_path().ok()?;
                crate::discord::worker_input_installation(supervisor, socket.to_str()?)
            })
        } else {
            None
        };
        let worker_native_installation = if scheduled.is_none()
            && manager.is_null()
            && match provider.agent {
                "agy" => providers::agy_input::qualified(&provider.version),
                "claude" => providers::claude_input::qualified(&provider.version),
                _ => false,
            } {
            root.parent().and_then(|supervisor| {
                let socket = crate::ipc::socket_path().ok()?;
                crate::discord::worker_input_installation(supervisor, socket.to_str()?)
            })
        } else {
            None
        };
        let claude_conversation = (provider.agent == "claude" && scheduled.is_some())
            .then(providers::claude::new_conversation)
            .transpose()?;
        let codex_home = if let Some((_, origin)) =
            provider.env.iter().find(|(key, _)| key == "CODEX_HOME")
        {
            if scheduled.is_some() || !manager.is_null() || !lineage["worker_discussion"].is_null()
            {
                return Err(io::Error::other(
                    "alternate CODEX_HOME requires an ordinary owner session",
                ));
            }
            let native = Path::new(origin);
            let info = native.metadata()?;
            json!({"path":native,"identity":[info.dev(),info.ino()]})
        } else {
            Value::Null
        };
        let (id, token, proof) = match guarded.as_ref() {
            Some(reservation) => reservation.coordinates(),
            None => (runtime::random_id()?, runtime::random_id()?, Value::Null),
        };
        let dir = root.join(&id);
        if guarded.is_none() {
            DirBuilder::new().mode(0o700).create(&dir)?;
        }
        let checkout = if isolated {
            match crate::workspace::claim(&cwd, &id, workspace_label, |candidate| {
                if durable_checkout {
                    super::handoff::check_durable_checkout(candidate)?;
                }
                let grant = if !mailbox.is_null() {
                    Some(&mailbox["project"])
                } else if !manager.is_null() {
                    Some(&manager["launch"]["cwd"])
                } else {
                    None
                };
                if let Some(grant) = grant
                    && (grant.as_str().map(Path::new) != Some(cwd.as_path())
                        || !candidate.starts_with(&cwd))
                {
                    return Err(io::Error::other(
                        "worktree: destination exceeds project scope",
                    ));
                }
                Ok(())
            }) {
                Ok(checkout) => Some(checkout),
                Err(error) => {
                    let _ = fs::remove_dir(&dir);
                    return Err(error);
                }
            }
        } else {
            None
        };
        let agy_source_home = (provider.agent == "agy")
            .then(|| providers::agy::handoff::reserve_home(&provider.env))
            .flatten();
        let maintenance_env = maintenance::environment(&provider);
        let auth_stamp = crate::refresh::auth_identity(provider.agent, &maintenance_env);
        // A crash before session.json leaves only an empty occupied name. A
        // later reservation uses its unique fallback. Startup cannot prove
        // ownership of an unpublished directory, so it leaves the entry intact.
        let mut data = json!({
            "schema": if provider.hermes.is_null() { 1 } else { 2 }, "go_rollback":go_rollback, "id": id, "token": token, "cwd": cwd,"cwd_identity":[physical.dev(),physical.ino()], "cwd_volume":crate::workspace::volume(&cwd,&physical), "name": label, "checkout":checkout,"manager":manager,"mailbox":mailbox,"lineage":lineage,
            "maintenance_env":maintenance_env,"auth_stamp":auth_stamp,
            "created_at": now(), "cols": cols, "rows": rows, "tag":tag, "agy_launch":agy_launch,"agy_source_home":agy_source_home,
            "schedule":scheduled.as_ref().map(|(binding,_)| binding),
            "schedule_claude_conversation":claude_conversation,
            "provider": {"name": provider.agent, "version":provider.version, "agy_status_line":provider.agy_status_line,
                "agy_native_installation":(provider.agent == "agy").then_some(worker_native_installation.as_deref()).flatten(),
                "claude_native_installation":(provider.agent == "claude").then_some(worker_native_installation.as_deref()).flatten(),
                "mode": if !provider.hermes.is_null() {
                    "shared-native"
                } else if provider.agent == "opencode" || provider.agent == "codex" && providers::codex::managed(&provider.version) {
                    "managed"
                } else if provider.agent == "agy" && scheduled.is_some() {
                    "acp"
                } else { "classic" },
                "executable": provider.executable, "identity": provider.identity, "stable_release":provider.stable_release, "hermes_profile":provider.hermes_profile,"hermes_installation":hermes_installation},
            "opencode_profile": (provider.agent == "opencode").then(|| opencode::profile(&provider.env)),
            "opencode_resume": resume,
            "claude_profile": claude_profile,
            "claude_resume": claude_resume,
            "codex_resume":codex_resume,
            "codex_options":codex_options,
            "codex_home":codex_home,
            "opencode_initial": initial,

        });
        if guarded.is_none() && ordinary_viewer(&data) {
            data["launch_boot"] = json!(boot_id());
        }
        if let Some(reservation) = guarded.as_mut() {
            data["guarded_launch"] = proof;
            reservation.session_hash = codex_receipt::hash(&data.to_string());
        }
        if let Err(error) = runtime::write_json(&dir.join("session.json"), &data) {
            if guarded.is_none() && !dir.join("session.json").try_exists().unwrap_or(true) {
                if let Some(checkout) = &checkout {
                    crate::workspace::release_claim(checkout);
                }
                let _ = fs::remove_dir(&dir);
            }
            return Err(error);
        }
        let mut session = Self::load(dir)?;
        let secrets = scheduled.map_or(Value::Null, |(_, transient)| transient);
        *session.launch_plan.get_mut().unwrap() = Some((provider, secrets));
        session.transition(Phase::Starting);
        Ok(session)
    }

    pub(super) fn prepare_shim(
        &self,
        log_path: &Path,
        session_hash: Option<&str>,
    ) -> io::Result<(Command, Value)> {
        let log = crate::clean::DiagnosticLog::open_owner(log_path)?;
        let (provider, scheduled) = self
            .launch_plan
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::other("no unconsumed provider launch plan"))?;
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        crate::ipc::guarded::verify_reservation(&meta, session_hash)?;
        if !meta["checkout"].is_null() {
            crate::workspace::create(Path::new(&self.cwd), &self.id, &meta["checkout"])
                .inspect_err(|e| {
                    let _ = runtime::write_json(
                        &self.dir.join("exit.json"),
                        &json!({"token":self.token,"error":e.to_string()}),
                    );
                })?;
        }
        if !self.mailbox.is_null()
            && self.mailbox["structured"] != true
            && !meta["checkout"].is_null()
        {
            use std::os::unix::fs::MetadataExt;
            let effective = self.verify_effective()?;
            let identity = effective.metadata()?;
            runtime::write_json(
                &self.dir.join("mail-checkout.json"),
                &json!({
                    "token":self.token,"path":effective,"identity":[identity.dev(),identity.ino()]
                }),
            )?;
        }
        let mut shim = Command::new(crate::upgrade::pinned_exe()?);
        shim.env_clear()
            .envs(provider.env)
            .env("SWARM_DAEMON_LOG", log_path);
        shim.arg("shim")
            .arg("--rust-session")
            .arg(&self.dir)
            .stdin(Stdio::piped())
            .stdout(log.output()?)
            .stderr(log.output()?);
        // The child becomes session leader before exec, independent of the daemon.
        unsafe {
            shim.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut transient = json!({"argv":provider.argv,"schedule":scheduled,"native":provider.native,"hermes":provider.hermes});
        if let Some(hash) = session_hash {
            transient["guarded_reservation"] = json!(hash);
        }
        if self.owner_interactive || !self.manager.is_null() || !self.mailbox.is_null() {
            transient["owner_socket"] = json!(crate::ipc::socket_path()?);
        }
        if self.late_candidate() {
            let root = self
                .dir
                .parent()
                .and_then(Path::parent)
                .ok_or_else(|| io::Error::other("missing worker supervisor root"))?;
            if let Ok(route) = super::late_mail_peer::route(root, &crate::ipc::socket_path()?) {
                transient["late_mail_route"] = route;
            }
        }
        if self.manager["launch"]["manager"]["native_cli"] == true {
            let root = self
                .dir
                .parent()
                .and_then(Path::parent)
                .ok_or_else(|| io::Error::other("missing VM supervisor root"))?;
            transient["owner_root"] = json!(root);
            transient["owner_lock"] = json!(
                crate::ipc::env_path("SWARM_DAEMON_LOCK")
                    .unwrap_or_else(|| root.join("daemon.lock"))
            );
            transient["owner_log"] = json!(log_path);
        }
        Ok((shim, transient))
    }

    pub(super) fn bootstrap(&self, mut child: Child, transient: &Value) -> io::Result<()> {
        let mut bootstrap = child.stdin.take().expect("piped shim input");
        let resume = self.resume_waiter(child.id());
        // Even a long-lived supervisor reaps its detached shims when they exit.
        thread::spawn(move || {
            if child.wait().is_ok_and(|status| status.code() == Some(1))
                && let Some(resume) = resume
            {
                let _ = resume.record();
            }
        });
        runtime::write_control(&mut bootstrap, transient)
    }

    fn exit(&self) -> io::Result<Value> {
        exit_report(&self.dir, &self.token)
    }

    /// The exit report, or for a writer killed without one (crash, OOM, reboot) a clean
    /// stop once its shim, worker and Codex app-server are provably gone (ADR-032 D4).
    fn stopped_exit(&self) -> io::Result<Value> {
        match self.exit() {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && writer_released(&self.dir, &self.token)? =>
            {
                Ok(json!({"token":self.token,"code":null,"signal":null}))
            }
            result => result,
        }
    }

    pub(super) fn await_ready(&self) -> io::Result<()> {
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        let resumed = meta["claude_resume"]["conversation_id"].as_str();
        let deadline = Instant::now()
            + match self.agent.as_str() {
                "codex" => NATIVE_READY,
                "claude" if resumed.is_some() && ordinary_viewer(&meta) => NATIVE_READY,
                "claude" if resumed.is_some() => Duration::from_secs(8),
                agent => Duration::from_secs(match agent {
                    "opencode" => 45,
                    "hermes" if self.hermes_native => 75,
                    _ => 3,
                }),
            };
        loop {
            if self.dial().is_ok() {
                if self.agent == "opencode" {
                    if let Ok(launch) = runtime::read_json(&self.dir.join("opencode-launch.json"))
                        && launch["token"] == self.token
                    {
                        self.transition(Phase::Running);
                        if launch["ready"] == true {
                            return Ok(());
                        }
                        return Err(io::Error::other(format!(
                            "OpenCode launch unresolved (session {}): {}",
                            self.id,
                            field(&launch, "reason")
                        )));
                    }
                } else if self.native_ready(&meta) {
                    self.record_ready(&meta)?;
                    self.transition(Phase::Running);
                    return Ok(());
                }
            }
            if let Ok(exit) = self.exit() {
                self.transition(Phase::Exited);
                let reason = field(&exit, "error");
                return Err(io::Error::other(
                    if reason.is_empty() {
                        "worker exited during launch"
                    } else {
                        reason
                    }
                    .to_owned(),
                ));
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "shim startup outcome is uncertain; inspect the roster before retrying",
                ));
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn owner_identity(&self) -> io::Result<(u32, u64)> {
        let owner = runtime::read_json(&self.dir.join("owner.json"))?;
        let pid = owner["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
            .ok_or_else(|| io::Error::other("invalid shim process identity"))?;
        let birth = runtime::birth(pid)?;
        if field(&owner, "token") != self.token || owner["birth"].as_u64() != Some(birth) {
            return Err(io::Error::other("shim birth identity mismatch"));
        }
        Ok((pid, birth))
    }

    pub(super) fn dial(&self) -> io::Result<UnixStream> {
        self.dial_owner(self.owner_identity()?)
    }

    /// A session listed while still starting has no shim socket yet: wait for it.
    pub(super) fn dial_started(&self) -> io::Result<UnixStream> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let result = self.dial();
            if result.is_ok()
                || self.state.lock().unwrap().0 != Phase::Starting
                || Instant::now() >= deadline
            {
                return result;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn dial_owner(&self, owner: (u32, u64)) -> io::Result<UnixStream> {
        self.dial_capabilities(owner).map(|(stream, _)| stream)
    }

    fn dial_capabilities(&self, (pid, birth): (u32, u64)) -> io::Result<(UnixStream, Value)> {
        let mut stream = UnixStream::connect(self.dir.join("p"))?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        if runtime::peer_pid(&stream)? != pid || runtime::birth(pid)? != birth {
            return Err(io::Error::other("shim socket peer identity mismatch"));
        }
        runtime::write_control(
            &mut stream,
            &json!({
                "type": "hello", "wire_version": SHIM_VERSION, "token": self.token
            }),
        )?;
        let reply = runtime::read_control(&mut stream)?;
        if field(&reply, "type") != "hello"
            || reply["wire_version"] != SHIM_VERSION
            || field(&reply, "token") != self.token
        {
            return Err(io::Error::other("shim custody handshake refused"));
        }
        self.proven_owner.get_or_init(|| (pid, birth));
        Ok((stream, reply["capabilities"].clone()))
    }

    pub(super) fn is_shared_hermes(&self) -> bool {
        self.hermes_native
    }

    pub(super) fn kill(&self) -> io::Result<()> {
        self.stop(None)
    }

    pub(super) fn stop(&self, carry: Option<&str>) -> io::Result<()> {
        if self.hermes_native {
            return self.hermes_kill();
        }
        // An owner stop wins even when an upgrade is draining the same viewer.
        let _gate = self
            .ordinary_native
            .then(|| self.recovery_gate.lock().unwrap());
        let requested = self.dir.join("stop-intent.json");
        if let Ok(exit) = self.exit() {
            if self.ordinary_native
                && carry.is_none()
                && (exit["shim_shutdown"] == true || requested.try_exists()?)
            {
                self.record_intent("stop-intent.json", "owner", None)?;
            }
            return Ok(());
        }
        if carry.is_some()
            && let Some(saved) = self.lineage.get("launch_profile")
        {
            let meta = runtime::read_json(&self.dir.join("session.json"))?;
            if meta["token"] != self.token || meta["lineage"]["launch_profile"] != *saved {
                return Err(io::Error::other(
                    "Claude profile record changed before upgrade",
                ));
            }
            recovery::carry::check_profile(
                &self.dir,
                &meta,
                field(saved, "name"),
                &self.effective,
            )?;
        }
        if self.ordinary_native
            && let Err(error) = self.record_stop(carry)
        {
            // Under disk pressure, revoke eligibility with an in-directory rename.
            // If neither is durable the owner's stop must not become a batch restart.
            match fs::rename(
                self.dir.join("ready.json"),
                self.dir.join("stop-pending.json"),
            ) {
                Ok(()) => fs::File::open(&self.dir)?.sync_all()?,
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound && self.stop_recorded_or_legacy()? =>
                {
                    fs::File::open(&self.dir)?.sync_all()?;
                }
                Err(_) => return Err(error),
            }
        }
        let reply = self.status_exchange(&json!({"type": "signal", "sig": "term"}));
        match reply {
            Ok(reply) if field(&reply, "type") == "ok" => Ok(()),
            _ if self.exit().is_ok() => Ok(()),
            Ok(_) => Err(io::Error::other("shim did not acknowledge termination")),
            Err(err) => Err(err),
        }
    }

    pub(super) fn confirm_exit(&self) -> io::Result<()> {
        if self.hermes_native {
            return Err(io::Error::other(
                "Hermes native work completion is unproven; session and workspace retained",
            ));
        }
        if deletion_stopped(&self.dir, &self.token)? {
            return Ok(());
        }
        if let Err(error) = self.kill() {
            // The shim can disappear between the liveness check and the signal.
            if deletion_stopped(&self.dir, &self.token)? {
                return Ok(());
            }
            return Err(error);
        }
        self.wait_verified_exit()
    }

    pub(super) fn wait_verified_exit(&self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            match self.exit() {
                Ok(_) if owner_gone(&self.dir, &self.token)? => return Ok(()),
                Ok(_) => {}
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "session exit is unconfirmed; directory retained",
                ));
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    pub(super) fn requires_worker_origin_cap(&self) -> bool {
        self.manager.is_null() && matches!(self.agent.as_str(), "agy" | "claude")
            || self.hermes_native
    }

    // A supervisor upgrade can leave an older shim reading the original v2/v3 ledger.
    pub(super) fn require_discord_inbox(&self) -> io::Result<()> {
        let (_, caps) = self.dial_capabilities(self.owner_identity()?)?;
        if caps
            .as_array()
            .is_some_and(|caps| caps.iter().any(|cap| cap == crate::discord::INBOX_V4))
        {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                crate::discord::SHIM_UPGRADE,
            ))
        }
    }

    pub(super) fn semantic_target(&self) -> io::Result<String> {
        if self.is_discord_manager() {
            return Ok(codex_receipt::provider_instance(&self.agent, &self.token));
        }
        if self.hermes_native {
            self.dial()?;
            return self.hermes_descriptor()?.validate_target();
        }
        if self.agent == "claude" {
            let ready = self.status_exchange(&json!({"type":"claude_ready"}))?;
            if ready["type"] == "error" && !field(&ready, "error").is_empty() {
                return Err(io::Error::other(field(&ready, "error").to_owned()));
            }
            if ready["type"] != "ok" || ready["conversation_id"] != self.semantic_thread()? {
                return Err(io::Error::other(
                    "Claude native input is unproven; explicitly refresh this session",
                ));
            }
            return Ok(codex_receipt::provider_instance("claude", &self.token));
        }
        if self.agent == "agy" {
            if !self.is_live() {
                return Err(io::Error::other("Antigravity session is no longer live"));
            }
            let mut peer = self.dial()?;
            peer.set_read_timeout(Some(Duration::from_secs(7)))?;
            runtime::write_control(&mut peer, &json!({"type":"agy_ready"}))?;
            let ready = runtime::read_control(&mut peer)?;
            if ready["type"] != "ok" || ready["conversation_id"] != self.semantic_thread()? {
                return Err(io::Error::other(
                    "Antigravity has no qualified native input registration",
                ));
            }
            return Ok(codex_receipt::provider_instance("agy", &self.token));
        }
        if self.agent == "opencode" {
            self.dial_opencode()?;
            let record = self.opencode_native()?;
            let launch = runtime::read_json(&self.dir.join("opencode-launch.json"))?;
            if launch["token"] != self.token || launch["ready"] != true {
                return Err(io::Error::other("OpenCode native launch is unresolved"));
            }
            return Ok(field(&record, "sessionInstance").to_owned());
        }
        if self.agent != "codex" || !self.is_live() {
            return Err(io::Error::other("session has no live Codex app-server"));
        }
        let observed = runtime::read_json(&self.dir.join("observation.json"))?;
        if observed["backend_available"] != true
            || observed["requests_available"] != true
            || observed["token"] != self.token
            || field(&observed, "conversation_id").is_empty()
        {
            return Err(io::Error::other(
                "session has no confirmed Codex app-server thread",
            ));
        }
        Ok(codex_receipt::instance(&self.token))
    }

    pub(super) fn native_requests(&self, session: &str, body: &Value) -> io::Result<Value> {
        if self.agent == "opencode" {
            return self.opencode_exchange(&json!({
                "type":"opencode_requests","session":session,"request_id":body["request_id"],"native_session_id":body["native_session_id"],
            }));
        }
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native request inspection requires a managed OpenCode session",
        ))
    }

    fn focused_codex_thread(&self) -> io::Result<String> {
        let record = runtime::read_json(&self.dir.join("observation.json"))?;
        let id = field(&record, "conversation_id");
        if record["token"] != self.token
            || !codex_receipt::canonical_thread(id)
            || record["primary_changed"] == true
            || !record["side_chat"].is_null()
            || !self
                .dir
                .join("codex-thread-changed.json")
                .symlink_metadata()
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
        {
            return Err(io::Error::other(
                "original Codex thread custody is ambiguous",
            ));
        }
        Ok(id.to_owned())
    }

    fn semantic_thread(&self) -> io::Result<String> {
        let path = if self.agent == "claude" {
            "claude-native.json"
        } else {
            "observation.json"
        };
        match runtime::read_json(&self.dir.join(path)) {
            Ok(record)
                if record["token"] == self.token
                    && codex_receipt::canonical_thread(field(&record, "conversation_id")) =>
            {
                Ok(field(&record, "conversation_id").to_owned())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(err) => Err(err),
            Ok(_) => Err(io::Error::other("unverified Codex thread identity")),
        }
    }

    pub(super) fn semantic_status(
        &self,
        operation: &str,
        session: &str,
        root: &Path,
    ) -> io::Result<Option<Value>> {
        if self.hermes_native {
            let _authority = self.hermes_authority.lock().unwrap();
            return self.hermes_semantic_status(operation, session, root);
        }
        if self.agent == "opencode" {
            return self.opencode_operation_status(session, operation, "prompt", root);
        }
        if self.is_discord_manager() {
            if let Some(rejection) = codex_receipt::unadmitted_rejection(root, operation, session)?
            {
                return Ok(Some(rejection));
            }
            if let Some(rejection) = codex_receipt::manager_draft_rejection(
                &self.dir,
                root,
                operation,
                session,
                &self.semantic_target()?,
            )? {
                return Ok(Some(rejection));
            }
        }
        let thread = self.semantic_thread()?;
        let record = codex_receipt::load_for(
            &self.dir,
            operation,
            session,
            &self.token,
            &thread,
            &self.agent,
        )?;
        if let Some(record) = record {
            codex_receipt::verify_binding(
                root,
                operation,
                session,
                &codex_receipt::provider_instance(&self.agent, &self.token),
                field(&record, "intent"),
            )?;
            return Ok(Some(record["receipt"].clone()));
        }
        Ok(None)
    }

    pub(super) fn semantic_send(
        &self,
        request: &Value,
        session: &str,
        state: &super::State,
    ) -> io::Result<Value> {
        if self.hermes_native {
            return self.hermes_semantic_send(request, session, state);
        }
        self.semantic_send_inner(request, session, state, None)
    }

    fn semantic_send_inner(
        &self,
        request: &Value,
        session: &str,
        state: &super::State,
        scheduled: Option<&str>,
    ) -> io::Result<Value> {
        let body = &request["composer_send"];
        let operation = field(request, "operation_id");
        let text = field(body, "text");
        let instance = field(body, "session_instance");
        if self.agent == "opencode" {
            if request["body_version"] != 1
                || body["session"] != session
                || body.as_object().is_none_or(|fields| {
                    fields
                        .keys()
                        .any(|key| !matches!(key.as_str(), "session" | "session_instance" | "text"))
                })
                || text.is_empty()
                || text.len() > 4096
                || text.contains('\0')
            {
                return Err(io::Error::other("invalid OpenCode semantic request"));
            }
            return self.opencode_action(session, operation, "prompt", body, state);
        }
        if request["body_version"] != 1
            || body["session"] != session
            || !codex_receipt::timely(operation)
            || text.is_empty()
            || !worker::prompt_fits(text, scheduled.is_some())
            || body.as_object().is_none_or(|fields| {
                fields.iter().any(|(key, value)| {
                    !matches!(
                        key.as_str(),
                        "session"
                            | "session_instance"
                            | "text"
                            | "expected_turn"
                            | "manager_admission"
                            | "origin"
                    ) && !value.is_null()
                })
            })
            || !(body["expected_turn"].is_null() || body["expected_turn"] == "")
            || instance != codex_receipt::provider_instance(&self.agent, &self.token)
            || !matches!(self.agent.as_str(), "codex" | "agy" | "claude")
            || text.contains('\0')
        {
            return Err(io::Error::other(
                "invalid or stale provider semantic request",
            ));
        }
        let lock_operation = || {
            let digest = Sha256::digest(operation);
            state.operation_locks[usize::from(digest[0]) % state.operation_locks.len()]
                .lock()
                .unwrap()
        };
        if self.agent == "codex" || self.agent == "claude" && !self.manager.is_null() {
            let checked = self.check_manager_input(session, operation, body);
            if self.is_discord_manager()
                && self.manager["discussion_slot"] == self.agent
                && let Err(err) = &checked
                && err
                    .get_ref()
                    .is_some_and(|e| e.is::<codex_receipt::SelectedUnavailable>())
            {
                let _op = lock_operation();
                return codex_receipt::reject_selected(
                    &state.root,
                    &self.dir,
                    operation,
                    session,
                    instance,
                    body,
                );
            }
            if body["origin"]["decision"].is_object() && self.is_discord_manager() {
                let stale = match checked {
                    Err(err)
                        if err
                            .get_ref()
                            .is_some_and(|e| e.is::<codex_receipt::StaleChoice>()) =>
                    {
                        true
                    }
                    Err(err) => return Err(err),
                    Ok(()) => {
                        let ledger = crate::discord::connector_intent(&self.manager)?;
                        let key = field(&body["origin"]["decision"], "nonce");
                        let worker = &ledger["outbox"][key]["proof"]["control"]["worker"];
                        if ledger["manager"]["input"]["composer"] != *body
                            || ledger["manager"]["input"]["operation"] != operation
                        {
                            return Err(io::Error::other("decision cutover changed"));
                        }
                        worker.is_object()
                            && !crate::discord::live_choice_worker(
                                &state.endpoint,
                                &state.rows(),
                                &worker["binding"],
                            )
                    }
                };
                if stale {
                    // Bind a refusal only while the original operation is still provably unused.
                    let _op = lock_operation();
                    return codex_receipt::reject_choice(
                        &state.root,
                        &self.dir,
                        operation,
                        session,
                        instance,
                        body,
                    );
                }
            } else {
                checked?;
            }
        } else if !self.manager.is_null() || !body["manager_admission"].is_null() {
            return Err(io::Error::other(
                "ordinary worker cannot receive manager authority",
            ));
        }
        let thread = self.semantic_thread()?;
        let worker_origin =
            self.manager.is_null() && matches!(self.agent.as_str(), "agy" | "claude");
        let origin = if worker_origin {
            let origin = providers::agy_input::origin(&body["origin"])?;
            if self.worker_native_installation.as_deref() != origin["installation_id"].as_str() {
                return Err(io::Error::other(
                    "worker was not launched for this installation",
                ));
            }
            let args =
                json!({"session":session,"session_instance":instance,"text":text,"origin":origin});
            let supervisor = state
                .root
                .parent()
                .ok_or_else(|| io::Error::other("missing supervisor root"))?;
            crate::discord::verify_connector_worker_input(
                supervisor,
                state.socket.to_str().unwrap_or_default(),
                origin["installation_id"].as_str().unwrap_or_default(),
                &self.agent,
                operation,
                &args,
            )?;
            origin
        } else {
            Value::Null
        };
        let intent = if worker_origin {
            providers::agy_input::intent(text, &origin)?
        } else {
            codex_receipt::hash(text)
        };
        {
            let _operation = lock_operation();
            // Recheck selected history after the operation queue. The durable binding
            // commits direct text to this provider. Speech still needs live call consent.
            if self.is_discord_manager()
                && self.manager["discussion_slot"] == self.agent
                && let Err(error) = crate::discord::verify_connector_input(
                    &self.manager,
                    operation,
                    body,
                    state.root.parent(),
                )
            {
                if error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<codex_receipt::SelectedUnavailable>())
                {
                    return codex_receipt::reject_selected(
                        &state.root,
                        &self.dir,
                        operation,
                        session,
                        instance,
                        body,
                    );
                }
                if body["origin"]["decision"].is_object()
                    && error
                        .get_ref()
                        .is_some_and(|cause| cause.is::<codex_receipt::StaleChoice>())
                {
                    return codex_receipt::reject_choice(
                        &state.root,
                        &self.dir,
                        operation,
                        session,
                        instance,
                        body,
                    );
                }
                return Err(error);
            }
            if worker_origin {
                codex_receipt::bind_intent(&state.root, operation, session, instance, &intent)?;
            } else {
                codex_receipt::bind(&state.root, operation, session, instance, text)?;
            }
        }
        if let Some(record) = codex_receipt::load_for(
            &self.dir,
            operation,
            session,
            &self.token,
            &thread,
            &self.agent,
        )? {
            if record["intent"] != intent || record["receipt"]["session"] != session {
                return Err(io::Error::other(
                    "semantic operation is already bound to another request",
                ));
            }
            return Ok(record["receipt"].clone());
        }
        if scheduled.is_none() && self.manager.is_null() {
            self.semantic_target()?;
        }
        let mut shim = self.dial()?;
        shim.set_read_timeout(Some(Duration::from_secs(if self.agent == "agy" {
            12
        } else {
            7
        })))?;
        runtime::write_control(
            &mut shim,
            &json!({
                "type":"semantic","operation_id":operation,"session":session,
                "session_instance":instance,"text":text,"origin":origin,"schedule_attempt":scheduled,
                "manager_admission":body["manager_admission"],"composer_send":body
            }),
        )?;
        let reply = runtime::read_control(&mut shim)?;
        if reply["type"] != "semantic_result" {
            return Err(io::Error::other(field(&reply, "error").to_owned()));
        }
        if reply["receipt"]["operation_id"] != operation || reply["receipt"]["session"] != session {
            return Err(io::Error::other(
                "uncorrelated provider semantic receipt; outcome unknown",
            ));
        }
        self.semantic_status(operation, session, &state.root)?
            .ok_or_else(|| io::Error::other("semantic receipt is unavailable"))
    }

    pub(super) fn provider_directory(&self) -> &Path {
        &self.effective
    }

    fn verified_exit(&self) -> Option<Value> {
        self.exit()
            .ok()
            .filter(|_| owner_gone(&self.dir, &self.token).unwrap_or(false))
    }

    pub(super) fn confirm_idle_observation(&self) -> io::Result<bool> {
        let _live = self.dial()?;
        let record = runtime::read_json(&self.dir.join("observation.json"))?;
        let status = &record["status"];
        Ok(record["token"] == self.token
            && status["Process"] == "running"
            && status["Turn"] == "idle"
            && status["Interaction"] == "none"
            && !status.get("Attention").is_some_and(|value| value != false)
            && !status
                .get("ObservationGap")
                .is_some_and(|value| value != false)
            && self.observed_status.lock().unwrap().as_ref() == Some(status))
    }

    pub(super) fn workspace_unconfirmed(&self) -> bool {
        self.verified_exit().is_none()
    }

    pub(super) fn scheduled_state(&self) -> WorkerState {
        let exit = self.verified_exit();
        if exit.as_ref().is_some_and(|row| row["error"].is_string())
            || exit.is_some()
                && self.agent == "agy"
                && self
                    .schedule
                    .as_ref()
                    .and_then(|binding| self.agy_schedule_observation(&binding.attempt_id))
                    .is_some_and(|row| row["phase"] == "startup_refused")
        {
            return WorkerState::StartupRefused;
        }
        if self.schedule.as_ref().is_some_and(|b| {
            self.scheduled_proof(&b.attempt_id)
                .is_some_and(|p| p["outcome"] == "usageLimitExceeded")
        }) {
            return if exit.is_some() {
                WorkerState::QuotaStopped
            } else {
                WorkerState::Quota
            };
        }
        if exit.is_some() {
            return WorkerState::Stopped;
        }
        if self.is_live() {
            if self.agent == "claude"
                && !self.dir.join("schedule-prompt.json").exists()
                && self.schedule.as_ref().is_some_and(|b| {
                    self.status_exchange(&json!({
                        "type":"schedule_claude_attention","attempt":b.attempt_id,
                    }))
                    .is_ok_and(|reply| reply["type"] == "ok" && reply["attention"] == true)
                })
            {
                return WorkerState::NeedsInput;
            }
            if self.agent == "agy"
                && self
                    .schedule
                    .as_ref()
                    .and_then(|binding| self.agy_schedule_observation(&binding.attempt_id))
                    .is_some_and(|record| record["phase"] == "permission")
            {
                return WorkerState::NeedsInput;
            }
            let status = self.observed_status.lock().unwrap();
            return if status.as_ref().is_some_and(|s| s["Interaction"] != "none") {
                WorkerState::NeedsInput
            } else {
                WorkerState::Running
            };
        }
        WorkerState::Unknown
    }

    pub(super) fn send_scheduled(
        &self,
        state: &super::State,
        session: &str,
        attempt: &str,
        text: &str,
        begin: &mut dyn FnMut() -> ScheduleResult<()>,
    ) -> ScheduleResult<()> {
        if !worker::prompt_fits(text, true) {
            return Err("scheduled opening prompt exceeds the native frame limit".into());
        }
        if self.agent == "claude" {
            return self.send_scheduled_claude(session, attempt, text, begin);
        }
        let observation = match runtime::read_json(&self.dir.join("observation.json")) {
            Ok(value) => value,
            Err(e) if self.agent == "agy" && e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if observation["token"] != self.token
            || observation["schedule_ready"] != true
            || self.status_exchange(&json!({"type":"schedule_ready","attempt":attempt}))?["type"]
                != "ok"
        {
            return Ok(());
        }
        let operation = codex_receipt::operation()?;
        begin()?;
        runtime::write_json(
            &self.dir.join("schedule-prompt.json"),
            &json!({
                "operation":operation,"session":session,"attempt":attempt,
                "conversation_id":observation["conversation_id"],
            }),
        )?;
        if self.agent == "agy" {
            let reply = self.status_exchange(&json!({
                "type":"schedule_agy_prompt","attempt":attempt,"operation":operation,
                "conversation_id":observation["conversation_id"], "text":text,
            }))?;
            return if reply["type"] == "ok" {
                Ok(())
            } else {
                Err("Antigravity opening prompt outcome is uncertain".into())
            };
        }
        let reply = self.semantic_send_inner(&json!({
            "operation_id":operation,"body_version":1,"composer_send":{
                "session":session,"session_instance":codex_receipt::instance(&self.token),"text":text,
            },
        }), session, state, Some(attempt))?;
        if reply["state"] != "native_accepted" {
            return Err("native opening prompt outcome is uncertain".into());
        }
        Ok(())
    }

    fn send_scheduled_claude(
        &self,
        session: &str,
        attempt: &str,
        text: &str,
        begin: &mut dyn FnMut() -> ScheduleResult<()>,
    ) -> ScheduleResult<()> {
        if !providers::claude::scheduled_text(text) {
            return Err(
                "scheduled Claude opening prompt contains terminal control characters".into(),
            );
        }
        let ready = self.status_exchange(&json!({"type":"schedule_ready","attempt":attempt}))?;
        if ready["type"] != "ok" {
            return Ok(());
        }
        let operation = codex_receipt::operation()?;
        let conversation = field(&ready, "conversation_id");
        if !providers::claude::canonical_id(conversation) {
            return Err("scheduled Claude conversation was not reserved".into());
        }
        begin()?;
        runtime::write_json(
            &self.dir.join("schedule-prompt.json"),
            &json!({
                "token":self.token,"operation":operation,"session":session,"attempt":attempt,
                "conversation_id":conversation,"text_hash":providers::claude::text_hash(text),
            }),
        )?;
        let reply = self.status_exchange(&json!({
            "type":"schedule_claude_prompt","attempt":attempt,"operation":operation,"text":text,
        }))?;
        if reply["type"] != "ok" {
            return Err("Claude opening prompt outcome is uncertain".into());
        }
        Ok(())
    }

    fn agy_schedule_observation(&self, attempt: &str) -> Option<Value> {
        let record = runtime::read_json(&self.dir.join("observation.json")).ok()?;
        (record["token"] == self.token && record["attempt"] == attempt).then_some(record)
    }

    fn scheduled_proof(&self, attempt: &str) -> Option<Value> {
        if self.agent == "agy" {
            let proof = self.agy_schedule_observation(attempt)?;
            let prompt = runtime::read_json(&self.dir.join("schedule-prompt.json")).ok()?;
            if proof["phase"] != "finished"
                || prompt["attempt"] != attempt
                || prompt["session"].as_str()?.split_once('/')?.1 != self.id
                || field(&prompt, "operation").is_empty()
                || proof["conversation_id"] != prompt["conversation_id"]
                || proof["operation"] != prompt["operation"]
                || !codex_receipt::canonical_thread(field(&proof, "conversation_id"))
            {
                return None;
            }
            return Some(
                json!({"outcome":"completed","item":"final-assistant","text":proof["text"]}),
            );
        }
        let proof = runtime::read_json(&self.dir.join("schedule-finish.json")).ok()?;
        let prompt = runtime::read_json(&self.dir.join("schedule-prompt.json")).ok()?;
        let session = prompt["session"].as_str()?;
        if session.split_once('/')?.1 != self.id
            || proof["token"] != self.token
            || proof["attempt"] != attempt
            || prompt["attempt"] != attempt
            || proof["operation"] != prompt["operation"]
        {
            return None;
        }
        if self.agent == "claude" {
            let meta = runtime::read_json(&self.dir.join("session.json")).ok()?;
            if field(&prompt, "operation").is_empty()
                || prompt["token"] != self.token
                || proof["conversation_id"] != prompt["conversation_id"]
                || proof["conversation_id"] != meta["schedule_claude_conversation"]
                || !providers::claude::canonical_id(field(&proof, "item"))
            {
                return None;
            }
            return Some(proof);
        }
        let operation = field(&prompt, "operation");
        let receipt = self
            .semantic_status(operation, session, self.dir.parent()?)
            .ok()??;
        if receipt["state"] != "native_accepted"
            || receipt["native_turn_id"] != proof["turn"]
            || receipt["native_session_id"] != proof["thread"]
        {
            return None;
        }
        Some(proof)
    }

    pub(super) fn scheduled_closing(&self, _: &str, attempt: &str, summary: &str) -> bool {
        let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        self.scheduled_proof(attempt).is_some_and(|proof| {
            proof["outcome"] == "completed"
                && !field(&proof, "item").is_empty()
                && normalize(field(&proof, "text")).contains(&normalize(summary))
        })
    }

    pub(super) fn scheduled_handoff(&self, _: &str, attempt: &str) -> Option<String> {
        let proof = self.scheduled_proof(attempt)?;
        let text: String = field(&proof, "text").chars().take(500).collect();
        (!text.is_empty()).then(|| format!(" Previous assistant message: {text}"))
    }

    pub(super) fn project_schedule(&self) -> io::Result<bool> {
        let mut labels = self.labels.lock().unwrap();
        if labels.schedule_projected {
            return Ok(false);
        }
        let path = self.dir.join("session.json");
        let mut meta = runtime::read_json(&path)?;
        if field(&meta, "id") != self.id
            || field(&meta, "token") != self.token
            || worker::read_binding(&meta)?.as_ref().map(|b| &b.attempt_id)
                != self.schedule.as_ref().map(|b| &b.attempt_id)
        {
            return Err(io::Error::other(
                "scheduled session reservation identity changed",
            ));
        }
        meta["schedule_projected"] = json!(true);
        meta["scheduled_completed"] = json!(true);
        meta["tag"] = json!("automation");
        runtime::write_json(&path, &meta)?;
        labels.schedule_projected = true;
        labels.scheduled_completed = true;
        labels.tag = "automation".into();
        Ok(true)
    }

    fn opencode_native(&self) -> io::Result<Value> {
        let native = opencode::receipts::native(&self.dir, &self.token)?;
        if native["directory"].as_str().map(Path::new) != Some(self.effective.as_path()) {
            return Err(io::Error::other("OpenCode checkout identity changed"));
        }
        Ok(native)
    }

    fn opencode_exchange(&self, request: &Value) -> io::Result<Value> {
        if self.agent != "opencode" {
            return Err(io::Error::other("session has no managed OpenCode runtime"));
        }
        let mut stream = self.dial_opencode()?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        runtime::write_control(&mut stream, request)?;
        let response = runtime::read_control(&mut stream)?;
        if response["type"] != "opencode_result" {
            return Err(io::Error::other(field(&response, "error").to_owned()));
        }
        Ok(response["body"].clone())
    }

    fn dial_opencode(&self) -> io::Result<UnixStream> {
        let owner = self.owner_identity()?;
        match self.dial_owner(owner) {
            // No semantic request has been written while exchanging the private hello.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                if self.owner_identity()? != owner {
                    return Err(io::Error::other("OpenCode shim changed during handshake"));
                }
                self.dial_owner(owner)
            }
            result => result,
        }
    }

    pub(super) fn opencode_history(&self, limit: u64, before: &str) -> io::Result<Value> {
        self.opencode_exchange(&json!({"type":"opencode_history","limit":limit,"before":before}))
    }

    pub(super) fn opencode_action(
        &self,
        session: &str,
        operation: &str,
        kind: &str,
        body: &Value,
        state: &super::State,
    ) -> io::Result<Value> {
        if kind == "decision" {
            opencode::validate_decision(body)?;
        }
        let native = self.opencode_native()?;
        let instance = field(&native, "sessionInstance");
        if body["session"] != session
            || body["session_instance"] != instance
            || !codex_receipt::timely(operation)
        {
            return Err(io::Error::other("invalid or stale OpenCode operation"));
        }
        {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(operation);
            let _operation = state.operation_locks
                [usize::from(digest[0]) % state.operation_locks.len()]
            .lock()
            .unwrap();
            codex_receipt::bind(
                &state.root,
                operation,
                session,
                instance,
                &opencode::receipts::intent(body),
            )?;
        }
        if let Some(saved) =
            self.opencode_operation_status(session, operation, kind, &state.root)?
        {
            return Ok(saved);
        }
        let sent = self.opencode_exchange(&json!({
            "type":"opencode_operation","session":session,"operation_id":operation,"kind":kind,"body":body
        }));
        match opencode::receipts::read(&self.dir, &self.token, session, operation)? {
            Some(saved)
                if saved["kind"] == kind && saved["intent"] == opencode::receipts::intent(body) =>
            {
                Ok(saved["receipt"].clone())
            }
            Some(_) => Err(io::Error::other("uncorrelated OpenCode operation receipt")),
            None => match sent {
                Ok(_) => Err(io::Error::other(
                    "OpenCode operation outcome is unknown; inspect --status",
                )),
                Err(error) => Err(error),
            },
        }
    }

    pub(super) fn opencode_operation_status(
        &self,
        session: &str,
        operation: &str,
        kind: &str,
        root: &Path,
    ) -> io::Result<Option<Value>> {
        let Some(mut record) =
            opencode::receipts::read(&self.dir, &self.token, session, operation)?
        else {
            return Ok(None);
        };
        if record["kind"] != kind {
            return Err(io::Error::other(
                "operation belongs to a different OpenCode action",
            ));
        }
        codex_receipt::verify_binding(
            root,
            operation,
            session,
            field(&record["receipt"], "session_instance"),
            &codex_receipt::hash(field(&record, "intent")),
        )?;
        if matches!(
            field(&record["receipt"], "state"),
            "uncertain" | "outcome_unknown" | "native_accepted"
        ) && self
            .opencode_exchange(&json!({
                "type":"opencode_operation","session":session,"operation_id":operation,"kind":kind,
            }))
            .is_ok()
        {
            record = opencode::receipts::read(&self.dir, &self.token, session, operation)?
                .ok_or_else(|| io::Error::other("OpenCode operation receipt disappeared"))?;
        }
        Ok(Some(record["receipt"].clone()))
    }

    pub(super) fn is_scheduled_agy(&self) -> bool {
        self.agent == "agy" && self.schedule.is_some()
    }

    pub(super) fn status_exchange(&self, request: &Value) -> io::Result<Value> {
        let mut shim = self.dial()?;
        runtime::write_control(&mut shim, request)?;
        runtime::read_control(&mut shim)
    }

    pub(super) fn pilot_replies(&self) -> Vec<Value> {
        if self.agent != "claude" && !(self.agent == "codex" && self.owner_interactive) {
            return Vec::new();
        }
        match runtime::read_json(&self.dir.join("pilot-replies.json")) {
            Ok(file) if file["token"] == self.token => file["captures"]
                .as_array()
                .filter(|list| list.len() <= 16)
                .cloned()
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub(super) fn live_switch_snapshot(&self) -> io::Result<LiveSessionState> {
        self.reconcile();
        let phase = self.state.lock().unwrap().0;
        match phase {
            Phase::Exited | Phase::Lost => Ok(LiveSessionState::Inactive),
            Phase::Starting => Ok(LiveSessionState::Starting),
            Phase::Running => {
                if self.is_discord_manager() {
                    return Ok(LiveSessionState::Blocked(format!(
                        "session {} is a Discord manager",
                        self.id
                    )));
                }
                if self.schedule.is_some() {
                    return Ok(LiveSessionState::Blocked(format!(
                        "session {} is a scheduled worker",
                        self.id
                    )));
                }
                let (pid, birth) = match self.owner_identity() {
                    Ok(id) => id,
                    Err(_) if self.exit().is_ok() => {
                        self.reconcile();
                        return Ok(LiveSessionState::Inactive);
                    }
                    Err(err) => return Err(err),
                };
                if let Err(err) = self.dial_owner((pid, birth)) {
                    if self.exit().is_ok() {
                        self.reconcile();
                        return Ok(LiveSessionState::Inactive);
                    }
                    return Err(err);
                }
                let token_sha256 = format!("{:x}", Sha256::digest(self.token.as_bytes()));
                Ok(LiveSessionState::Live(
                    crate::upgrade::live_journal::ExpectedSession {
                        id: self.id.clone(),
                        pid,
                        birth,
                        token_sha256,
                        agent: self.agent.clone(),
                        inflight: format!("{pid}-{birth}"),
                    },
                ))
            }
        }
    }

    /// Strictly verifies an expected live session during live-switch adoption.
    /// Returns `Ok(true)` if live and verified via shim handshake, `Ok(false)` on a verified
    /// natural exit, and `Err` if the live member is missing, mismatched, or unreachable.
    pub(super) fn verify_adopted(
        &self,
        expected: &crate::upgrade::live_journal::ExpectedSession,
    ) -> io::Result<bool> {
        let token_sha256 = format!("{:x}", Sha256::digest(self.token.as_bytes()));
        if self.id != expected.id || token_sha256 != expected.token_sha256 {
            return Err(io::Error::other(format!(
                "adopted session {} identity mismatch",
                expected.id
            )));
        }
        self.reconcile();
        if self.exit().is_ok() {
            return Ok(false);
        }
        let (pid, birth) = self.owner_identity()?;
        if pid != expected.pid || birth != expected.birth {
            return Err(io::Error::other(format!(
                "adopted session {} owner process changed ({pid}-{birth} != {}-{})",
                expected.id, expected.pid, expected.birth
            )));
        }
        self.dial_owner((pid, birth))?;
        self.transition(Phase::Running);
        Ok(true)
    }

    pub(super) fn has_verified_exit(&self) -> bool {
        self.exit().is_ok()
    }

    pub(super) fn reconcile(&self) -> bool {
        let (previous, _) = self.state.lock().unwrap().clone();
        if previous == Phase::Exited {
            return false;
        }
        if previous == Phase::Running
            && self
                .proven_owner
                .get()
                .is_some_and(|(pid, start)| runtime::birth(*pid).ok() == Some(*start))
        {
            return self.refresh_provider_status();
        }
        if let Ok(exit) = self.exit() {
            if let Some(at) = exit["finished_at"].as_str() {
                *self.state.lock().unwrap() = (Phase::Exited, at.into());
                return true;
            }
            return self.transition(Phase::Exited);
        }
        if self.dial().is_ok() {
            return self.transition(Phase::Running);
        }
        if self.opened.elapsed() >= Duration::from_secs(3) {
            return self.transition(Phase::Lost);
        }
        false
    }

    fn refresh_provider_status(&self) -> bool {
        let Ok(record) = runtime::read_json(&self.dir.join("observation.json")) else {
            return false;
        };
        if field(&record, "token") != self.token {
            return false;
        }
        let guard_changed = if self.agent == "codex" {
            let mut view = self.context_guard_view.lock().unwrap();
            let next = record["context_guard"]
                .is_object()
                .then(|| record["context_guard"].clone());
            if *view == next {
                false
            } else {
                *view = next;
                true
            }
        } else {
            false
        };
        let renamed = self.agent == "agy"
            && self
                .observe_agy_title(&record["provider_title"])
                .unwrap_or(false);
        let stale_open_code = json!({"Process":"running","Turn":"unknown","Interaction":"none","ObservationGap":true});
        let status = if self.agent == "opencode"
            && record["observed_ms"]
                .as_u64()
                .is_none_or(|ms| crate::ipc::spawn::now_ms().saturating_sub(ms) > 15_000)
        {
            &stale_open_code
        } else {
            &record["status"]
        };
        if status["Process"] != "running"
            || !matches!(field(status, "Turn"), "active" | "idle" | "unknown")
            || !matches!(
                field(status, "Interaction"),
                "none" | "permission" | "prompt" | "error"
            )
        {
            return renamed || guard_changed;
        }
        let mut observed = self.observed_status.lock().unwrap();
        if observed.as_ref() == Some(status) {
            return renamed || guard_changed;
        }
        *observed = Some(status.clone());
        drop(observed);
        self.state.lock().unwrap().1 = now();
        true
    }

    fn observe_agy_title(&self, title: &Value) -> io::Result<bool> {
        let name = sanitize_name(field(title, "name"));
        let Some(observed) = title["observed_ns"].as_u64() else {
            return Ok(false);
        };
        let mut labels = self.labels.lock().unwrap();
        if name.is_empty() {
            return Ok(false);
        }
        let path = self.dir.join("session.json");
        let mut meta = runtime::read_json(&path)?;
        if field(&meta, "token") != self.token || field(&meta, "id") != self.id {
            return Err(io::Error::other("session reservation identity changed"));
        }
        let previous = &meta["agy_title"];
        if previous["observed_ns"].as_u64().unwrap_or(0) >= observed || previous["name"] == name {
            return Ok(false);
        }
        let set_at = OffsetDateTime::parse(field(&meta, "name_set_at"), &Rfc3339)
            .map(|at| at.unix_timestamp_nanos())
            .unwrap_or(0);
        let baseline = previous.is_null() && set_at != 0;
        let changed = !baseline && i128::from(observed) > set_at && labels.name != name;
        meta["agy_title"] = json!({"name": name, "observed_ns": observed});
        if changed {
            let timestamp = OffsetDateTime::from_unix_timestamp_nanos(i128::from(observed))
                .map_err(io::Error::other)?
                .format(&Rfc3339)
                .map_err(io::Error::other)?;
            meta["name_set_at"] = json!(timestamp);
            meta["name"] = json!(name);
        }
        runtime::write_json(&path, &meta)?;
        if changed {
            labels.name = name;
        }
        Ok(changed)
    }

    pub(super) fn expand_agy_resume(&self, request: &mut Value, source: &str) -> io::Result<()> {
        if self.agent != "agy" || self.exit().is_err() {
            return Err(io::Error::other(
                "resume requires an exited Antigravity session",
            ));
        }
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        if field(&meta, "token") != self.token || field(&meta, "id") != self.id {
            return Err(io::Error::other("session reservation identity changed"));
        }
        let launch = &mut request["launch"];
        let options = launch["options"]
            .as_object_mut()
            .ok_or_else(|| io::Error::other("invalid resume options"))?;
        let relocate = options.remove("resume_relocate");
        if options.remove("resume_from").is_none()
            || options.contains_key("resume_conversation_id")
            || relocate.as_ref().is_some_and(|value| value != "true")
        {
            return Err(io::Error::other("invalid Antigravity resume options"));
        }
        let observed = runtime::read_json(&self.dir.join("observation.json")).ok();
        let history = &meta["agy_launch"]["options"];
        let conversation = observed
            .as_ref()
            .filter(|record| record["token"] == self.token)
            .map(|record| field(record, "conversation_id"))
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| field(history, "resume_conversation_id"));
        if !codex_receipt::canonical_thread(conversation) {
            return Err(io::Error::other(
                "no captured Antigravity conversation identity",
            ));
        }
        for key in ["model", "mode", "dangerously-skip-permissions"] {
            if let Some(value) = history.get(key) {
                options.entry(key).or_insert_with(|| value.clone());
            }
        }
        options.insert("resume_conversation_id".into(), json!(conversation));
        if relocate.is_none() {
            let cwd = self.resume_directory()?;
            if !field(launch, "cwd").is_empty()
                && !fs::canonicalize(field(launch, "cwd"))
                    .is_ok_and(|path| path == Path::new(&self.cwd) || path == cwd)
            {
                return Err(io::Error::other(
                    "resume directory differs from the original workspace",
                ));
            }
            launch["cwd"] = json!(cwd);
        } else if !Path::new(field(launch, "cwd")).is_absolute() {
            return Err(io::Error::other(
                "resume relocation requires an absolute directory",
            ));
        }
        if field(launch, "name").is_empty() {
            launch["name"] = meta["name"].clone();
        }
        launch["tag"] = meta["tag"].clone();
        request["resolved_agy_source"] = json!(source);
        Ok(())
    }

    fn transition(&self, next: Phase) -> bool {
        let mut current = self.state.lock().unwrap();
        if current.0 == next || current.0 == Phase::Exited {
            return false;
        }
        *current = (next, now());
        true
    }

    pub(super) fn may_occupy_slot(&self) -> bool {
        // A lost transport can reconcile to Running during another admission.
        self.state.lock().unwrap().0 != Phase::Exited
    }

    pub(super) fn is_live(&self) -> bool {
        matches!(
            self.state.lock().unwrap().0,
            Phase::Starting | Phase::Running
        )
    }

    pub(super) fn incarnation(&self) -> String {
        codex_receipt::instance(&self.token)
    }
    pub(super) fn repair_checkout_reservation(&self) -> io::Result<()> {
        if let Some((repo, record)) = self.checkout_record()? {
            crate::workspace::repair_reservation(&repo, &self.id, &record)?;
        }
        Ok(())
    }

    pub(super) fn verify_effective(&self) -> io::Result<&Path> {
        self.checked_directory(crate::workspace::verify)
    }

    pub(super) fn resume_directory(&self) -> io::Result<&Path> {
        self.checked_directory(crate::workspace::verify_resume)
    }

    fn checked_directory(
        &self,
        check: fn(&Path, &str, &Value) -> io::Result<()>,
    ) -> io::Result<&Path> {
        if let Some((repo, record)) = self.checkout_record()? {
            check(&repo, &self.id, &record)?;
        } else {
            let meta = runtime::read_json(&self.dir.join("session.json"))?;
            let actual = self.effective.metadata()?;
            if self.effective.canonicalize()? != self.effective
                || !actual.is_dir()
                || !crate::workspace::matches_path(
                    &meta["cwd_identity"],
                    &meta["cwd_volume"],
                    &self.effective,
                    &actual,
                )
            {
                return Err(io::Error::other(
                    "source checkout identity changed or cannot be proved",
                ));
            }
        }
        Ok(&self.effective)
    }
    pub(super) fn uses_directory(&self, root: &Path) -> bool {
        [Path::new(&self.cwd), self.effective.as_path()]
            .into_iter()
            .any(|p| {
                p.starts_with(root) || p.canonicalize().is_ok_and(|path| path.starts_with(root))
            })
    }
    pub(super) fn checkout_record(&self) -> io::Result<Option<(PathBuf, Value)>> {
        let data = runtime::read_json(&self.dir.join("session.json"))?;
        if data["token"] != self.token || data["id"] != self.id || data["cwd"] != self.cwd {
            return Err(io::Error::other("session reservation identity changed"));
        }
        if data["checkout"].is_null() {
            return Ok(None);
        }
        if data["checkout"]["path"].as_str().map(Path::new) != Some(&self.effective) {
            return Err(io::Error::other("session checkout identity changed"));
        }
        Ok(Some((PathBuf::from(&self.cwd), data["checkout"].clone())))
    }

    pub(super) fn set_label(&self, key: &str, input: &str) -> io::Result<bool> {
        let mut labels = self.labels.lock().unwrap();
        let mut value = sanitize_name(input);
        if key == "tag" {
            value = value.trim().to_owned();
        }
        if (key == "name" && labels.name == value) || (key == "tag" && labels.tag == value) {
            return Ok(false);
        }
        let path = self.dir.join("session.json");
        let mut meta = runtime::read_json(&path)?;
        if field(&meta, "id") != self.id || field(&meta, "token") != self.token {
            return Err(io::Error::other("session reservation identity changed"));
        }
        if key == "name" {
            meta["name_set_at"] = json!(now());
        }
        meta[key] = json!(value);
        if key == "tag" && value != "automation" {
            meta["scheduled_completed"] = json!(false);
        }
        runtime::write_json(&path, &meta)?;
        if key == "name" {
            labels.name = value;
        } else {
            if value != "automation" {
                labels.scheduled_completed = false;
            }
            labels.tag = value;
        }
        Ok(true)
    }

    pub(super) fn resume_manager_reservation(&self, prepared: Prepared) -> io::Result<()> {
        match fs::symlink_metadata(self.dir.join("claimed")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return Err(io::Error::other(
                    "manager launch might already have started",
                ));
            }
            Err(err) => return Err(err),
        }
        let saved = runtime::read_json(&self.dir.join("session.json"))?;
        if self.manager != prepared.manager
            || saved["provider"]["identity"] != prepared.provider.identity
            || saved["provider"]["executable"] != json!(prepared.provider.executable)
            || saved["provider"]["version"] != prepared.provider.version
            || saved["cwd"] != json!(prepared.cwd)
        {
            return Err(io::Error::other(
                "manager reservation no longer matches its original provider and scope",
            ));
        }
        *self.launch_plan.lock().unwrap() = Some((prepared.provider, Value::Null));
        self.transition(Phase::Starting);
        Ok(())
    }

    pub(super) fn native_cli_manager(&self) -> bool {
        self.manager["launch"]["manager"]["native_cli"] == true
    }

    pub(super) fn authorize_mail_child(
        &self,
        full: &str,
        claim: &str,
        cwd: &Path,
    ) -> io::Result<Value> {
        let project = std::fs::canonicalize(cwd)?;
        let vm = self.native_cli_manager();
        if !super::mail::matches_binding(&self.manager, &self.token, claim)
            || !project.is_dir()
            || project != cwd
            || !vm && project != self.effective
        {
            return Err(io::Error::other(
                "dispatcher worker authority or project does not match",
            ));
        }
        let status = self.manager_operation(
            &json!({"op":"manager_runtime","body_version":1,"session_id":full,
            "manager_runtime_request":{"session_instance":codex_receipt::provider_instance(&self.agent, &self.token)}}),
        )?;
        let native = &status["manager_runtime"];
        let nonce = field(&native["turn"], "native_input_id");
        if native["turn"]["state"] != "running"
            || nonce.len() != 64
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(io::Error::other(
                "dispatcher worker launch requires a proved active parent input",
            ));
        }
        Ok(
            json!({"discussion":native["binding"]["conversation_id"],"parent":self.id,
            "parent_incarnation":native["binding"]["session_instance"],"parent_input_hash":super::mail::parent_hash(nonce),
            "project":project}),
        )
    }

    pub(super) fn mail_checkout(&self) -> io::Result<(&Path, (u64, u64))> {
        let path = self.verify_effective()?;
        let data = runtime::read_json(&self.dir.join("session.json"))?;
        if data["token"] == self.token && data["id"] == self.id {
            let identity = if data["checkout"].is_null() {
                data["cwd_identity"].clone()
            } else {
                let witness = runtime::read_json(&self.dir.join("mail-checkout.json"))?;
                if witness["token"] != self.token || witness["path"] != json!(path) {
                    return Err(io::Error::other("worker checkout custody changed"));
                }
                witness["identity"].clone()
            };
            if let (Some(device), Some(inode)) = (identity[0].as_u64(), identity[1].as_u64()) {
                return Ok((path, (device, inode)));
            }
        }
        Err(io::Error::other("worker checkout identity unavailable"))
    }

    fn late_candidate(&self) -> bool {
        self.agent == "agy"
            && self.owner_interactive
            && self.schedule.is_none()
            && self.mailbox.is_null()
            && self.manager.is_null()
    }

    pub(super) fn late_incarnation(&self) -> String {
        codex_receipt::provider_instance(&self.agent, &self.token)
    }

    pub(super) fn late_worker(&self, full: &str, caller: Option<u32>) -> io::Result<Value> {
        let refused = || io::Error::other("worker is ineligible for a late mailbox");
        if !self.late_candidate() || !self.is_live() {
            return Err(refused());
        }
        let shim = self.owner_identity()?;
        let owner = runtime::read_json(&self.dir.join("owner.json"))?;
        let (_, caps) = self.dial_capabilities(shim)?;
        if !caps
            .as_array()
            .is_some_and(|caps| caps.iter().any(|cap| cap == super::late_mail_peer::CAP))
            || owner["token"] != self.token
            || owner["pid"] != shim.0
            || owner["birth"] != shim.1
            || owner["late_worker"]["pid"] != owner["worker_pid"]
        {
            return Err(refused());
        }
        let (path, identity) = self.mail_checkout()?;
        let worker = json!({
            "session":full,"incarnation":self.late_incarnation(),
            "shim":shim,"process":owner["late_worker"],"checkout":path,"checkout_identity":identity,
        });
        super::late_mail_peer::verify(&worker, caller)?;
        Ok(worker)
    }

    pub(super) fn mail_binding(&self, session: &str, proof: &str) -> io::Result<Value> {
        use subtle::ConstantTimeEq;
        if self.mailbox.is_null()
            || self.mailbox["structured"] == true
            || !self.is_live()
            || proof.len() != 64
            || !bool::from(
                super::mail::proof(&self.token, "worker")
                    .as_bytes()
                    .ct_eq(proof.as_bytes()),
            )
        {
            return Err(io::Error::other(
                "worker mailbox unavailable for this incarnation",
            ));
        }
        self.dial()?;
        Ok(
            json!({"Discussion":self.mailbox["discussion"],"Parent":self.mailbox["parent"],
            "Session":session,"Instance":codex_receipt::instance(&self.token),"Attempt":self.mailbox["attempt"],
            "Agent":self.agent,"Project":self.mailbox["project"],"ParentInputHash":self.mailbox["parent_input_hash"]}),
        )
    }

    pub(super) fn is_discord_manager(&self) -> bool {
        !self.manager.is_null()
            && field(&self.manager["launch"]["manager"], "conversation_id")
                .starts_with("discord-teammate-")
    }

    pub(super) fn dispatcher_runtime_has_draft(&self, request: &Value) -> io::Result<bool> {
        if request["body_version"] != 1
            || !self.is_discord_manager()
            || !self.is_live()
            || request["manager_runtime_request"]["session_instance"]
                != codex_receipt::provider_instance(&self.agent, &self.token)
        {
            return Ok(false);
        }
        crate::shim::manager_terminal::decode_probe(
            self.status_exchange(&json!({"type":"manager_direct_input"})),
        )
    }

    pub(super) fn owns_manager_launch(&self, conversation: &str, operation: &Value) -> bool {
        self.owns_manager(conversation) && self.manager["launch_operation"] == *operation
    }

    pub(super) fn owns_manager(&self, conversation: &str) -> bool {
        self.manager["launch"]["manager"]["conversation_id"] == conversation
    }

    pub(super) fn view(&self, endpoint: &str) -> Value {
        let state = self.state.lock().unwrap();
        let process = match state.0 {
            Phase::Starting | Phase::Running => "running",
            Phase::Exited => "exited",
            Phase::Lost => "lost",
        };
        let mut status = json!({"Process": process, "Turn": "unknown", "Interaction": "none"});
        if process == "running"
            && let Some(observed) = self.observed_status.lock().unwrap().as_ref()
        {
            status = observed.clone();
        }
        if self.hermes_native && process != "running" {
            status = hermes::unknown_native_status();
        }
        let group = if status["NativeWorkUnknown"] == true {
            "needs_input"
        } else if process != "running" {
            "completed"
        } else if status["Attention"] == true {
            "needs_input"
        } else if status["Turn"] != "idle" {
            "working"
        } else if status["Interaction"] != "none" {
            "needs_input"
        } else {
            "ready_for_review"
        };
        let labels = self.labels.lock().unwrap();
        let mut view = json!({
            "endpoint_id": endpoint, "id": format!("{endpoint}/{}", self.id),
            "agent": self.agent, "name": labels.name, "cwd": self.cwd,
            "status": status,
            "group": group, "group_entered_at": state.1, "last_activity": state.1,
            "created_at": self.created, "summary": "",
        });
        if let Some(profile) = self.lineage.get("launch_profile") {
            view["profile"] = profile["name"].clone();
        }
        if let Some(lineage) = self.lineage.as_object() {
            for key in ["spawned_from", "spawn_intent", "supervision"] {
                if let Some(value) = lineage.get(key) {
                    view[key] = value.clone();
                }
            }
        }
        if self
            .supervision_pending
            .load(std::sync::atomic::Ordering::Acquire)
        {
            view["supervision_pending"] = json!(true);
        }
        if let Some(source) = &self.resumed_from {
            view["resumed_from"] = if source.contains('/') {
                json!(source)
            } else {
                json!(format!("{endpoint}/{source}"))
            };
        }
        if let Some(id) = self.lineage["also_resumed_from"].as_str() {
            view["supersedes"] = json!([id]);
        }
        if labels.scheduled_completed && labels.tag == "automation" {
            view["scheduled_completed"] = json!(true);
        }
        if process == "running"
            && let Some(guard) = self.context_guard_view.lock().unwrap().as_ref()
        {
            view["context_guard"] = guard.clone();
        }
        if self.agent == "hermes" {
            self.hermes_view_fields(&mut view);
        }
        if !labels.tag.is_empty() {
            view["tag"] = json!(labels.tag);
        }
        if !self.mailbox.is_null() {
            view["role"] = json!("worker");
            view["worker_discussion"] = self.mailbox["discussion"].clone();
            view["worker_attempt"] = self.mailbox["attempt"].clone();
            view["worker_instance"] = json!(if self.mailbox["structured"] == true {
                codex_receipt::provider_instance(&self.agent, &self.token)
            } else {
                codex_receipt::instance(&self.token)
            });
        }
        if !self.manager.is_null() {
            view["role"] = json!("manager");
            view["manager_conversation_id"] =
                self.manager["launch"]["manager"]["conversation_id"].clone();
            view["capabilities"] = json!({"session_instance":codex_receipt::provider_instance(&self.agent,&self.token)});
        }
        view
    }

    fn launch_failed(&self) -> bool {
        self.exit().is_ok_and(|exit| exit["error"].is_string()) || self.failed_resume()
    }

    pub(super) fn discussion_hint(&self, view: &Value) -> super::discussions::Hint {
        let phase = self.state.lock().unwrap().0;
        let missing_owner = phase == Phase::Lost
            && self
                .dir
                .join("owner.json")
                .try_exists()
                .is_ok_and(|exists| !exists);
        // Exited sessions cannot change their native binding. Avoid reopening every
        // receipt from a long resume chain on each status update.
        let hint = || super::discussions::Hint {
            conversation_id: self.discussion_conversation_id(view),
            prelaunch_failed: missing_owner || phase == Phase::Exited && self.launch_failed(),
            unconfirmed: phase == Phase::Lost
                && !missing_owner
                && !writer_released(&self.dir, &self.token).unwrap_or(false),
        };
        if phase == Phase::Exited
            && (self.resumed_from.is_none() || self.dir.join("ready.json").is_file())
        {
            self.stopped_hint.get_or_init(hint).clone()
        } else {
            hint()
        }
    }

    fn discussion_conversation_id(&self, view: &Value) -> String {
        let existing = field(view, "conversation_id");
        if !existing.is_empty() {
            return existing.to_owned();
        }
        let observed = match self.agent.as_str() {
            "opencode" => opencode::receipts::native(&self.dir, &self.token)
                .ok()
                .map(|record| field(&record, "rootID").to_owned())
                .filter(|id| !id.is_empty()),
            "codex" | "claude" | "agy" => runtime::read_json(&self.dir.join("observation.json"))
                .ok()
                .filter(|record| record["token"] == self.token)
                .map(|record| {
                    // A blank starter has no saved discussion of its own.
                    if self.reserved_conversation.is_none()
                        && (self.agent == "codex"
                            && record["rollout"].is_null()
                            && record["opened"]
                                .as_object()
                                .is_some_and(|roots| !roots.is_empty())
                            || self.agent == "claude" && self.blank_claude_start(&record))
                    {
                        String::new()
                    } else {
                        field(&record, "conversation_id").to_owned()
                    }
                })
                .filter(|id| !id.is_empty()),
            _ => None,
        };
        observed
            .or_else(|| self.reserved_conversation.clone())
            .unwrap_or_default()
    }

    fn blank_claude_start(&self, observed: &Value) -> bool {
        let id = field(observed, "conversation_id");
        (self.dir.join("claude-thread-changed.json").exists()
            || observed["claude_previous"]
                .as_array()
                .is_some_and(|ids| !ids.is_empty()))
            && runtime::read_json(&self.dir.join("session.json")).is_ok_and(|meta| {
                let home = Path::new(field(&meta["claude_profile"], "home"));
                meta["token"] == self.token
                    && providers::claude::transcript(home, &self.effective, id).is_err_and(|e| {
                        matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::WouldBlock
                        )
                    })
            })
    }
}

pub(super) fn codex_resume_args(thread: &str, cwd: &Path, model: &str) -> Vec<String> {
    let mut args = vec![
        "resume".into(),
        thread.into(),
        "-c".into(),
        "check_for_update_on_startup=false".into(),
        "--cd".into(),
        cwd.to_string_lossy().into_owned(),
    ];
    if !model.is_empty() {
        args.extend(["--model".into(), model.into()]);
    }
    args
}

pub(crate) fn unrestricted_owner(data: &Value) -> bool {
    data["manager"].is_null()
        && data["schedule"].is_null()
        && data["worker_discussion"].is_null()
        && field(data, "role").is_empty()
}

pub(crate) fn ordinary_viewer(data: &Value) -> bool {
    data.is_object()
        && unrestricted_owner(data)
        && data["lineage"]["worker_discussion"].is_null()
        && data["lineage"]["supervision"].is_null()
        && data["lineage"]["spawn_intent"].is_null()
        && data["lineage"]["spawned_from"].is_null()
        && data["mailbox"].is_null()
        && data["go_rollback"].is_null()
        && data["lineage"]["hands_off"].is_null()
}

fn now() -> String {
    runtime::timestamp_now()
}

fn claude_observation(dir: &Path, token: &str) -> io::Result<(Value, bool)> {
    let changed = match runtime::read_json(&dir.join("claude-thread-changed.json")) {
        Ok(marker) if marker == json!({"token":token}) => true,
        Ok(_) => return Err(io::Error::other("unverified Claude conversation change")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    let mut proof = runtime::read_json(&dir.join("observation.json"))?;
    if proof["token"] != token || !providers::claude::canonical_id(field(&proof, "conversation_id"))
    {
        return Err(io::Error::other(
            "no authenticated Claude conversation identity",
        ));
    }
    let native = native_claude_id(dir, token)?;
    let native_changed = !native.is_null() && native != proof["conversation_id"];
    proof["native_registration"] = native;
    Ok((proof, changed || native_changed))
}

fn native_claude_id(dir: &Path, token: &str) -> io::Result<Value> {
    match runtime::read_json(&dir.join("claude-native.json")) {
        Ok(record)
            if record["token"] == token
                && providers::claude::canonical_id(field(&record, "conversation_id")) =>
        {
            Ok(record["conversation_id"].clone())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        _ => Err(io::Error::other(
            "invalid Claude native session registration",
        )),
    }
}

pub(crate) fn exit_report(dir: &Path, token: &str) -> io::Result<Value> {
    let exit = runtime::read_json(&dir.join("exit.json"))?;
    let prelaunch = exit["error"].as_str().is_some_and(|s| !s.is_empty())
        && exit["code"].is_null()
        && exit["signal"].is_null();
    let normal = exit["code"].as_u64().is_some_and(|v| v <= 255) && exit["signal"].is_null();
    let signal = exit["signal"]
        .as_u64()
        .is_some_and(|v| (1..128).contains(&v))
        && exit["code"].is_null();
    if exit["token"] != token || !(prelaunch || exit["error"].is_null() && (normal || signal)) {
        return Err(io::Error::other("unproven session exit report"));
    }
    Ok(exit)
}

/// This boot's identity (Linux), recorded with each shim identity.
pub(crate) fn boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|id| id.trim().to_owned())
        .filter(|id| providers::claude::canonical_id(id))
}

/// The record names another boot, so none of its processes can be running. Records
/// without a boot id rely on PID and start time alone.
fn previous_boot(owner: &Value) -> bool {
    owner["boot_id"]
        .as_str()
        .filter(|id| providers::claude::canonical_id(id))
        .zip(boot_id())
        .is_some_and(|(recorded, current)| recorded != current)
}

/// `pid` no longer runs the process born at `birth`; an unknown birth proves nothing
/// unless the PID is free.
fn process_gone(pid: u32, birth: Option<u64>) -> io::Result<bool> {
    match runtime::birth(pid) {
        Ok(actual) => Ok(birth.is_some_and(|birth| actual != birth)),
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

/// A recorded group leader and every process left in its group are gone. A wrapper can
/// exit while the real CLI it started keeps writing in the same group.
fn leader_gone(owner: &Value, pid: &str, birth: &str) -> io::Result<bool> {
    let pid = owner[pid].as_u64().and_then(|pid| i32::try_from(pid).ok());
    let birth = owner[birth].as_u64();
    let (Some(pid), false) = (pid.filter(|pid| *pid > 1), birth == Some(0)) else {
        return Ok(false);
    };
    // SAFETY: kill with signal 0 only probes the process group.
    let group_empty = unsafe { libc::kill(-pid, 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    Ok(process_gone(pid as u32, birth)? && group_empty)
}

/// Only absence or a refused connection proves the app-server socket is quiet.
fn socket_quiet(path: &Path) -> io::Result<bool> {
    use rustix::io::{Errno, FdFlags, fcntl_setfd, ioctl_fionbio};
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};

    if !path.try_exists()? {
        return Ok(true);
    }
    // A full accept queue must keep the hold without stranding a probe thread.
    let probe = socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    fcntl_setfd(&probe, FdFlags::CLOEXEC)?;
    ioctl_fionbio(&probe, true)?;
    Ok(matches!(
        connect(&probe, &SocketAddrUnix::new(path)?),
        Err(Errno::NOENT | Errno::CONNREFUSED)
    ))
}

/// A writer without an exit report releases its conversation only when its shim, its
/// provider worker and any Codex app-server it started are all gone.
fn writer_released(dir: &Path, token: &str) -> io::Result<bool> {
    if !owner_gone(dir, token)? {
        return Ok(false);
    }
    let owner = runtime::read_json(&dir.join("owner.json"))?;
    if previous_boot(&owner) {
        return Ok(true);
    }
    let app_server_gone = owner["app_server_pid"].is_null()
        || leader_gone(&owner, "app_server_pid", "app_server_birth")?;
    Ok(leader_gone(&owner, "worker_pid", "worker_birth")?
        && app_server_gone
        && socket_quiet(&dir.join("b"))?)
}

/// A dead writer permits retiring its roster entry, never removing a checkout
/// without an exit report. Recheck the same proof after the retirement rename.
pub(super) fn deletion_stopped(dir: &Path, token: &str) -> io::Result<bool> {
    match exit_report(dir, token) {
        Ok(_) => return owner_gone(dir, token),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if !owner_gone(dir, token)? {
        return Ok(false);
    }
    if !runtime::read_json(&dir.join("session.json"))?["checkout"].is_null() {
        return Err(io::Error::other(
            "no exit report; session and checkout retained",
        ));
    }
    if !writer_released(dir, token)? {
        return Err(io::Error::other(
            "provider shutdown unproven; session retained",
        ));
    }
    Ok(true)
}

pub(crate) fn owner_gone(dir: &Path, token: &str) -> io::Result<bool> {
    let owner = match runtime::read_json(&dir.join("owner.json")) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // A native exec refusal precedes owner registration.
            return Ok(exit_report(dir, token)?["error"].is_string());
        }
        Err(e) => return Err(e),
    };
    let pid = owner["pid"]
        .as_u64()
        .and_then(|v| i32::try_from(v).ok())
        .filter(|v| *v > 1);
    let birth = owner["birth"].as_u64().filter(|n| *n > 0);
    let (Some(pid), Some(birth)) = (pid, birth) else {
        return Err(io::Error::other("invalid shim owner identity"));
    };
    if owner["token"] != token {
        return Err(io::Error::other("unproven shim owner record"));
    }
    if previous_boot(&owner) {
        return Ok(true);
    }
    process_gone(pid as u32, Some(birth))
}

#[cfg(test)]
mod schedule_custody_tests {
    use super::*;

    #[test]
    fn lost_session_keeps_workspace_until_verified_exit() {
        let id = runtime::random_id().unwrap();
        let dir = std::env::temp_dir().join(&id);
        runtime::private_dir(&dir).unwrap();
        let token = runtime::random_id().unwrap();
        runtime::write_json(
            &dir.join("session.json"),
            &json!({
                "schema":1, "id":id, "token":token, "created_at":now(), "name":"fixture",
                "cwd":dir, "provider":{"name":"codex","mode":"managed"},
            }),
        )
        .unwrap();
        let session = Session::load(dir.clone()).unwrap();
        assert!(!session.is_live());
        assert!(session.workspace_unconfirmed());
        runtime::write_json(
            &dir.join("exit.json"),
            &json!({"token":"other","error":"refused"}),
        )
        .unwrap();
        assert!(session.workspace_unconfirmed());
        runtime::write_json(
            &dir.join("exit.json"),
            &json!({"token":token,"error":"refused"}),
        )
        .unwrap();
        assert!(!session.workspace_unconfirmed());
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod writer_hold_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// A codex session whose shim and worker identities are `shim` and `worker`, with no
    /// exit record.
    fn crashed(shim: (u32, u64), worker: (u32, u64)) -> (Session, PathBuf) {
        crashed_with(shim, worker, json!({}))
    }

    fn crashed_with(shim: (u32, u64), worker: (u32, u64), extra: Value) -> (Session, PathBuf) {
        let id = runtime::random_id().unwrap();
        let dir = crate::test_temp::root().join(&id);
        runtime::private_dir(&dir).unwrap();
        let token = runtime::random_id().unwrap();
        runtime::write_json(
            &dir.join("session.json"),
            &json!({
                "schema":1, "id":id, "token":token, "created_at":now(), "name":"fixture",
                "cwd":dir, "provider":{"name":"codex","mode":"managed"},
                "codex_resume":{"thread":"thread-1"},
            }),
        )
        .unwrap();
        let mut owner = json!({"token":token,"pid":shim.0,"birth":shim.1,"worker_pid":worker.0,"worker_birth":worker.1});
        for (key, value) in extra.as_object().unwrap() {
            owner[key] = value.clone();
        }
        runtime::write_json(&dir.join("owner.json"), &owner).unwrap();
        (Session::load(dir.clone()).unwrap(), dir)
    }

    fn me() -> (u32, u64) {
        let pid = std::process::id();
        (pid, runtime::birth(pid).unwrap())
    }

    fn killed() -> (u32, u64) {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let identity = (child.id(), runtime::birth(child.id()).unwrap());
        child.kill().unwrap();
        child.wait().unwrap();
        identity
    }

    #[test]
    fn adopted_discord_shim_must_know_the_personal_ledger_before_input() -> io::Result<()> {
        let (session, dir) = crashed(me(), me());
        let listener = runtime::bind(&dir.join("p"))?;
        let peer = thread::spawn(move || {
            for current in [false, true] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut hello = runtime::read_control(&mut socket).unwrap();
                hello["capabilities"] = json!([crate::supervisor::late_mail_peer::CAP]);
                if current {
                    hello["capabilities"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!(crate::discord::INBOX_V4));
                }
                runtime::write_control(&mut socket, &hello).unwrap();
            }
        });
        assert_eq!(
            session.require_discord_inbox().unwrap_err().to_string(),
            crate::discord::SHIM_UPGRADE
        );
        session.require_discord_inbox()?;
        peer.join().unwrap();
        fs::remove_dir_all(dir)
    }

    #[test]
    fn a_killed_shim_and_worker_without_exit_record_release_the_conversation() {
        let (session, dir) = crashed(killed(), killed());
        assert!(!session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_claude_switch_keeps_the_registered_and_observed_threads_owned() -> io::Result<()> {
        let pid = std::process::id();
        let birth = runtime::birth(pid)?;
        let (session, dir) = crashed((pid, birth), (pid, birth));
        let mut meta = runtime::read_json(&dir.join("session.json"))?;
        meta["provider"]["name"] = json!("claude");
        meta["claude_profile"] = json!({"home":dir});
        meta["codex_resume"] = Value::Null;
        runtime::write_json(&dir.join("session.json"), &meta)?;
        let first = "019dc0a0-6bd5-71e1-9bd7-629de956bfe4";
        let active = "019dc0a0-6bd5-71e1-9bd7-629de956bfe5";
        runtime::write_json(
            &dir.join("observation.json"),
            &json!({"token":session.token,"conversation_id":first}),
        )?;
        runtime::write_json(
            &dir.join("claude-thread-changed.json"),
            &json!({"token":session.token}),
        )?;
        runtime::private_dir(&dir.join(".claude/sessions"))?;
        let path = dir.join(format!(".claude/sessions/{pid}.json"));
        let session = Session::load(dir.clone())?;
        assert!(session.owns_claude_conversation(first));
        for generation in [birth + 1, birth] {
            runtime::write_json(
                &path,
                &json!({"pid":pid,"procStart":generation.to_string(),"kind":"interactive","sessionId":active}),
            )?;
            assert_eq!(
                session.owns_claude_conversation(active),
                generation == birth
            );
        }
        fs::remove_file(path)?;
        runtime::write_json(
            &dir.join("claude-native.json"),
            &json!({"token":session.token,"conversation_id":active}),
        )?;
        assert!(session.owns_claude_conversation(active));
        let (proof, changed) = claude_observation(&dir, &session.token)?;
        assert!(changed);
        assert_eq!(proof["native_registration"], active);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn a_lost_session_can_be_retired_without_an_exit_report() {
        let (session, dir) = crashed(killed(), killed());
        session.confirm_exit().unwrap();
        assert!(session.workspace_unconfirmed());
        let root = crate::test_temp::root().join(runtime::random_id().unwrap());
        runtime::private_dir(&root).unwrap();
        fs::rename(&dir, root.join(format!(".deleting-{}", session.id))).unwrap();
        super::super::removal::recover(&root).unwrap();
        assert!(super::super::removal::completed(&root, &session.id).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_missing_checkout_exit_or_invalid_receipt_still_blocks_deletion() {
        let (session, dir) = crashed(killed(), killed());
        let path = dir.join("session.json");
        let mut meta = runtime::read_json(&path).unwrap();
        meta["checkout"] = json!({"path":dir});
        runtime::write_json(&path, &meta).unwrap();
        assert!(session.confirm_exit().is_err());
        meta["checkout"] = Value::Null;
        runtime::write_json(&path, &meta).unwrap();
        runtime::write_json(&dir.join("exit.json"), &json!({"token":"other","code":0})).unwrap();
        assert!(session.confirm_exit().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_shim_or_worker_keeps_the_conversation() {
        let (session, dir) = crashed(me(), killed());
        assert!(session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
        let (session, dir) = crashed(killed(), me());
        assert!(session.owns_codex_thread("thread-1"));
        assert!(session.confirm_exit().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reused_pid_with_another_start_time_releases_the_conversation() {
        let (pid, birth) = me();
        let (session, dir) = crashed((pid, birth + 1), (pid, birth + 1));
        assert!(!session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_app_server_still_listening_keeps_the_conversation() {
        if !runtime::in_isolated_test().unwrap() {
            return;
        }
        let (session, dir) = crashed(killed(), killed());
        let server = UnixListener::bind(dir.join("b")).unwrap();
        assert!(session.owns_codex_thread("thread-1"));
        assert!(session.confirm_exit().is_err());
        drop(server);
        assert!(!session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unverifiable_socket_keeps_the_session() {
        let (session, dir) = crashed(killed(), killed());
        std::os::unix::fs::symlink("b", dir.join("b")).unwrap();
        assert!(session.confirm_exit().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_app_server_queue_holds_without_waiting_for_accept() {
        let (session, dir) = crashed(killed(), killed());
        let server = UnixListener::bind(dir.join("b")).unwrap();
        rustix::net::listen(&server, 0).unwrap();
        let _queued = UnixStream::connect(dir.join("b")).unwrap();
        let start = Instant::now();
        for _ in 0..4 {
            assert!(session.owns_codex_thread("thread-1"));
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_writer_holds_even_when_its_record_looks_older_than_boot() {
        let (session, dir) = crashed(me(), me());
        let owner = fs::File::options()
            .write(true)
            .open(dir.join("owner.json"))
            .unwrap();
        owner.set_modified(std::time::UNIX_EPOCH).unwrap();
        assert!(session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_changed_boot_id_releases_only_when_the_current_boot_id_is_known() {
        let current = boot_id();
        let (session, dir) = crashed_with(me(), me(), json!({"boot_id":"previous-boot"}));
        assert!(session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
        let (session, dir) = crashed_with(
            me(),
            me(),
            json!({"boot_id":"12345678-abcd-4321-a321-abcde0123456"}),
        );
        assert_eq!(session.owns_codex_thread("thread-1"), current.is_none());
        fs::remove_dir_all(dir).unwrap();
        if let Some(current) = current {
            let (session, dir) = crashed_with(me(), me(), json!({"boot_id":current}));
            assert!(session.owns_codex_thread("thread-1"));
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_dead_wrapper_holds_while_its_process_group_runs() {
        use std::io::Write as _;
        use std::os::unix::process::CommandExt;
        let mut wrapper = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & read line"])
            .stdin(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let identity = (wrapper.id(), runtime::birth(wrapper.id()).unwrap());
        wrapper.stdin.take().unwrap().write_all(b"\n").unwrap();
        wrapper.wait().unwrap();
        let (session, dir) = crashed(killed(), identity);
        let held = session.owns_codex_thread("thread-1");
        // SAFETY: the group is this test's own dummy sleep.
        unsafe { libc::kill(-(identity.0 as i32), libc::SIGKILL) };
        fs::remove_dir_all(dir).unwrap();
        assert!(held, "the real CLI may still write in the wrapper's group");
    }

    #[test]
    fn a_live_app_server_holds_and_a_dead_one_releases() {
        let (session, dir) = crashed_with(
            killed(),
            killed(),
            json!({"app_server_pid":me().0,"app_server_birth":me().1}),
        );
        assert!(session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
        let dead = killed();
        let (session, dir) = crashed_with(
            killed(),
            killed(),
            json!({"app_server_pid":dead.0,"app_server_birth":dead.1}),
        );
        assert!(!session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unknown_worker_identity_holds() {
        let (session, dir) = crashed(killed(), (1, 5));
        assert!(session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
        let (session, dir) = crashed(killed(), (killed().0, 0));
        assert!(session.owns_codex_thread("thread-1"));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod starting_attach_tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn unstarted() -> (Session, PathBuf, String) {
        let id = runtime::random_id().unwrap();
        let dir = crate::test_temp::root().join(&id);
        runtime::private_dir(&dir).unwrap();
        let token = runtime::random_id().unwrap();
        runtime::write_json(
            &dir.join("session.json"),
            &json!({"schema":1, "id":id, "token":token, "created_at":now(), "name":"fixture",
                    "cwd":dir, "provider":{"name":"claude","mode":"managed"}}),
        )
        .unwrap();
        (Session::load(dir.clone()).unwrap(), dir, token)
    }

    #[test]
    fn attach_waits_for_a_starting_shim() {
        let (session, dir, token) = unstarted();
        session.transition(Phase::Starting);
        let shim = {
            let dir = dir.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                let listener = UnixListener::bind(dir.join("p")).unwrap();
                let pid = std::process::id();
                runtime::write_json(
                    &dir.join("owner.json"),
                    &json!({"token":token,"pid":pid,"birth":runtime::birth(pid).unwrap()}),
                )
                .unwrap();
                let (mut peer, _) = listener.accept().unwrap();
                runtime::read_control(&mut peer).unwrap();
                runtime::write_control(
                    &mut peer,
                    &json!({"type":"hello","wire_version":SHIM_VERSION,"token":token}),
                )
                .unwrap();
            })
        };
        assert!(session.dial_started().is_ok());
        shim.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attach_to_a_settled_session_without_a_shim_fails_at_once() {
        let (session, dir, _) = unstarted();
        session.transition(Phase::Running);
        let start = Instant::now();
        assert!(session.dial_started().is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod resume_account_tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// A stopped Codex session in `cwd` whose owner was logged in to ChatGPT account `before`.
    fn stopped_codex(root: &Path, home: &Path, cwd: &Path) -> (Session, String) {
        let id = runtime::random_id().unwrap();
        let token = runtime::random_id().unwrap();
        let dir = root.join(&id);
        runtime::private_dir(&dir).unwrap();
        let env = [("HOME".to_owned(), home.to_str().unwrap().to_owned())];
        let profile = providers::codex_continuity::profile(&env, cwd, &json!({})).unwrap();
        let identity = cwd.metadata().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let owner = json!({"token":token,"pid":child.id(),"birth":runtime::birth(child.id()).unwrap(),
            "worker_pid":child.id(),"worker_birth":runtime::birth(child.id()).unwrap()});
        child.kill().unwrap();
        child.wait().unwrap();
        for (name, value) in [
            (
                "session.json",
                json!({"schema":1,"id":id,"token":token,"created_at":now(),
                "name":"fixture","cwd":cwd,"cwd_identity":[identity.dev(),identity.ino()],
                "provider":{"name":"codex","mode":"managed"}}),
            ),
            (
                "codex-profile.json",
                json!({"token":token,"profile":profile}),
            ),
            ("owner.json", owner),
            ("exit.json", json!({"token":token,"code":null,"signal":15})),
            (
                "observation.json",
                json!({"token":token,
                "conversation_id":"01a273ff-f7c0-7c01-a778-97312eb65d53"}),
            ),
        ] {
            runtime::write_json(&dir.join(name), &value).unwrap();
        }
        (Session::load(dir).unwrap(), id)
    }

    /// Changing ChatGPT account or plan rewrites auth.json; the owner's own stopped
    /// conversation must still resume (beads swarm-nlwn).
    #[test]
    fn codex_resume_accepts_an_account_change() {
        let root = crate::test_temp::root()
            .canonicalize()
            .unwrap()
            .join(runtime::random_id().unwrap());
        let (home, cwd) = (root.join("home"), root.join("work"));
        runtime::private_dir(&home.join(".codex")).unwrap();
        runtime::private_dir(&cwd).unwrap();
        let login = |account: &str| {
            runtime::write_json(
                &home.join(".codex/auth.json"),
                &json!({"auth_mode":"chatgpt","tokens":{"account_id":account}}),
            )
            .unwrap()
        };
        login("before");
        let (session, id) = stopped_codex(&root, &home, &cwd);
        login("after");
        let launch = json!({"agent":"codex","cwd":cwd,"env":[format!("HOME={}", home.display())],
            "options":{"resume_from":id}});
        let error = session.prepare_codex_resume(&launch, &id).err().unwrap();
        assert!(
            !error.to_string().contains("origin or authority"),
            "{error}"
        );
        // Only a ChatGPT subscription login may change: API-key billing must keep its key.
        let api_key = |key: &str| {
            runtime::write_json(
                &home.join(".codex/auth.json"),
                &json!({"auth_mode":"apikey","OPENAI_API_KEY":key}),
            )
            .unwrap()
        };
        let refused = |session: &Session, id: &str| {
            let launch = json!({"agent":"codex","cwd":cwd,"env":[format!("HOME={}", home.display())],
                "options":{"resume_from":id}});
            let error = session.prepare_codex_resume(&launch, id).err().unwrap();
            assert_eq!(
                error.to_string(),
                "Codex native origin or authority changed (account)"
            );
        };
        api_key("another");
        refused(&session, &id);
        api_key("fixture");
        let (keyed, keyed_id) = stopped_codex(&root, &home, &cwd);
        api_key("another");
        refused(&keyed, &keyed_id);
        login("after");
        refused(&keyed, &keyed_id);
        fs::remove_dir_all(root).unwrap();
    }
}
