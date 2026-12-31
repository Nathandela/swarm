pub(crate) mod relocation;
pub(crate) mod worker_result;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::io::{self, Read};

pub(crate) const EVENTS: &[&str] = &[
    "SessionStart",
    "Notification",
    "PermissionRequest",
    "PostToolUse",
    "PreToolUse",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "UserPromptSubmit",
];

pub(crate) fn version(output: &str) -> io::Result<&str> {
    let version = output
        .split_whitespace()
        .find_map(|word| {
            let word = word.strip_prefix('v').unwrap_or(word);
            if word.contains('.')
                && word
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
            {
                Some(word)
            } else {
                None
            }
        })
        .ok_or_else(|| io::Error::other("unrecognized Claude Code version"))?;
    let release: Vec<u32> = version
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .map_err(|_| io::Error::other("invalid Claude Code release version"))?;
    let bound = (
        release[0],
        release.get(1).copied().unwrap_or(0),
        release.get(2).copied().unwrap_or(0),
    );
    if !((2, 0, 0)..=(9999, 0, 0)).contains(&bound) {
        return Err(io::Error::other(format!(
            "Claude Code {version} is outside supported versions 2.0.0–9999.0.0"
        )));
    }
    Ok(version)
}

pub(crate) fn argv(label: &str, request: &Value) -> io::Result<Vec<String>> {
    let current = crate::upgrade::launcher()?;
    let current = current
        .to_str()
        .ok_or_else(|| io::Error::other("Swarm path is not representable as UTF-8"))?;
    let hook = format!("'{}' hook", current.replace('\'', "'\\''"));
    let hooks: Map<_, _> = EVENTS
        .iter()
        .map(|event| {
            (
                (*event).to_owned(),
                json!([{"hooks":[{"type":"command","command":format!("{hook} {event}")}]}]),
            )
        })
        .collect();
    let settings = serde_json::to_string(&json!({"hooks": hooks}))?;
    let mut argv = vec!["--settings".to_owned(), settings];
    if !label.is_empty() {
        argv.extend(["--name".into(), label.to_owned()]);
    }
    let options = &request["options"];
    if let Some(model) = options["model"]
        .as_str()
        .filter(|m| !m.is_empty() && !m.starts_with('-'))
    {
        argv.extend(["--model".into(), model.to_owned()]);
    }
    if options["dangerously-skip-permissions"] == "true" {
        argv.push("--dangerously-skip-permissions".into());
    }
    if let Some(id) = request["claude_retained_conversation"].as_str() {
        if !canonical_id(id) || !crate::ipc::field(request, "initial_prompt").is_empty() {
            return Err(io::Error::other("invalid Claude resume binding"));
        }
        argv.extend(["--resume".into(), id.to_owned()]);
        return Ok(argv);
    }
    if let Some(prompt) = request["initial_prompt"].as_str().filter(|p| !p.is_empty()) {
        if prompt.starts_with('-') {
            argv.push("--".into());
        }
        argv.push(prompt.to_owned());
    }
    Ok(argv)
}

