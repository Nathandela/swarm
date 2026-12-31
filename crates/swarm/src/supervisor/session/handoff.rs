//! Bind a hands-off successor to the source provider's actual transcript and checkout.
use super::{Session, owner_gone};
use crate::{ipc::field, providers, supervisor::runtime};
use serde_json::{Value, json};
use std::{
    env, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

impl Session {
    pub(in crate::supervisor) fn hands_off_source(
        &self,
    ) -> io::Result<(PathBuf, PathBuf, String, Value)> {
        if self.agent == "agy" {
            return self.hands_off_agy_source();
        }
        if self.agent == "opencode" {
            return self.hands_off_opencode_source();
        }
        if !matches!(self.agent.as_str(), "claude" | "codex")
            || !self.owner_interactive
            || self.schedule.is_some()
        {
            return Err(io::Error::other(
                "hands-off source requires an ordinary worker with a verified native transcript",
            ));
        }
        if self.is_live() {
            self.dial()?;
        } else if !self.exit()?["error"].is_null() || !owner_gone(&self.dir, &self.token)? {
            return Err(io::Error::other("hands-off source ownership is unproven"));
        }
        let cwd = self.verify_effective()?.to_owned();
        let meta = runtime::read_json(&self.dir.join("session.json"))?;
        if self.agent == "codex" {
            return self.codex_hands_off(cwd, &meta);
        }
        let profile = &meta["claude_profile"];
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("daemon home is missing"))?
            .canonicalize()?;
        if profile["home"].as_str().map(Path::new) != Some(home.as_path()) {
            return Err(io::Error::other(
                "Claude transcript is outside the daemon's trusted native profile",
            ));
        }
        let selected = self.lineage.get("launch_profile");
        let environment = runtime::launch_env(&Value::Null);
        if meta["token"] != self.token || meta["lineage"].get("launch_profile") != selected {
            return Err(io::Error::other("Claude handoff source changed"));
        }
        if let Some(saved) = selected {
            crate::launch_profiles::verify(&environment, saved)?;
        }
        let current = providers::claude::launch_profile(
            &environment,
            &Value::Null,
            &profile["options"],
            selected,
        )?;
        if !providers::claude::same_resume_profile(profile, &current)
            || selected.is_none() && current["settings"] != profile["settings"]
        {
            return Err(io::Error::other("Claude source profile or account changed"));
        }
        let id = self.claude_conversation()?;
        let authority = self.claude_project_authority(&home, &cwd)?;
        if selected.is_some()
            && providers::claude::settings_authority(&home, &cwd, true)? != authority
        {
            return Err(io::Error::other(
                "Claude launch profile project settings changed",
            ));
        }
        let previous = &meta["claude_resume"];
        let (transcript, identity) = if let Some(recorded) = previous["source_cwd"].as_str() {
            providers::claude::relocation::transcript(&home, Path::new(recorded), &id)?
        } else {
            providers::claude::transcript(&home, &cwd, &id)?
        };
        if previous.is_object() && previous["transcript"] != identity {
            return Err(io::Error::other(
                "original Claude handoff transcript changed",
            ));
        }
        let dir = cwd.metadata()?;
        let mut proof = json!({"conversation":id,"transcript":transcript,"identity":identity,
            "cwd":cwd,"cwd_identity":[dir.dev(),dir.ino()],"home":home,"project_authority":authority});
        if let Some(origin) = previous.get("source_cwd") {
            proof["source_cwd"] = origin.clone();
        }
        Ok((cwd, transcript, id, proof))
    }

    fn codex_hands_off(
        &self,
        cwd: PathBuf,
        meta: &Value,
    ) -> io::Result<(PathBuf, PathBuf, String, Value)> {
        use providers::codex_continuity;
        if meta["token"] != self.token || meta["provider"]["mode"] != "managed" {
            return Err(io::Error::other("unproved Codex thread custody"));
        }
        let thread = self.focused_codex_thread()?;
        let record = runtime::read_json(&self.dir.join("codex-profile.json"))?;
        if record["token"] != self.token || !record["profile"].is_object() {
            return Err(io::Error::other("original Codex profile is unproven"));
        }
        let old = &record["profile"];
        let mut env = runtime::launch_env(&Value::Null);
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::other("daemon home is missing"))?;
        providers::codex::refuse_unqualified_origin(&Value::Null)?;
        if let Some(native) = providers::codex::explicit_home(&Value::Null, &home)? {
            env.push(("CODEX_HOME".into(), native.to_string_lossy().into_owned()));
        }
        let current = codex_continuity::profile(&env, &cwd, &old["options"])?;
        let mut changes = codex_continuity::origin_changes(old, &current, false);
        if codex_continuity::account_refused(old, &current) {
            changes.push("account");
        }
        if !changes.is_empty() {
            return Err(codex_continuity::origin_refusal(&changes));
        }
        let rollout = codex_continuity::retained_rollout(
            Path::new(field(old, "native_home")),
            &cwd,
            &thread,
            &meta["codex_resume"],
        )?;
        codex_continuity::verify_observed_rollout(&self.dir, &self.token, &thread, &rollout)?;
        let transcript = PathBuf::from(field(&rollout, "path"));
        let dir = cwd.metadata()?;
        let proof = json!({"kind":"codex","instance":self.incarnation(),"conversation":thread,"transcript":transcript,"identity":rollout["identity"],
            "cwd":cwd,"cwd_identity":[dir.dev(),dir.ino()],"profile":current});
        Ok((cwd, transcript, thread, proof))
    }
}