/// Keep the launch mode in rollback custody without retaining initial prompts.
pub(crate) fn has_resume_flag(argv: &[String]) -> bool {
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => break,
            "--settings" | "--name" | "--model" => {
                args.next();
            }
            "--resume" | "--continue" | "-r" | "-c" => return true,
            arg if arg.starts_with("--resume=") || arg.starts_with("--continue=") => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_launch_mode_checks_flags_without_treating_values_as_flags() {
        let resume = |args: &[&str]| {
            has_resume_flag(&args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>())
        };
        assert!(resume(&["--settings", "{}", "--resume", "session"]));
        assert!(resume(&["--resume=session"]));
        assert!(resume(&["-c"]));
        assert!(!resume(&["--name", "--resume", "prompt"]));
        assert!(!resume(&["--", "--resume"]));
    }

    #[test]
    fn a_group_writable_settings_directory_names_its_path_mode_and_fix() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "claude-authority-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let settings = root.join(".claude");
        std::fs::create_dir(&settings).unwrap();
        std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o775)).unwrap();
        let error = project_authority(&root, &root).unwrap_err().to_string();
        let path = settings.display();
        assert!(
            error.contains(&format!("{path} is group-writable")),
            "{error}"
        );
        assert!(error.contains("0775"), "{error}");
        assert!(error.contains(&format!("chmod go-w {path}")), "{error}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_explicit_default_profile_cannot_select_another_directory() {
        let root = std::env::temp_dir().join(format!(
            "claude-default-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let home = std::fs::canonicalize(&root).unwrap();
        let config = home.join(".claude");
        crate::supervisor::runtime::private_dir(&config).unwrap();
        let entries = vec![
            ("HOME".to_owned(), home.to_str().unwrap().to_owned()),
            ("ANTHROPIC_API_KEY".to_owned(), "fixture".to_owned()),
        ];
        let check = |dir: &std::path::Path| {
            profile(
                &entries,
                &json!([format!("CLAUDE_CONFIG_DIR={}", dir.display())]),
                &Value::Null,
            )
        };
        assert!(check(&config).is_ok());
        let alternate = home.join("other");
        std::fs::rename(&config, &alternate).unwrap();
        assert!(check(&alternate).is_err());
        std::os::unix::fs::symlink(&alternate, &config).unwrap();
        assert!(check(&config).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resume_accepts_settings_drift_but_not_another_home_or_account() {
        let root = std::env::temp_dir().join(format!(
            "claude-drift-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root.join(".claude")).unwrap();
        let home = std::fs::canonicalize(&root).unwrap();
        let settings = home.join(".claude/settings.json");
        let read = |key: &str| {
            let entries = vec![
                ("HOME".to_owned(), home.to_str().unwrap().to_owned()),
                ("ANTHROPIC_API_KEY".to_owned(), key.to_owned()),
            ];
            profile(&entries, &json!([]), &Value::Null).unwrap()
        };
        crate::supervisor::runtime::write_json(&settings, &json!({"model":"opus"})).unwrap();
        let original = read("fixture");
        crate::supervisor::runtime::write_json(
            &settings,
            &json!({"model":"sonnet","statusLine":{"type":"command","command":"true"}}),
        )
        .unwrap();
        let drifted = read("fixture");
        assert_ne!(original["settings"], drifted["settings"]);
        assert!(same_resume_profile(&original, &drifted));
        assert!(!same_resume_profile(&original, &read("another account")));
        for (key, value) in [("home", json!("/other")), ("home_id", json!([0, 0]))] {
            let mut moved = drifted.clone();
            moved[key] = value;
            assert!(!same_resume_profile(&original, &moved), "{key}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Changing Claude plan or organization rewrites the OAuth account in .claude.json; the
    /// owner's own stopped conversation must still resume (beads swarm-nlwn).
    #[test]
    fn resume_accepts_an_account_or_plan_change() {
        let root = std::env::temp_dir().join(format!(
            "claude-account-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root.join(".claude")).unwrap();
        let home = std::fs::canonicalize(&root).unwrap();
        let read = |account: &str, organization: &str| {
            crate::supervisor::runtime::write_json(
                &home.join(".claude.json"),
                &json!({"oauthAccount":{"accountUuid":account,"organizationUuid":organization}}),
            )
            .unwrap();
            let entries = vec![("HOME".to_owned(), home.to_str().unwrap().to_owned())];
            profile(&entries, &json!([]), &Value::Null).unwrap()
        };
        let original = read("account", "personal");
        assert!(same_resume_profile(&original, &read("account", "team")));
        assert!(same_resume_profile(&original, &read("another", "personal")));
        // Moving from a subscription login to API-key billing is another credential kind.
        let entries = vec![
            ("HOME".to_owned(), home.to_str().unwrap().to_owned()),
            ("ANTHROPIC_API_KEY".to_owned(), "fixture".to_owned()),
        ];
        let keyed = profile(&entries, &json!([]), &Value::Null).unwrap();
        assert!(!same_resume_profile(&original, &keyed));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resume_refuses_credential_routing_changes_in_settings() {
        let root = std::env::temp_dir().join(format!(
            "claude-routing-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root.join(".claude")).unwrap();
        let home = std::fs::canonicalize(&root).unwrap();
        let read = |settings: Value| {
            crate::supervisor::runtime::write_json(&home.join(".claude/settings.json"), &settings)
                .unwrap();
            let entries = vec![
                ("HOME".to_owned(), home.to_str().unwrap().to_owned()),
                ("ANTHROPIC_API_KEY".to_owned(), "fixture".to_owned()),
            ];
            profile(&entries, &json!([]), &Value::Null).unwrap()
        };
        let routed = |url: &str| json!({"env":{"ANTHROPIC_BASE_URL":url}});
        let original = read(json!({"model":"opus","env":{"ANTHROPIC_BASE_URL":"https://a"}}));
        let preferences = read(json!({"model":"sonnet","statusLine":{"type":"command"},
            "env":{"ANTHROPIC_BASE_URL":"https://a","DISABLE_TELEMETRY":"1"}}));
        assert!(same_resume_profile(&original, &preferences));
        for changed in [
            routed("https://b"),
            json!({"model":"opus"}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a","CLAUDE_CODE_USE_BEDROCK":"1"}}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a"},"forceLoginMethod":"console"}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a"},"gcpAuthRefresh":"refresh"}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a"},"otelHeadersHelper":"helper"}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a","NODE_EXTRA_CA_CERTS":"/ca.pem"}}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a","SSL_CERT_FILE":"/ca.pem"}}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a","SSL_CERT_DIR":"/ca"}}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a","HTTPS_PROXY":"http://p"}}),
            json!({"env":{"ANTHROPIC_BASE_URL":"https://a","HTTP_PROXY":"http://p"}}),
        ] {
            assert!(
                !same_resume_profile(&original, &read(changed.clone())),
                "{changed}"
            );
        }

        // Profiles saved by 1.0.11 carry no routing digest.
        let mut legacy = original.clone();
        legacy.as_object_mut().unwrap().remove("routing");
        let same = read(json!({"model":"opus","env":{"ANTHROPIC_BASE_URL":"https://a"}}));
        assert!(same_resume_profile(&legacy, &same));
        assert!(!same_resume_profile(&legacy, &preferences));
        assert!(same_resume_profile(
            &legacy,
            &read(json!({"model":"haiku"}))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    const GATEWAY: &str = "https://gateway.example/v1/connect/claude";

    /// A HOME whose native OAuth login predates the gateway, as on a migrated host.
    fn gateway_home(settings: &Value) -> std::path::PathBuf {
        use crate::supervisor::runtime;
        let root =
            crate::test_temp::root().join(format!("gw-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&root.join(".claude")).unwrap();
        let home = std::fs::canonicalize(&root).unwrap();
        runtime::write_json(
            &home.join(".claude.json"),
            &json!({"oauthAccount":{"accountUuid":"account","organizationUuid":"org"}}),
        )
        .unwrap();
        runtime::write_json(&home.join(".claude/settings.json"), settings).unwrap();
        home
    }

    fn gateway_settings(url: &str, token: &str) -> Value {
        json!({"model":"opus","env":{"DISABLE_AUTOUPDATER":"1",
            "ANTHROPIC_BASE_URL":url,"ANTHROPIC_AUTH_TOKEN":token}})
    }

    #[test]
    fn a_manager_uses_only_its_enrolled_gateway_from_private_settings() {
        use crate::supervisor::runtime::write_json;
        use std::os::unix::fs::PermissionsExt;
        let home = gateway_home(&gateway_settings(GATEWAY, "secret-token"));
        let settings = home.join(".claude/settings.json");
        let enrolled = json!(GATEWAY);
        let account = manager_account(&home, &enrolled).unwrap();
        assert_eq!(account.len(), 64);
        assert_eq!(account, manager_account(&home, &enrolled).unwrap());

        // Without the operator's enrollment, or under another one, the route stays refused.
        for other in [json!(null), json!(""), json!("https://other.example/v1")] {
            let error = manager_account(&home, &other).unwrap_err().to_string();
            assert!(!error.contains("secret-token"), "{error}");
        }
        std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(manager_account(&home, &enrolled).is_err());
        std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(manager_account(&home, &enrolled).is_ok());

        let with = |key: &str, value: Value| {
            let mut settings = gateway_settings(GATEWAY, "secret-token");
            settings["env"][key] = value;
            settings
        };
        let top = |key: &str, value: Value| {
            let mut settings = gateway_settings(GATEWAY, "secret-token");
            settings[key] = value;
            settings
        };
        for refused in [
            json!({"model":"opus"}),
            json!({"env":{"ANTHROPIC_BASE_URL":GATEWAY}}),
            json!({"env":{"ANTHROPIC_AUTH_TOKEN":"secret-token"}}),
            gateway_settings(GATEWAY, ""),
            gateway_settings(GATEWAY, " \t"),
            gateway_settings(GATEWAY, "two words"),
            gateway_settings(GATEWAY, "line\n"),
            gateway_settings("https://other.example/v1", "secret-token"),
            with("ANTHROPIC_API_KEY", json!("key")),
            with("CLAUDE_CODE_OAUTH_TOKEN", json!("token")),
            with("CLAUDE_CODE_USE_BEDROCK", json!("1")),
            with("CLAUDE_CODE_USE_VERTEX", json!("1")),
            with("CLAUDE_CODE_GATEWAY_URL", json!("https://other.example")),
            with("CLAUDE_CONFIG_DIR", json!("/other")),
            with("ANTHROPIC_CUSTOM_HEADERS", json!("Host: other.example")),
            with("HTTPS_PROXY", json!("http://proxy")),
            with("NODE_EXTRA_CA_CERTS", json!("/ca.pem")),
            with("NODE_TLS_REJECT_UNAUTHORIZED", json!("0")),
            top("apiKeyHelper", json!("helper")),
            top("forceLoginMethod", json!("console")),
            top("modelProviders", json!({"other":{}})),
        ] {
            write_json(&settings, &refused).unwrap();
            let error = manager_account(&home, &enrolled).unwrap_err().to_string();
            assert!(!error.contains("secret-token"), "{error}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_changed_gateway_token_or_login_is_another_manager_account() {
        use crate::supervisor::runtime::write_json;
        let home = gateway_home(&json!({"model":"opus"}));
        let settings = home.join(".claude/settings.json");
        let oauth = manager_account(&home, &Value::Null).unwrap();
        let read = |url: &str, token: &str| {
            write_json(&settings, &gateway_settings(url, token)).unwrap();
            manager_account(&home, &json!(url)).unwrap()
        };
        let original = read(GATEWAY, "first");
        assert_ne!(oauth, original);
        assert_ne!(original, read(GATEWAY, "second"));
        assert_ne!(original, read("https://other.example/v1", "first"));
        assert_eq!(original, read(GATEWAY, "first"));

        // Custody checks compare the same enrolled route, and the OAuth scope no longer holds.
        let scope = |account: &str, gateway: Value| {
            let mut scope = json!({"launch":{"agent":"claude","cwd":home},"account_home":home,
                "claude_home":home,"account":account,
                "project_authority":project_authority(&home, &home).unwrap()});
            if !gateway.is_null() {
                scope["claude_gateway"] = gateway;
            }
            scope
        };
        verify_manager_origin(&scope(&original, json!(GATEWAY)), &home).unwrap();
        assert!(verify_manager_origin(&scope(&original, Value::Null), &home).is_err());
        assert!(verify_manager_origin(&scope(&oauth, Value::Null), &home).is_err());
        assert!(verify_manager_origin(&scope(&oauth, json!(GATEWAY)), &home).is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_settings_swap_never_yields_another_routes_account() {
        use crate::supervisor::runtime::write_json;
        use std::sync::atomic::{AtomicBool, Ordering};
        let home = gateway_home(&gateway_settings(GATEWAY, "enrolled"));
        let enrolled = json!(GATEWAY);
        let account = manager_account(&home, &enrolled).unwrap();
        let done = AtomicBool::new(false);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let settings = home.join(".claude/settings.json");
                while !done.load(Ordering::Relaxed) {
                    write_json(
                        &settings,
                        &gateway_settings("https://other.example", "other"),
                    )
                    .unwrap();
                    write_json(&settings, &gateway_settings(GATEWAY, "enrolled")).unwrap();
                }
            });
            let wrong = (0..4000)
                .filter_map(|_| manager_account(&home, &enrolled).ok())
                .filter(|found| *found != account)
                .count();
            done.store(true, Ordering::Relaxed);
            assert_eq!(wrong, 0, "validated one settings file and hashed another");
        });
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_gateway_manager_refuses_project_trust_stores() {
        use crate::supervisor::runtime::write_json;
        let home = gateway_home(&gateway_settings(GATEWAY, "secret-token"));
        let cwd = home.join("work");
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        let scope = |gateway: Value| {
            json!({"launch":{"agent":"claude","cwd":cwd},"account_home":home,"claude_home":home,
                "account":manager_account(&home, &gateway).unwrap(),"claude_gateway":gateway,
                "project_authority":project_authority(&home, &cwd).unwrap()})
        };
        for file in ["settings.json", "settings.local.json"] {
            let path = cwd.join(".claude").join(file);
            for key in [
                "NODE_EXTRA_CA_CERTS",
                "SSL_CERT_FILE",
                "SSL_CERT_DIR",
                "NODE_TLS_REJECT_UNAUTHORIZED",
            ] {
                write_json(&path, &json!({"env":{key:"0"}})).unwrap();
                // Other sessions keep the existing rule.
                let scope = scope(json!(GATEWAY));
                assert!(verify_manager_origin(&scope, &cwd).is_err(), "{file} {key}");
            }
            write_json(&path, &json!({"env":{"EDITOR":"vi"}})).unwrap();
            verify_manager_origin(&scope(json!(GATEWAY)), &cwd).unwrap();
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_gateway_is_one_plain_https_endpoint() {
        for url in [
            GATEWAY,
            "https://gateway.example",
            "https://gateway.example:8443/v1",
        ] {
            assert!(gateway_url(url), "{url}");
        }
        for url in [
            "",
            "https://",
            "https:///v1",
            "http://gateway.example",
            "http://127.0.0.1:3",
            "HTTPS://gateway.example",
            "https://user@gateway.example/v1",
            "https://user:pass@gateway.example",
            "https://gateway.example/v1?key=1",
            "https://gateway.example/#x",
            "https://gateway.example/a b",
            "https://gateway.example\\@other.example",
            "https://gateway.example/\n",
            "https://gateway.example:",
            "https://gateway.example:bad",
            "https://gateway.example:0",
            "https://gateway.example:65536",
            "https://gateway.example:443:443",
            "https://gateway..example",
            "https://%67ateway.example",
        ] {
            assert!(!gateway_url(url), "{url:?}");
        }
    }

    #[test]
    fn floor_version_and_option_arguments() {
        assert!(version("1.9.9 (Claude Code)").is_err());
        assert!(version("3.0.0-preview (Claude Code)").is_err());
        assert!(version("garbage").is_err());
        assert_eq!(version("v2.0.0 (Claude Code)").unwrap(), "2.0.0");
        let args = argv(
            "test name",
            &json!({
                "options": {"model":"--remote-control"},
                "initial_prompt":"--not-an-option\n東京",
            }),
        )
        .unwrap();
        assert_eq!(
            &args[2..],
            ["--name", "test name", "--", "--not-an-option\n東京"]
        );
        let settings: Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(settings["hooks"].as_object().unwrap().len(), EVENTS.len());
        assert!(
            settings["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with(" hook PermissionRequest")
        );
    }
}

#[derive(Default)]
pub(crate) struct Observation {
    parent_active: bool,
    idle_known: bool,
    interaction: &'static str,
    children: std::collections::BTreeSet<String>,
    failure: Option<String>,
}

impl Observation {
    pub(crate) fn apply(&mut self, event: &str, payload: &Value) {
        let child = crate::ipc::field(payload, "agent_id");
        match event {
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => {
                // Background tools can run after the parent's Stop.
                if event == "UserPromptSubmit" || !self.children.contains(child) {
                    self.parent_active = true;
                    self.failure = None;
                }
                self.interaction = "none";
            }
            "SubagentStart" if !child.is_empty() && self.children.len() < 256 => {
                self.children.insert(child.to_owned());
            }
            "SubagentStop" if !child.is_empty() => {
                self.children.remove(child);
            }
            "Stop" | "StopFailure" => {
                self.parent_active = false;
                self.idle_known = true;
                self.interaction = "none";
                // A provider error such as rate_limit ends the turn without a Stop.
                let error = crate::ipc::field(payload, "error");
                self.failure = (event == "StopFailure" && !error.is_empty() && error.len() <= 64)
                    .then(|| error.to_owned());
            }
            "PermissionRequest" | "Notification" => {
                let subtype = crate::ipc::field(payload, "notification_type");
                let interaction = match subtype {
                    _ if event == "PermissionRequest" => "permission",
                    "permission" | "permission_prompt" => "permission",
                    "idle" | "idle_prompt" => "none",
                    "prompt" => "prompt",
                    _ => return,
                };
                if !self.children.contains(child) {
                    self.parent_active = false;
                }
                self.idle_known = true;
                self.interaction = interaction;
            }
            _ => {}
        }
    }

    pub(crate) fn status(&self) -> Value {
        let turn = if self.parent_active || !self.children.is_empty() {
            "active"
        } else if self.idle_known {
            "idle"
        } else {
            "unknown"
        };
        let interaction = if self.interaction.is_empty() {
            "none"
        } else {
            self.interaction
        };
        let mut status = json!({"Process": "running", "Turn": turn, "Interaction": interaction});
        if matches!(interaction, "permission" | "prompt") && turn == "active" {
            status["Attention"] = json!(true);
        }
        if let Some(failure) = &self.failure {
            status["Failure"] = json!(failure);
        }
        status
    }
}

pub(crate) fn conversation_id(payload: &Value) -> Option<&str> {
    payload["session_id"].as_str().filter(|id| canonical_id(id))
}

pub(crate) fn canonical_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            }
        })
}

#[cfg(test)]
mod observation_tests {
    use super::*;

    // Idle Claude 2.1.340 manager screen at the dispatcher's 32x120 size. It shows
    // a dim placeholder suggestion and a footer without "? for shortcuts".
    #[test]
    fn idle_claude_2_1_340_composer_is_empty() {
        let mut parser = vt100::Parser::new(32.try_into().unwrap(), 120.try_into().unwrap(), 0);
        parser.process(include_bytes!(
            "../../tests/fixtures/claude-2.1.340-idle.raw"
        ));
        let screen = parser.screen();
        assert!(empty_composer(screen));
    }

    // A configured status line moves Claude 2.1.340 to the alternate screen with two
    // footer lines below the composer.
    #[test]
    fn idle_claude_composer_with_a_status_line_is_empty() {
        let mut parser = vt100::Parser::new(32.try_into().unwrap(), 120.try_into().unwrap(), 0);
        parser.process(include_bytes!(
            "../../tests/fixtures/claude-2.1.340-alt-status-line.raw"
        ));
        assert!(parser.screen().alternate_screen());
        assert!(empty_composer(parser.screen()));
        parser.process(b"\x1b[0mhello\x1b[29;3H");
        assert!(!empty_composer(parser.screen()));
    }

    #[test]
    fn typed_claude_draft_is_not_an_empty_composer() {
        let mut parser = vt100::Parser::new(32.try_into().unwrap(), 120.try_into().unwrap(), 0);
        parser.process(include_bytes!(
            "../../tests/fixtures/claude-2.1.340-idle.raw"
        ));
        // Owner text over the placeholder, cursor parked back at the prompt column.
        parser.process(b"\x1b[7;3H\x1b[0mhello\x1b[7;3H");
        assert!(!empty_composer(parser.screen()));
    }

    #[test]
    fn child_permission_does_not_finish_a_working_parent() {
        for event in ["PermissionRequest", "Notification"] {
            let mut observation = Observation::default();
            let child = json!({"agent_id":"child","notification_type":"permission_prompt"});
            observation.apply("UserPromptSubmit", &json!({}));
            observation.apply("SubagentStart", &child);
            observation.apply(event, &child);
            assert_eq!(observation.status()["Attention"], true);
            observation.apply("PostToolUse", &child);
            observation.apply("SubagentStop", &child);
            assert_eq!(observation.status()["Turn"], "active");
            assert_eq!(observation.status()["Interaction"], "none");
        }
    }

    #[test]
    fn background_tools_do_not_restart_a_finished_parent_turn() {
        let mut observation = Observation::default();
        let child = json!({"agent_id":"child"});
        observation.apply("UserPromptSubmit", &json!({}));
        observation.apply("SubagentStart", &child);
        observation.apply("Stop", &json!({}));
        observation.apply("PreToolUse", &child);
        observation.apply("PostToolUse", &child);
        assert_eq!(observation.status()["Turn"], "active");
        observation.apply("SubagentStop", &child);
        assert_eq!(observation.status()["Turn"], "idle");
    }

    #[test]
    fn late_child_exit_does_not_finish_a_new_parent_turn() {
        let mut observation = Observation::default();
        let child = json!({"agent_id":"child","turn":"idle"});
        observation.apply("SubagentStart", &child);
        observation.apply("PermissionRequest", &json!({}));
        assert_eq!(observation.status()["Attention"], true);
        observation.apply("Notification", &json!({"notification_type":"auth_success"}));
        assert_eq!(observation.status()["Interaction"], "permission");
        observation.apply("UserPromptSubmit", &json!({}));
        observation.apply("SubagentStop", &child);
        assert_eq!(observation.status()["Turn"], "active");
        observation.apply("Stop", &json!({}));
        assert_eq!(observation.status()["Turn"], "idle");
        assert!(conversation_id(&json!({"session_id":"not-a-real-id"})).is_none());
    }

    #[test]
    fn rate_limited_turn_ends_with_its_failure_until_the_next_prompt() {
        // Claude Code 2.1.329 through 2.1.340 end a rate-limited turn with StopFailure, not Stop.
        assert!(EVENTS.contains(&"StopFailure"));
        let mut observation = Observation::default();
        observation.apply("UserPromptSubmit", &json!({}));
        observation.apply("StopFailure", &json!({"error":"rate_limit"}));
        assert_eq!(observation.status()["Turn"], "idle");
        assert_eq!(observation.status()["Failure"], "rate_limit");
        observation.apply("UserPromptSubmit", &json!({}));
        assert_eq!(observation.status()["Turn"], "active");
        assert!(observation.status().get("Failure").is_none());
    }
}

pub(crate) fn scheduled(version: &str) -> bool {
    super::at_least(version, (2, 1, 329))
}

pub(crate) fn new_conversation() -> io::Result<String> {
    let mut bytes = [0; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub(crate) fn scheduled_text(text: &str) -> bool {
    !text.is_empty() && !text.chars().any(|c| c.is_control() && c != '\n')
}

pub(crate) fn text_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(crate) fn scheduled_paste(prompt: &str) -> Option<&str> {
    // Interactive 2.1.329 wraps a bracketed multiline paste in an identified native block.
    let (id, body) = prompt
        .strip_prefix("\n\n<pasted_content id=\"")?
        .split_once("\">\n")?;
    if id.len() != 4
        || !id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return None;
    }
    body.strip_suffix(&format!("\n</pasted_content id=\"{id}\">\n"))
}

// Claude 2.1.347 draws this optional panel *above* the still visible composer.
// Match the complete, bottom-anchored layout. A mention in chat, another question,
// a different selection or a real draft must never trigger a key.
pub(crate) fn environment_offer(screen: &vt100::Screen) -> bool {
    let (rows, cols) = screen.size();
    let cols = cols.get();
    if !screen.bracketed_paste() || rows.get() < 12 {
        return false;
    }
    let start = rows.get().saturating_sub(18);
    let lines: Vec<_> = screen
        .rows(0, cols)
        .skip(usize::from(start))
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .collect();
    let Some(panel) = lines.last_chunk::<10>() else {
        return false;
    };
    let text = |i: usize| panel[i].1.trim();
    let row = start + panel[7].0 as u16;
    text(0) == "Teach auto mode about your environment?"
        && text(1) == "Auto mode works better when it knows your environment. Takes about a minute."
        && text(2) == "❯ 1. Yes"
        && text(3) == "2. Not now"
        && text(4) == "3. Don't show again"
        && text(5) == "enter to confirm · esc to cancel"
        && text(6).starts_with("────────")
        && text(6).ends_with('─')
        && text(7).starts_with('❯')
        && (2..cols).all(|col| {
            screen
                .cell(row, col)
                .is_none_or(|cell| !cell.has_contents() || cell.dim())
        })
        && text(8).chars().all(|c| c == '─')
        && text(9).starts_with("⏵⏵ auto mode on")
}

pub(crate) fn empty_composer(screen: &vt100::Screen) -> bool {
    composer(screen, "", "")
}

pub(crate) fn rendered_paste(screen: &vt100::Screen, text: &str) -> bool {
    let newlines = text.bytes().filter(|&byte| byte == b'\n').count();
    composer(
        screen,
        &format!("[Pasted text #1 +{newlines} lines]"),
        "paste again to expand",
    )
}

fn composer(screen: &vt100::Screen, draft: &str, footer: &str) -> bool {
    if !screen.bracketed_paste() {
        return false;
    }
    let cols = screen.size().1.get();
    let (row, col) = screen.cursor_position();
    if usize::from(col) != draft.len() + 2 || row < 1 || environment_offer(screen) {
        return false;
    }
    // Claude shows an idle placeholder suggestion in dim text; typed text is never dim.
    let placeholder = draft.is_empty()
        && (2..cols).all(|col| {
            screen
                .cell(row, col)
                .is_none_or(|cell| !cell.has_contents() || cell.dim())
        });
    let mut lines = screen.rows(0, cols).skip(usize::from(row - 1));
    let separator =
        |s: String| s.chars().count() == usize::from(cols) && s.chars().all(|c| c == '─');
    // The upper divider may include Claude's session name on the right.
    lines.next().is_some_and(|line| {
        line.ends_with('─') && line.chars().take_while(|c| *c == '─').count() >= 8
    }) && lines.next().is_some_and(|line| {
        line.strip_prefix('❯')
            .is_some_and(|body| placeholder || body.trim() == draft)
    }) && lines.next().is_some_and(separator)
        && {
            // Status lines and mode hints below the composer vary with settings and versions,
            // but a selection menu or a panel there means the composer is not what has focus.
            let below: Vec<String> = lines.collect();
            below
                .iter()
                .all(|line| !line.trim().starts_with(['❯', '›', '╭', '│', '╰']))
                && (footer.is_empty()
                    || below
                        .iter()
                        .any(|line| line.trim_start().starts_with(footer)))
        }
}

pub(crate) fn startup_attention(screen: &vt100::Screen) -> bool {
    let grid = screen.contents();
    [
        ("Yes, I trust this folder", "No, exit"),
        (
            "Do you want to use this API key?",
            "Detected a custom API key",
        ),
        ("Make auto mode your default permission mode?", "No, keep"),
    ]
    .iter()
    .any(|(heading, choice)| grid.contains(heading) && grid.contains(choice))
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    #[test]
    fn environment_offer_is_not_a_composer_or_a_general_dialog_dismissal() {
        let panel = "\x1b[?2004h\x1b[2;1HTeach auto mode about your environment?\r\n\r\nAuto mode works better when it knows your environment. Takes about a minute.\r\n\r\n❯ 1. Yes\r\n  2. Not now\r\n  3. Don't show again\r\n\r\nenter to confirm · esc to cancel";
        for (body, draft, matches) in [
            (panel.to_string(), "", true),
            (panel.to_string(), "\x1b[2msuggestion\x1b[0m", true),
            (panel.to_string(), "typed", false),
            (panel.replace("1. Yes", "1. Allow"), "", false),
            (panel.replace("❯ 1. Yes", "  1. Yes"), "", false),
            (
                panel.replace(
                    "Teach auto mode about your environment?",
                    "Permission required",
                ),
                "",
                false,
            ),
            (panel.replace("esc to cancel", "esc to exit"), "", false),
            (format!("{panel}\r\nunrelated response"), "", false),
        ] {
            let mut parser = vt100::Parser::new(16.try_into().unwrap(), 100.try_into().unwrap(), 0);
            let rule = "─".repeat(100);
            parser.process(format!("{body}\x1b[12;1H{rule}\r\n❯ {draft}\r\n{rule}\r\n  ⏵⏵ auto mode on (shift+tab to cycle)\x1b[13;3H").as_bytes());
            assert_eq!(
                environment_offer(parser.screen()),
                matches,
                "{body} {draft}"
            );
            if matches {
                assert!(!empty_composer(parser.screen()));
            }
        }
    }

    #[test]
    fn scheduled_composer_refuses_modal_or_owner_draft() {
        let mut parser = vt100::Parser::new(8.try_into().unwrap(), 20.try_into().unwrap(), 0);
        parser.process("\x1b[?1049h\x1b[?2004h\x1b[5;1H───────────── Test ─\x1b[6;1H❯  \x1b[7;1H────────────────────\x1b[6;3H".as_bytes());
        assert!(empty_composer(parser.screen()));
        parser.process(b"typed\x1b[6;3H");
        assert!(!empty_composer(parser.screen()));
        parser.process("\x1b[2J\x1b[6;1H❯ No, exit\x1b[6;3H".as_bytes());
        assert!(!empty_composer(parser.screen()));
        assert!(!scheduled_text("bad\x1b[201~"));
        assert!(scheduled_text("exact\nline"));
        assert_eq!(
            scheduled_paste(
                "\n\n<pasted_content id=\"abcd\">\nexact\nline\n</pasted_content id=\"abcd\">\n"
            ),
            Some("exact\nline")
        );
        assert_eq!(
            scheduled_paste(
                "\n\n<pasted_content id=\"abcd\">\nexact\nline\n</pasted_content id=\"acbd\">\n"
            ),
            None
        );
        assert!(canonical_id(&new_conversation().unwrap()));
    }

    #[test]
    fn idle_composer_refuses_a_menu_or_panel_below() {
        let idle = "\x1b[?1049h\x1b[?2004h\x1b[5;1H───────────── Test ─\x1b[6;1H❯  \x1b[7;1H────────────────────";
        for (below, empty) in [
            ("  ? for shortcuts", true),
            ("  ⏵⏵ auto mode on", true),
            ("❯ 1. Yes", false),
            ("  › 2. No", false),
            ("╭──────────────────╮", false),
            ("│ Select model     │", false),
            ("╰──────────────────╯", false),
        ] {
            let mut parser = vt100::Parser::new(10.try_into().unwrap(), 20.try_into().unwrap(), 0);
            parser.process(format!("{idle}\x1b[9;1H{below}\x1b[6;3H").as_bytes());
            assert_eq!(empty_composer(parser.screen()), empty, "{below}");
        }
    }

    #[test]
    fn rendered_paste_on_the_main_screen_requires_the_exact_paste() {
        let draft = "[Pasted text #1 +2 lines]";
        let screen = |below: &str| {
            let mut parser = vt100::Parser::new(10.try_into().unwrap(), 40.try_into().unwrap(), 0);
            parser.process(
                format!(
                    "\x1b[?2004h\x1b[5;1H{}\x1b[6;1H❯ {draft}\x1b[7;1H{}\x1b[8;1H{below}\x1b[6;{}H",
                    "─".repeat(40),
                    "─".repeat(40),
                    draft.len() + 3
                )
                .as_bytes(),
            );
            parser
        };
        let footer = "  paste again to expand";
        assert!(!screen(footer).screen().alternate_screen());
        assert!(rendered_paste(screen(footer).screen(), "a\nb\nc"));
        assert!(!rendered_paste(screen(footer).screen(), "a\nb"));
        assert!(!rendered_paste(
            screen("  ? for shortcuts").screen(),
            "a\nb\nc"
        ));
        assert!(!rendered_paste(
            screen(&format!("{footer}\x1b[9;1H❯ 1. Yes")).screen(),
            "a\nb\nc"
        ));
    }
}

/// Retain proof of the native account and launch-path origin, never its credential bytes.
pub(crate) fn profile(
    env: &[(String, String)],
    supplied: &Value,
    options: &Value,
) -> io::Result<Value> {
    launch_profile(env, supplied, options, None)
}

/// For a named launch the selected bearer credential is the authority. A
/// separate login in the same home must neither grant nor prevent recovery.
pub(crate) fn launch_profile(
    env: &[(String, String)],
    supplied: &Value,
    options: &Value,
    selected: Option<&Value>,
) -> io::Result<Value> {
    Ok(profile_settings(env, supplied, options, selected)?.0)
}

/// The profile with the user settings it was computed from and that file's mode, so a caller
/// can check them without opening the file again.
fn profile_settings(
    env: &[(String, String)],
    supplied: &Value,
    options: &Value,
    selected: Option<&Value>,
) -> io::Result<(Value, Value, u32)> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    let env_value = |name: &str| {
        env.iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_default()
    };
    let default_config = Path::new(env_value("HOME")).join(".claude");
    let unsupported = |key: &str, value: &std::ffi::OsStr| {
        if value.is_empty() {
            return false;
        }
        if key == "CLAUDE_CONFIG_DIR" {
            // Supplying the private default explicitly keeps the same native profile.
            return !default_config.is_absolute()
                || Path::new(value) != default_config
                || !std::fs::symlink_metadata(&default_config).is_ok_and(|meta| meta.is_dir());
        }
        matches!(
            key,
            "ANTHROPIC_CONFIG_DIR"
                | "ANTHROPIC_AUTH_TOKEN"
                | "ANTHROPIC_BASE_URL"
                | "CLAUDE_SECURESTORAGE_CONFIG_DIR"
        ) || key.starts_with("CLAUDE_CODE_USE_")
            || key.starts_with("CLAUDE_CODE_GATEWAY_")
    };
    let unproven = if supplied.is_null() {
        std::env::vars_os()
            .any(|(key, value)| key.to_str().is_some_and(|key| unsupported(key, &value)))
    } else {
        supplied
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter_map(|entry| entry.split_once('='))
            .any(|(key, value)| unsupported(key, value.as_ref()))
    };
    if unproven {
        return Err(io::Error::other(
            "unqualified Claude profile or authority override",
        ));
    }
    let original = Path::new(env_value("HOME"));
    if !original.is_absolute() {
        return Err(io::Error::other("Claude HOME is missing"));
    }
    let home = original.canonicalize()?;
    let info = home.metadata()?;
    let (settings, mode) = read_config_file(&home.join(".claude/settings.json"), false)?;
    if dynamic_settings(&settings)
        || [
            "apiKeyHelper",
            "primaryApiKey",
            "awsAuthRefresh",
            "awsCredentialExport",
        ]
        .into_iter()
        .any(|key| !settings[key].is_null() && settings[key] != "")
    {
        return Err(io::Error::other(
            "unqualified dynamic Claude credential helper",
        ));
    }
    let routing = settings_routing(&settings);
    let origin = if let Some(binding) = selected {
        if routing != DEFAULT_ROUTING || !settings["env"]["NODE_TLS_REJECT_UNAUTHORIZED"].is_null()
        {
            return Err(io::Error::other(
                "Claude user settings conflict with the selected launch profile",
            ));
        }
        json!({"kind":"launch-profile","fingerprint":binding["sha256"]})
    } else {
        native_origin(&home, &settings, env_value("ANTHROPIC_API_KEY"))?
    };
    let profile = json!({
        "home":home,"home_id":[info.dev(),info.ino()],"path":env_value("PATH"),
        "origin":origin,"settings":text_hash(&settings.to_string()),
        "routing":routing,
        "options":options.as_object().cloned().unwrap_or_default(),
    });
    Ok((profile, settings, mode))
}

fn native_origin(home: &std::path::Path, settings: &Value, key: &str) -> io::Result<Value> {
    let account_file = read_private_optional(&home.join(".claude.json"))?;
    let account = &account_file["oauthAccount"];
    let account_id = account["accountUuid"].as_str().filter(|id| !id.is_empty());
    let organization = account["organizationUuid"].as_str().unwrap_or_default();
    let config_key = settings["env"]["ANTHROPIC_API_KEY"]
        .as_str()
        .or_else(|| settings["env"]["ANTHROPIC_AUTH_TOKEN"].as_str())
        .filter(|key| !key.is_empty());
    let origin = if !key.is_empty() {
        json!({"kind":"api-key","fingerprint":text_hash(key)})
    } else if let Some(key) = config_key {
        json!({"kind":"settings-key","fingerprint":text_hash(key)})
    } else if let Some(account_id) = account_id {
        json!({"kind":"oauth","fingerprint":text_hash(&json!([account_id,organization]).to_string())})
    } else {
        return Err(io::Error::other("Claude native account is not proved"));
    };
    Ok(origin)
}

/// Resume keeps the native home. Claude and its user rewrite settings.json, so a settings change
/// is accepted drift (ADR-032 D1). An OAuth login that changed plan, account or organization is the
/// owner's own and accepted; an API key must stay the same. Credential helpers are refused by
/// profile() and credential routing must match (D5). A profile saved by 1.0.11 has no routing digest, so its routing is
/// proved only by unchanged settings or a current default routing.
pub(crate) fn same_resume_profile(old: &Value, current: &Value) -> bool {
    let routing = match old.get("routing") {
        Some(routing) => routing == &current["routing"],
        None => old["settings"] == current["settings"] || current["routing"] == DEFAULT_ROUTING,
    };
    routing
        && same_account(old, current)
        && ["home", "home_id"]
            .iter()
            .all(|key| old[*key] == current[*key])
}

/// An OAuth login that changed plan, account or organization is the owner's own; an API key must
/// stay the same.
pub(crate) fn same_account(old: &Value, current: &Value) -> bool {
    old["origin"] == current["origin"]
        || old["origin"]["kind"] == "oauth" && current["origin"]["kind"] == "oauth"
}

/// Pinned ordinary Go records retain a launch key, but carry no historical OAuth identity.
pub(crate) fn go_api_profile(
    env: &[(String, String)],
    supplied: &Value,
    options: &Value,
) -> io::Result<Value> {
    let profile = profile(env, supplied, options)?;
    let home = std::path::Path::new(crate::ipc::field(&profile, "home"));
    let config = read_private_optional(&home.join(".claude.json"))?;
    let settings = read_private_optional(&home.join(".claude/settings.json"))?;
    let mut keys = env.iter().filter(|(name, _)| name == "ANTHROPIC_API_KEY");
    let approved = keys.next().is_some_and(|(_, key)| {
        let suffix = key.get(key.len().saturating_sub(20)..).unwrap_or_default();
        !key.is_empty()
            && !suffix.is_empty()
            && config["customApiKeyResponses"]["approved"]
                .as_array()
                .is_some_and(|values| values.iter().any(|item| item == key || item == suffix))
            && !config["customApiKeyResponses"]["rejected"]
                .as_array()
                .is_some_and(|values| values.iter().any(|item| item == key || item == suffix))
    });
    if !approved
        || keys.next().is_some()
        || profile["origin"]["kind"] != "api-key"
        || !config["oauthAccount"].is_null()
        || !settings["forceLoginMethod"].is_null()
        || !settings["forceLoginOrgUUID"].is_null()
        || !settings["modelProviders"].is_null()
        || !settings["env"].is_null()
            && settings["env"].as_object().is_none_or(|variables| {
                variables.iter().any(|(name, value)| match name.as_str() {
                    "ANTHROPIC_BASE_URL" => value
                        .as_str()
                        .and_then(|url| url.strip_prefix("http://127.0.0.1:"))
                        .and_then(|port| port.parse::<u16>().ok())
                        .is_none_or(|port| port == 0),
                    "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" | "DISABLE_AUTOUPDATER" => {
                        value != "1"
                    }
                    "CLAUDE_CODE_MAX_RETRIES" => value != "0",
                    "CLAUDE_CODE_TMPDIR" => !value
                        .as_str()
                        .is_some_and(|dir| std::path::Path::new(dir).is_absolute()),
                    _ => true,
                })
            })
    {
        return Err(io::Error::other(
            "Go Claude requires the saved approved API-key authority",
        ));
    }
    Ok(profile)
}

/// An enrolled gateway is one HTTPS endpoint without userinfo, query or fragment.
pub(crate) fn gateway_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = authority
        .split_once(':')
        .map_or((authority, None), |(host, port)| (host, Some(port)));
    host.split('.').all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }) && port.is_none_or(|port| {
        port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|n| n > 0)
    }) && path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._~/".contains(&b))
}

/// The one route an enrolled gateway manager may use: its URL and a bearer token, both from the
/// owner's private settings, with no other credential, endpoint, proxy or trust store beside them.
fn verify_gateway(settings: &Value, mode: u32, gateway: &str) -> io::Result<()> {
    let env = &settings["env"];
    let token = env["ANTHROPIC_AUTH_TOKEN"].as_str().unwrap_or_default();
    let route = json!({"env":{"ANTHROPIC_AUTH_TOKEN":token,"ANTHROPIC_BASE_URL":gateway}});
    if !gateway_url(gateway)
        || token.is_empty()
        || !token.bytes().all(|b| b.is_ascii_graphic())
        || settings_routing(settings) != settings_routing(&route)
        || !env["NODE_TLS_REJECT_UNAUTHORIZED"].is_null()
    {
        return Err(io::Error::other(
            "Claude manager gateway requires exactly its enrolled ANTHROPIC_BASE_URL and an ANTHROPIC_AUTH_TOKEN in ~/.claude/settings.json",
        ));
    }
    if mode & 0o077 != 0 {
        return Err(io::Error::other(
            "~/.claude/settings.json holds the gateway token and must be private (chmod 600)",
        ));
    }
    Ok(())
}

/// Claude managers grant effects under one native OAuth profile, or under the gateway their
/// operator enrolled. The account hash covers the login or the route and token fingerprint.
pub(crate) fn manager_account(home: &std::path::Path, gateway: &Value) -> io::Result<String> {
    let (current, settings, mode) = profile_settings(
        &[("HOME".into(), home.to_string_lossy().into_owned())],
        &Value::Null,
        &Value::Null,
        None,
    )?;
    let override_name = |key: &str| {
        matches!(
            key,
            "ANTHROPIC_API_KEY"
                | "ANTHROPIC_AUTH_TOKEN"
                | "ANTHROPIC_BASE_URL"
                | "CLAUDE_CONFIG_DIR"
                | "CLAUDE_SECURESTORAGE_CONFIG_DIR"
                | "CLAUDE_CODE_OAUTH_TOKEN"
        ) || key.starts_with("CLAUDE_CODE_USE_")
            || key.starts_with("CLAUDE_CODE_GATEWAY_")
    };
    if std::env::vars_os()
        .any(|(key, value)| !value.is_empty() && key.to_str().is_some_and(override_name))
    {
        return Err(io::Error::other(
            "Claude manager refuses credential or endpoint overrides in its environment",
        ));
    }
    if !gateway.is_null() {
        verify_gateway(&settings, mode, gateway.as_str().unwrap_or_default())?;
    } else if current["origin"]["kind"] != "oauth"
        || settings["env"].as_object().is_some_and(|env| {
            env.iter().any(|(key, value)| {
                override_name(key) && value.as_str().is_some_and(|value| !value.is_empty())
            })
        })
    {
        return Err(io::Error::other(
            "Claude manager requires qualified native OAuth account custody",
        ));
    }
    Ok(text_hash(&current.to_string()))
}

pub(crate) fn verify_manager_origin(scope: &Value, cwd: &std::path::Path) -> io::Result<()> {
    use crate::ipc::field;
    let home = std::path::Path::new(field(scope, "account_home"));
    if scope["launch"]["agent"] != "claude"
        || scope["claude_home"] != serde_json::json!(home)
        || scope["launch"]["cwd"] != serde_json::json!(cwd)
        || scope["account"] != manager_account(home, &scope["claude_gateway"])?
    {
        return Err(io::Error::other(
            "Claude manager origin or account custody changed",
        ));
    }
    if !scope["project_authority"].is_string()
        || manager_project_authority(home, cwd, &scope["claude_gateway"])?
            != scope["project_authority"]
    {
        return Err(io::Error::other(
            "Claude project settings or ancestor identity changed",
        ));
    }
    Ok(())
}

fn read_private_optional(path: &std::path::Path) -> io::Result<Value> {
    read_owned_config(path, false)
}

fn read_owned_config(path: &std::path::Path, allow_system: bool) -> io::Result<Value> {
    Ok(read_config_file(path, allow_system)?.0)
}

/// The parsed config and the mode of the file it was read from; null and 0 when absent.
fn read_config_file(path: &std::path::Path, allow_system: bool) -> io::Result<(Value, u32)> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Value::Null, 0)),
        Err(err) => return Err(err),
    };
    let info = file.metadata()?;
    let final_info = path.symlink_metadata()?;
    if path.canonicalize()? != path
        || (info.dev(), info.ino()) != (final_info.dev(), final_info.ino())
    {
        return Err(io::Error::other(
            "Claude config path changed or uses an alias",
        ));
    }
    // SAFETY: geteuid does not modify process state.
    if !info.is_file()
        || (info.uid() != unsafe { libc::geteuid() } && !(allow_system && info.uid() == 0))
        || info.nlink() != 1
        || info.mode() & 0o022 != 0
    {
        return Err(io::Error::other("unsafe Claude native config ownership"));
    }
    let mut data = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut data)?;
    if data.len() > 1024 * 1024 {
        return Err(io::Error::other(
            "Claude native config exceeds inspection limit",
        ));
    }
    let value: Value = serde_json::from_slice(&data)?;
    if !value.is_object() {
        return Err(io::Error::other("invalid Claude native config"));
    }
    Ok((value, info.mode()))
}

pub(crate) fn release(value: &str) -> Option<(u32, u32, u32)> {
    let parts: Vec<u32> = value
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    Some((
        *parts.first()?,
        *parts.get(1)?,
        parts.get(2).copied().unwrap_or_default(),
    ))
}

pub(crate) fn agent_view_settled(row: &Value) -> bool {
    matches!(
        crate::ipc::field(row, "state")
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "done" | "stopped" | "complete" | "completed" | "failed" | "cancelled" | "canceled"
    )
}

pub(crate) fn external_proof(
    executable: &std::path::Path,
    cwd: &std::path::Path,
    environment: &[(String, String)],
    home: &std::path::Path,
    id: &str,
    require_stopped: bool,
) -> io::Result<Value> {
    use std::os::unix::fs::MetadataExt;
    let rows = super::claude_agent_view(executable, cwd, environment, true)?;
    let mut matching = rows
        .into_iter()
        .filter(|row| row["kind"] == "background" && row["sessionId"] == id);
    let row = matching
        .next()
        .ok_or_else(|| io::Error::other("Claude background conversation is not registered"))?;
    if matching.next().is_some()
        || require_stopped && !agent_view_settled(&row)
        || std::path::Path::new(crate::ipc::field(&row, "cwd")).canonicalize()? != cwd
    {
        return Err(io::Error::other(
            "Claude background conversation is not an exact stopped source",
        ));
    }
    let (path, identity) = transcript(home, cwd, id)?;
    let stat = path.symlink_metadata()?;
    if identity != json!([stat.dev(), stat.ino()]) {
        return Err(io::Error::other("Claude external history changed"));
    }
    Ok(json!({"transcript":identity,"size":stat.len(),"mtime":[stat.mtime(),stat.mtime_nsec()]}))
}

pub(crate) fn transcript(
    home: &std::path::Path,
    cwd: &std::path::Path,
    id: &str,
) -> io::Result<(std::path::PathBuf, Value)> {
    transcript_record(home, cwd, id, false)
}

/// Older shims kept only the startup ID after /resume. A typed ID is a hint for
/// the owner, never permission to attach. Ignore free text and picker commands.
pub(crate) fn resume_hints(
    home: &std::path::Path,
    cwd: &std::path::Path,
    startup: &str,
) -> io::Result<Vec<String>> {
    use std::io::{BufRead, BufReader, Seek};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let directory = home.join(".claude");
    let parent = directory.symlink_metadata()?;
    let uid = crate::supervisor::runtime::uid();
    if !parent.is_dir() || parent.uid() != uid || parent.mode() & 0o022 != 0 {
        return Ok(Vec::new());
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("history.jsonl"))?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != uid || stat.nlink() != 1 || stat.mode() & 0o022 != 0 {
        return Ok(Vec::new());
    }
    // Bound the cost even for a long-lived account. Never copy history into Swarm.
    const LIMIT: u64 = 16 * 1024 * 1024;
    let start = stat.len().saturating_sub(LIMIT);
    file.seek(std::io::SeekFrom::Start(start))?;
    let mut hints: Vec<String> = Vec::new();
    for line in BufReader::new(file.take(LIMIT))
        .lines()
        .skip(usize::from(start > 0))
    {
        let line = line?;
        if line.contains("/resume ")
            && let Ok(row) = serde_json::from_str::<Value>(&line)
            && (row["sessionId"] == startup || hints.iter().any(|id| row["sessionId"] == *id))
            && row["project"].as_str() == cwd.to_str()
            && let Some(id) = crate::ipc::field(&row, "display").strip_prefix("/resume ")
            && canonical_id(id)
            && id != startup
        {
            hints.retain(|old| old != id);
            if hints.len() == 32 {
                hints.remove(0);
            }
            hints.push(id.to_owned());
        }
    }
    hints.reverse();
    Ok(hints)
}

pub(crate) fn literal_transcript(
    home: &std::path::Path,
    cwd: &std::path::Path,
    id: &str,
) -> io::Result<(std::path::PathBuf, Value)> {
    transcript_record(home, cwd, id, true)
}

pub(crate) fn transcript_path(
    home: &std::path::Path,
    cwd: &std::path::Path,
    id: &str,
) -> io::Result<std::path::PathBuf> {
    if !canonical_id(id) || !home.is_absolute() || !cwd.is_absolute() {
        return Err(io::Error::other(
            "unqualified Claude transcript coordinates",
        ));
    }
    let cwd_text = cwd
        .to_str()
        .ok_or_else(|| io::Error::other("Claude checkout is not UTF-8"))?;
    let project: String = cwd_text
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let mut parent = home.to_owned();
    for part in [".claude", "projects", &project] {
        parent.push(part);
        if !std::fs::symlink_metadata(&parent)?.is_dir() {
            return Err(io::Error::other(
                "Claude transcript directory is not an anchored directory",
            ));
        }
    }
    Ok(parent.join(format!("{id}.jsonl")))
}

fn transcript_record(
    home: &std::path::Path,
    cwd: &std::path::Path,
    id: &str,
    literal: bool,
) -> io::Result<(std::path::PathBuf, Value)> {
    use std::fs::OpenOptions;
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = transcript_path(home, cwd, id)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let stat = file.metadata()?;
    // SAFETY: geteuid has no process side effects.
    if !stat.is_file()
        || stat.uid() != unsafe { libc::geteuid() }
        || stat.nlink() != 1
        || stat.mode() & 0o022 != 0
        || path.canonicalize()? != path
    {
        return Err(io::Error::other(
            "Claude transcript is not a verified owner file",
        ));
    }
    let mut input = BufReader::new(file.take(1024 * 1024));
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        if line.last() != Some(&b'\n') {
            break;
        }
        let value: Value = serde_json::from_slice(&line)?;
        line.clear();
        let thread = crate::ipc::field(&value, "sessionId");
        let location = crate::ipc::field(&value, "cwd");
        if !thread.is_empty() && !location.is_empty() && value["isSidechain"] != true {
            let recorded = std::path::Path::new(location);
            if thread != id
                || if literal {
                    Some(location) != cwd.to_str()
                } else {
                    recorded != cwd && recorded.canonicalize().ok().as_deref() != Some(cwd)
                }
            {
                return Err(io::Error::other(
                    "Claude transcript identity or checkout changed",
                ));
            }
            return Ok((path, json!([stat.dev(), stat.ino()])));
        }
    }
    Err(io::Error::new(
        if input.get_ref().limit() > 0 {
            io::ErrorKind::WouldBlock
        } else {
            io::ErrorKind::InvalidData
        },
        "Claude transcript has no complete matching root record",
    ))
}

/// Environment keys that route Claude credentials or select another account or endpoint.
fn routing_env(key: &str) -> bool {
    key.starts_with("ANTHROPIC_")
        || key.starts_with("AWS_")
        || key.starts_with("GOOGLE_")
        || key.starts_with("VERTEX_")
        || key.starts_with("CLAUDE_CODE_HOST_")
        || key.starts_with("CLAUDE_CODE_GATEWAY_")
        || key.starts_with("CLAUDE_CODE_OAUTH_")
        || key.starts_with("CLAUDE_CODE_USE_")
        || matches!(
            key,
            "CLAUDE_CONFIG_DIR"
                | "CLAUDE_SECURESTORAGE_CONFIG_DIR"
                | "CLAUDE_CODE_ACCOUNT_UUID"
                | "CLAUDE_CODE_API_KEY"
                | "CLAUDE_CODE_API_KEY_HELPER_TTL_MS"
                | "CLAUDE_CODE_FEDERATION_PROFILE"
                | "CLAUDE_CODE_PROFILE"
                | "CLAUDE_CODE_DEFAULT_PROFILE"
                | "CLAUDE_CODE_MANAGED_SETTINGS_PATH"
                | "CLAUDE_CODE_REMOTE_SETTINGS_PATH"
                | "HTTP_PROXY"
                | "HTTPS_PROXY"
                | "ALL_PROXY"
                | "NO_PROXY"
                | "http_proxy"
                | "https_proxy"
                | "all_proxy"
                | "no_proxy"
        )
}

/// Environment keys that select the certificates Claude trusts.
fn trust_env(key: &str) -> bool {
    matches!(
        key,
        "NODE_EXTRA_CA_CERTS" | "SSL_CERT_FILE" | "SSL_CERT_DIR"
    )
}

/// Digest of the credential routing user settings may carry (ADR-032 D5); the default routing
/// is named so a profile saved without this field can still be compared.
fn settings_routing(settings: &Value) -> Value {
    // Trust stores redirect TLS like an endpoint does, so they count for resume only.
    let digest_env = |key: &str| routing_env(key) || trust_env(key);
    let mut routing: Vec<(&str, &Value)> = [
        "forceLoginMethod",
        "forceLoginOrgUUID",
        "modelProviders",
        "gcpAuthRefresh",
        "otelHeadersHelper",
    ]
    .into_iter()
    .map(|key| (key, &settings[key]))
    .chain(
        settings["env"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, value)| digest_env(key).then_some((key.as_str(), value))),
    )
    .filter(|(_, value)| !value.is_null())
    .collect();
    routing.sort_by_key(|(key, _)| *key);
    if routing.is_empty() {
        json!(DEFAULT_ROUTING)
    } else {
        json!(text_hash(&json!(routing).to_string()))
    }
}

const DEFAULT_ROUTING: &str = "default";

/// Bind only authority-neutral project and managed settings and verify their
/// physical ancestors. User settings are separately bound by profile().
fn dynamic_settings(settings: &Value) -> bool {
    ["hooks", "enabledPlugins", "extraKnownMarketplaces"]
        .into_iter()
        .any(|key| {
            !settings[key].is_null()
                && settings[key]
                    .as_object()
                    .is_none_or(|object| !object.is_empty())
        })
}

pub(crate) fn project_authority(
    home: &std::path::Path,
    cwd: &std::path::Path,
) -> io::Result<Value> {
    settings_authority(home, cwd, false)
}

/// A gateway manager sends its token to one endpoint, so project and managed settings may not
/// change the certificates it trusts either.
pub(crate) fn manager_project_authority(
    home: &std::path::Path,
    cwd: &std::path::Path,
    gateway: &Value,
) -> io::Result<Value> {
    settings_authority(home, cwd, !gateway.is_null())
}

pub(crate) fn settings_authority(
    home: &std::path::Path,
    cwd: &std::path::Path,
    trust: bool,
) -> io::Result<Value> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    fn safe_directory(path: &Path) -> io::Result<Option<Value>> {
        match path.symlink_metadata() {
            Ok(info) if info.is_dir() && path.canonicalize()? == path => {
                Ok(Some(json!([info.dev(), info.ino()])))
            }
            Ok(_) => Err(io::Error::other(
                "Claude settings directory has an unqualified alias",
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn settings_directory(path: &Path) -> io::Result<Option<Value>> {
        let identity = safe_directory(path)?;
        if identity.is_some() {
            let info = path.symlink_metadata()?;
            let mode = info.mode() & 0o7777;
            if mode & 0o022 != 0 {
                let kind = if mode & 0o020 != 0 {
                    "group-writable"
                } else {
                    "world-writable"
                };
                return Err(io::Error::other(format!(
                    "Claude settings directory {} is {kind} (mode {mode:04o}); fix: chmod go-w {}",
                    path.display(),
                    path.display()
                )));
            }
            // SAFETY: geteuid does not modify process state.
            if (info.uid() != 0 && info.uid() != unsafe { libc::geteuid() })
                || identity != Some(json!([info.dev(), info.ino()]))
            {
                return Err(io::Error::other(
                    "Claude settings directory authority is unqualified",
                ));
            }
        }
        Ok(identity)
    }

    fn settings(path: &Path, trust: bool) -> io::Result<Value> {
        let source = read_owned_config(path, true)?;
        if source.is_null() {
            return Ok(Value::Null);
        }
        if dynamic_settings(&source) {
            return Err(crate::ipc::resume::repair(
                "project_active_settings",
                format!(
                    "Claude hooks or plugins prevent verified resume. Review the settings in {path:?}."
                ),
            ));
        }
        if [
            "apiKeyHelper",
            "primaryApiKey",
            "awsAuthRefresh",
            "awsCredentialExport",
            "forceLoginMethod",
            "forceLoginOrgUUID",
            "modelProviders",
        ]
        .into_iter()
        .any(|key| !source[key].is_null() && source[key] != "")
            || source.get("env").is_some_and(|env| {
                env.as_object().is_none_or(|vars| {
                    vars.keys().any(|key| {
                        routing_env(key)
                            || trust && (trust_env(key) || key == "NODE_TLS_REJECT_UNAUTHORIZED")
                    })
                })
            })
        {
            return Err(io::Error::other(
                "Claude project or managed settings change native authority",
            ));
        }
        Ok(json!(text_hash(&source.to_string())))
    }
    if !cwd.is_absolute()
        || cwd.canonicalize()? != cwd
        || !home.is_absolute()
        || home.canonicalize()? != home
    {
        return Err(io::Error::other(
            "Claude project origin is not a physical directory",
        ));
    }
    let mut records = Vec::new();
    for ancestor in cwd.ancestors() {
        let directory = ancestor.join(".claude");
        let identity = settings_directory(&directory)?;
        let user = home.join(".claude");
        // A user settings file at the exact HOME alias is already bound by
        // profile(); settings.local.json is never a user authority source.
        let standard = if directory == user {
            Value::Null
        } else {
            settings(&directory.join("settings.json"), trust)?
        };
        let local = settings(&directory.join("settings.local.json"), trust)?;
        records.push(json!([
            ancestor,
            safe_directory(ancestor)?,
            identity,
            standard,
            local
        ]));
    }
    let managed = if cfg!(target_os = "macos") {
        vec![
            "/private/etc/claude-code",
            "/Library/Application Support/ClaudeCode",
        ]
    } else {
        vec!["/etc/claude-code"]
    };
    for path in managed {
        let root = Path::new(path);
        let root_id = settings_directory(root)?;
        let directory = root.join("managed-settings.d");
        let children = settings_directory(&directory)?;
        let mut files = Vec::new();
        if children.is_some() {
            for (index, item) in std::fs::read_dir(&directory)?.enumerate() {
                let item = item?;
                if index == 256 {
                    return Err(io::Error::other("Claude managed settings exceed scope"));
                }
                if item.path().extension().is_some_and(|ext| ext == "json") {
                    let name = item.file_name().into_string().map_err(|_| {
                        io::Error::other("Claude managed setting has an unqualified file name")
                    })?;
                    files.push((name, settings(&item.path(), trust)?));
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        records.push(json!([
            root,
            root_id,
            children,
            settings(&root.join("managed-settings.json"), trust)?,
            files
        ]));
    }
    Ok(json!(text_hash(&json!(records).to_string())))
}

pub(crate) fn verify_project_authority(
    home: &std::path::Path,
    cwd: &std::path::Path,
    expected: &Value,
) -> io::Result<()> {
    if !expected.is_string() || project_authority(home, cwd)? != *expected {
        return Err(io::Error::other(
            "Claude project settings or ancestor identity changed",
        ));
    }
    Ok(())
}

pub(crate) fn background_inventory(
    rows: &[Value],
) -> io::Result<std::collections::BTreeMap<String, (String, bool)>> {
    let mut seen = std::collections::BTreeMap::new();
    for row in rows.iter().filter(|row| row["kind"] == "background") {
        let id = crate::ipc::field(row, "sessionId");
        if seen
            .insert(
                id.to_owned(),
                (
                    crate::ipc::field(row, "cwd").to_owned(),
                    agent_view_settled(row),
                ),
            )
            .is_some()
        {
            return Err(io::Error::other(format!(
                "ambiguous Claude background conversation {id}"
            )));
        }
    }
    Ok(seen)
}
