use super::*;
mod session;
use crate::discord::rest::LOOPBACK_FIXTURE_PORT;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    sync::{Arc, Mutex},
    thread,
};

fn fixture() -> Place {
    let dir = crate::test_temp::root().join(format!("reg-{}", runtime::random_id().unwrap()));
    runtime::private_dir(&dir).unwrap();
    let place = Place::fixture(dir.clone());
    let cfg = Config(json!({
        "version":1,"enabled":true,"mode":"personal","manager_cli":"codex","project_access":"vm",
        "installation_id":"install","application_id":"122","owner_id":"233","dm_channel_id":"344",
        "name":"private","work_dir":dir,"daemon_socket":dir.join("daemon.sock"),
        "token_file":dir.join("token"),
        "supervisor":{"state_dir":dir,"log":dir.join("daemon.log"),"lock":dir.join("daemon.lock")},
        "calls":{"mode":"personal","guild_id":"455","room_id":"566","discussion_id":"344",
            "speech_state_dir":dir}
    }));
    runtime::write_json(&dir.join(config::SELECTION), &json!(dir)).unwrap();
    runtime::write_json(&dir.join(config::CONFIG), &cfg.0).unwrap();
    runtime::write_json(&dir.join(".rust-offline-owner.json"), &json!("install")).unwrap();
    runtime::write_json(&dir.join(config::VM_GRANT), &place.vm_grant(&cfg).unwrap()).unwrap();
    runtime::write_atomic(&dir.join("token"), |f| f.write_all(b"fixture-token")).unwrap();
    runtime::write_atomic(&dir.join("openai.key"), |f| f.write_all(b"fixture-speech")).unwrap();
    place
}

#[derive(Default)]
struct Remote {
    held: Option<std::sync::mpsc::SyncSender<(u64, TcpStream, Value)>>,
    command: Value,
    changes: Vec<String>,
    lose: &'static str,
    denial: Option<u16>,
    webhook: bool,
    wrong_dm: bool,
    replaced: bool,
    upsert: bool,
    acknowledgements: Vec<Value>,
    failed_callback: bool,
    deny_voice: bool,
    permission_checks: usize,
    notices: Vec<Value>,
    source: Value,
}

fn response(request: &str, data: Value, remote: &mut Remote, dir: &Path) -> Option<(u16, Value)> {
    let (verb, path) = request.split_once(' ').unwrap();
    let mut status = 200;
    if verb == "POST" && path.starts_with("/interactions/") && path.ends_with("/callback") {
        assert_eq!(data["type"], 4);
        assert_eq!(data["data"]["flags"], 64);
        assert_eq!(data["data"]["allowed_mentions"]["parse"], json!([]));
        remote
            .acknowledgements
            .push(data["data"]["content"].clone());
        return Some((
            if std::mem::take(&mut remote.failed_callback) {
                500
            } else {
                204
            },
            Value::Null,
        ));
    }
    if verb == "POST" && path == "/channels/344/messages" {
        assert_eq!(data["flags"], 4096);
        assert_eq!(data["allowed_mentions"]["parse"], json!([]));
        remote.notices.push(data.clone());
        let mut posted = data;
        posted["channel_id"] = json!("344");
        posted["id"] = json!("533");
        posted["author"] = json!({"id":"122","bot":true});
        return Some((200, posted));
    }
    if verb == "GET" && path == "/channels/344/messages/101" {
        return Some((200, remote.source.clone()));
    }
    if verb != "GET" {
        let place = Place::fixture(dir.into());
        let cfg = place.load().unwrap();
        let record = Record::read(&place, &cfg).unwrap().unwrap();
        assert_ne!(record.phase, Phase::Active);
        assert!(place.lock().is_ok(), "grant guard must not cross HTTP");
        remote.changes.push(verb.to_owned());
    }
    let body = match (verb, path) {
        ("GET", "/channels/566") => {
            remote.permission_checks += 1;
            json!({"id":"566","guild_id":"455","type":2})
        }
        ("GET", "/channels/566/permissions/member/122") => {
            json!({"permissions":if remote.deny_voice { "0" } else { "3146752" }})
        }
        ("GET", "/channels/566/permissions/member/233") => json!({"permissions":"8"}),
        ("GET", "/users/@me") => json!({"id":"122","bot":true,"username":"bot"}),
        ("GET", "/channels/344") => json!({"id":"344","type":1,
            "recipients":[{"id": if remote.wrong_dm {"7"} else {"233"}}]}),
        ("GET", "/oauth2/applications/@me") => json!({"id":"122",
            "interactions_endpoint_url":remote.webhook.then_some("https://example.invalid/private")}),
        ("GET", "/applications/122/commands?with_localizations=true") => {
            if let Some(code) = remote.denial {
                return Some((code, json!({"message":"private server error"})));
            }
            let mut commands =
                vec![json!({"id":"40","application_id":"122","name":"unrelated","type":1})];
            if !remote.command.is_null() {
                commands.push(remote.command.clone());
            }
            json!(commands)
        }
        ("GET", "/applications/122/commands/41") => {
            if remote.command.is_null() {
                status = 404;
            }
            remote.command.clone()
        }
        ("POST", "/applications/122/commands") => {
            assert!(remote.command.is_null());
            assert!(
                data["name"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("swarm-") && s.len() <= 32)
            );
            assert_eq!(data["contexts"], json!([1]));
            assert_eq!(data["integration_types"], json!([0]));
            remote.command = data;
            remote.command["id"] = json!("41");
            remote.command["application_id"] = json!("122");
            remote.command["version"] = json!("501");
            remote.command["nsfw"] = json!(false);
            remote.command["default_member_permissions"] = Value::Null;
            remote.command["options"][0]["options"] = json!([]);
            remote.command["options"][1]["options"][0]["required"] = json!(false);
            status = if remote.upsert { 200 } else { 201 };
            remote.command.clone()
        }
        ("PATCH", "/applications/122/commands/41") => {
            assert_eq!(data, json!({"name":"swarm"}));
            remote.command["name"] = data["name"].clone();
            remote.command["version"] = json!("502");
            if remote.replaced {
                let mut control = runtime::read_json(&dir.join(FILE)).unwrap();
                control["registration"]["generation"] = json!(runtime::random_id().unwrap());
                runtime::write_json(&dir.join(FILE), &control).unwrap();
            }
            remote.command.clone()
        }
        ("DELETE", "/applications/122/commands/41") => {
            status = 204;
            remote.command = Value::Null;
            Value::Null
        }
        _ => panic!("unexpected Discord request {request}"),
    };
    if remote.lose == verb {
        remote.lose = "";
        return None;
    }
    Some((status, body))
}

struct Bot {
    place: Place,
    remote: Arc<Mutex<Remote>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Bot {
    fn new() -> Self {
        let place = fixture();
        let dir = place.dir.clone();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        LOOPBACK_FIXTURE_PORT.set(Some(server.local_addr().unwrap().port()));
        let remote = Arc::new(Mutex::new(Remote::default()));
        let state = remote.clone();
        let handle = Some(thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let request = line
                    .trim_end()
                    .strip_suffix(" HTTP/1.1")
                    .unwrap()
                    .replace("/api/v10/", "/");
                let mut length = 0;
                let mut authorized = false;
                for header in reader.by_ref().lines() {
                    let header = header.unwrap();
                    if header.is_empty() {
                        break;
                    }
                    let (key, value) = header.split_once(':').unwrap();
                    if key.eq_ignore_ascii_case("Content-Length") {
                        length = value.trim().parse().unwrap();
                    }
                    if key.eq_ignore_ascii_case("Authorization") {
                        authorized = value.trim() == "Bot fixture-token";
                    }
                }
                assert_eq!(authorized, !request.starts_with("POST /interactions/"));
                let mut bytes = vec![0u8; length];
                reader.read_exact(&mut bytes).unwrap();
                let data = if length == 0 {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes).unwrap()
                };
                let Some((status, body)) =
                    response(&request, data, &mut state.lock().unwrap(), &dir)
                else {
                    continue;
                };
                if status == 204 && request.starts_with("POST /interactions/")
                    || request == "GET /channels/344/messages/101"
                {
                    let remote = state.lock().unwrap();
                    if let Some(tx) = &remote.held {
                        let (id, text) = if status == 204 {
                            (
                                request.split('/').nth(2).unwrap().parse().unwrap(),
                                remote.acknowledgements.last().unwrap().clone(),
                            )
                        } else {
                            (0, body)
                        };
                        tx.try_send((id, stream, text)).unwrap();
                        continue;
                    }
                }
                let body = if status == 204 {
                    String::new()
                } else {
                    body.to_string()
                };
                write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }));
        Self {
            place,
            remote,
            handle,
        }
    }

    fn cmd(&self, args: &str) -> io::Result<Value> {
        let args: Vec<_> = std::iter::once("controls")
            .chain(args.split_whitespace())
            .map(String::from)
            .collect();
        execute(&self.place, &self.place.load()?, &Request::parse(&args)?)
    }

    fn grant(&self) -> io::Result<Option<Registration>> {
        current(&self.place, &self.place.load()?)
    }
}

impl Drop for Bot {
    fn drop(&mut self) {
        let port = LOOPBACK_FIXTURE_PORT.take().unwrap();
        let _ = TcpStream::connect(("127.0.0.1", port));
        let joined = self.handle.take().unwrap().join();
        fs::remove_dir_all(&self.place.dir).unwrap();
        if !thread::panicking() {
            joined.unwrap();
        }
    }
}

#[test]
fn private_command_crud_preview_and_read_only_startup() {
    let bot = Bot::new();
    let path = bot.place.dir.join(FILE);
    let preview = bot.cmd("install --dry-run").unwrap();
    assert_eq!(preview["definition"], schema::definition());
    assert!(!path.exists());
    assert!(!bot.place.dir.join(".rust-controls-install.lock").exists());
    let cfg = bot.place.load().unwrap();
    let api = Discord::connect(&cfg).unwrap();
    assert!(verified(&bot.place, &cfg, &api).unwrap().is_none());
    assert_eq!(bot.cmd("show").unwrap()["registration"], "not_installed");
    assert!(bot.remote.lock().unwrap().changes.is_empty());
    let install = bot.cmd("install").unwrap();
    assert_eq!(install["registration"], "active");
    assert_eq!(install["command_version"], "502");
    assert_eq!(install["service"], "offline");
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    let bytes = fs::read_to_string(&path).unwrap();
    assert!(
        bytes.len() < CAP && !bytes.contains("fixture-token") && !bytes.contains("fixture-speech")
    );
    let active = bot.grant().unwrap().unwrap();
    assert_eq!(verified(&bot.place, &cfg, &api).unwrap().unwrap(), active);
    assert_eq!(bot.cmd("install").unwrap(), install);
    assert_eq!(
        bot.cmd("remove --dry-run").unwrap()["registration"],
        "active"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
    assert_eq!(bot.remote.lock().unwrap().changes, ["POST", "PATCH"]);
    let mut status =
        json!({"connected":true, "controls":{"supported":true,"generation":active.generation}});
    add_status(&bot.place, &cfg, &mut status);
    assert_eq!(status["controls"]["service"], "unverified");
    status["controls"]["active"] = true.into();
    add_status(&bot.place, &cfg, &mut status);
    assert_eq!(status["controls"]["service"], "ready");
    assert_eq!(status["controls"]["registration"], "active");
    assert_eq!(
        doctor(&bot.place, &cfg, Some(&api), Some(&status))["status"],
        "ok"
    );
    assert_eq!(
        doctor(&bot.place, &cfg, Some(&api), Some(&json!({})))["status"],
        "fail"
    );
    assert_eq!(bot.cmd("remove").unwrap()["registration"], "removed");
    bot.cmd("remove").unwrap();
    assert!(bot.grant().unwrap().is_none());
    assert_eq!(
        bot.remote.lock().unwrap().changes,
        ["POST", "PATCH", "DELETE"]
    );
    bot.cmd("install").unwrap();
    assert_ne!(bot.grant().unwrap().unwrap().generation, active.generation);
}

#[test]
fn lost_replies_reconcile_ids_before_any_repeat_write() {
    let bot = Bot::new();
    for op in ["POST", "PATCH", "DELETE"] {
        bot.remote.lock().unwrap().lose = op;
        assert!(
            bot.cmd(if op == "DELETE" { "remove" } else { "install" })
                .is_err()
        );
        assert!(bot.grant().unwrap().is_none());
        if op == "PATCH" {
            bot.cmd("install").unwrap();
        }
    }
    bot.cmd("remove").unwrap();
    assert_eq!(
        bot.remote.lock().unwrap().changes,
        ["POST", "PATCH", "DELETE"]
    );
}

#[test]
fn discord_authorization_conflicts_and_revocation_fail_closed() {
    let bot = Bot::new();
    for status in [401, 403, 429] {
        bot.remote.lock().unwrap().denial = Some(status);
        let error = bot.cmd("install").unwrap_err().to_string();
        assert!(!error.contains("private") && !error.contains("fixture-token"));
        assert!(error.contains(if status == 429 {
            "rate limited"
        } else {
            "applications.commands"
        }));
    }
    bot.remote.lock().unwrap().denial = None;
    bot.remote.lock().unwrap().webhook = true;
    assert!(
        bot.cmd("install")
            .unwrap_err()
            .to_string()
            .contains("webhook")
    );
    bot.remote.lock().unwrap().webhook = false;
    bot.remote.lock().unwrap().wrong_dm = true;
    assert!(bot.cmd("install").is_err());
    bot.remote.lock().unwrap().wrong_dm = false;
    let mut foreign = schema::definition();
    foreign["id"] = json!("41");
    foreign["version"] = json!("777");
    foreign["application_id"] = json!("122");
    bot.remote.lock().unwrap().command = foreign;
    assert!(bot.cmd("install").is_err());
    assert!(bot.cmd("remove").is_err());
    assert!(bot.remote.lock().unwrap().changes.is_empty());
    bot.remote.lock().unwrap().command = Value::Null;
    bot.cmd("install").unwrap();
    let cfg = bot.place.load().unwrap();
    let api = Discord::connect(&cfg).unwrap();
    for (field, drift) in [
        ("id", json!("42")),
        ("version", json!("700")),
        ("contexts", json!([0])),
        ("integration_types", json!([1])),
        ("options", json!([])),
    ] {
        let original = bot.remote.lock().unwrap().command[field].take();
        bot.remote.lock().unwrap().command[field] = drift;
        assert!(verified(&bot.place, &cfg, &api).is_err());
        bot.remote.lock().unwrap().command[field] = original;
    }
    bot.remote.lock().unwrap().command["version"] = json!("600");
    assert!(bot.cmd("remove").is_err());
    assert!(bot.grant().unwrap().is_none());
    assert_eq!(bot.remote.lock().unwrap().changes, ["POST", "PATCH"]);
}

#[test]
fn exact_generation_required_after_registration_wait() {
    let bot = Bot::new();
    bot.remote.lock().unwrap().replaced = true;
    assert!(bot.cmd("install").is_err());
    assert!(bot.grant().unwrap().is_none());
    assert_eq!(bot.remote.lock().unwrap().changes, ["POST", "PATCH"]);
}

#[test]
fn a_reported_upsert_cannot_be_adopted_on_retry() {
    let bot = Bot::new();
    bot.remote.lock().unwrap().upsert = true;
    assert!(bot.cmd("install").is_err());
    assert!(bot.cmd("install").is_err());
    assert!(bot.cmd("remove").is_err());
    assert!(bot.grant().unwrap().is_none());
    assert_eq!(bot.remote.lock().unwrap().changes, ["POST"]);
}

#[test]
fn uncertain_rename_disables_the_grant_without_losing_its_receipt() {
    let bot = Bot::new();
    bot.cmd("install").unwrap();
    let file = bot.place.dir.join(FILE);
    let active = runtime::read_json(&file).unwrap();
    assert!(
        persist(&file, &active, |path, data| {
            runtime::write_json(path, data)?;
            Err(io::Error::other("injected directory sync failure"))
        })
        .is_err()
    );
    assert!(bot.grant().unwrap().is_none());
    assert_eq!(runtime::read_json(&file).unwrap(), active);
    assert!(bot.cmd("install").is_err());
    bot.cmd("remove").unwrap();
    assert_eq!(
        bot.remote.lock().unwrap().changes,
        ["POST", "PATCH", "DELETE"]
    );
}

#[test]
fn command_voice_requires_offline_consent_and_never_restores_autojoin() {
    let bot = Bot::new();
    bot.cmd("install").unwrap();
    let old = bot.grant().unwrap().unwrap();
    let lease = runtime::lock(&bot.place.dir.join("bridge.lock")).unwrap();
    assert!(bot.cmd("install --voice-command").is_err());
    drop(lease);
    bot.cmd("install --voice-command --dry-run").unwrap();
    assert_eq!(bot.place.load().unwrap().0["calls"]["mode"], "personal");
    bot.cmd("install --voice-command").unwrap();
    let cfg = bot.place.load().unwrap();
    assert_eq!(cfg.0["calls"]["mode"], VOICE);
    let grant = bot.grant().unwrap().unwrap();
    assert!(grant.command_voice);
    assert_ne!(old.generation, grant.generation);
    let slot = bot.place.dir.join("v-c");
    runtime::private_dir(&slot).unwrap();
    let derived = slots::select(&cfg, "codex").unwrap();
    let wrong = slots::select(&cfg, "claude").unwrap();
    assert!(presentation_generation(&slot, &wrong).is_err());
    let alias = bot.place.dir.join("v-a");
    symlink(&slot, &alias).unwrap();
    assert!(presentation_generation(&alias, &derived).is_err());
    assert_eq!(
        presentation_generation(&slot, &derived).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(lock_presentation(&slot, &derived, &grant.generation).is_err());
    let _lease = runtime::lock(&bot.place.dir.join("bridge.lock")).unwrap();
    let api = Discord::connect(&cfg).unwrap();
    let mut personal = crate::discord::controls::Personal::start(
        &bot.place,
        &cfg,
        &api,
        grant.clone(),
        &Default::default(),
        &_lease,
    )
    .unwrap();
    let _session = personal.connect(true).unwrap();
    assert_eq!(personal.status()["active"], true);
    super::super::authority::live(&bot.place.dir, &grant.generation).unwrap();
    assert_eq!(
        presentation_generation(&slot, &derived).unwrap(),
        Some(grant.generation.clone())
    );
    assert!(lock_presentation(&slot, &derived, &old.generation).is_err());
    let guard = lock_presentation(&slot, &derived, &grant.generation).unwrap();
    assert!(bot.cmd("remove").is_err());
    drop(guard);
    personal.disconnect();
    assert_eq!(
        presentation_generation(&slot, &derived).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(personal);
    drop(_lease);
    assert_eq!(bot.cmd("remove").unwrap()["command_voice"], true);
    assert_eq!(presentation_generation(&slot, &derived).unwrap(), None);
    assert!(command_voice(&bot.place, &cfg).unwrap());
    fs::remove_file(bot.place.dir.join(FILE)).unwrap();
    assert!(command_voice(&bot.place, &cfg).unwrap());
    assert_eq!(bot.place.load().unwrap().0["calls"]["mode"], VOICE);
}

#[test]
fn grant_requires_the_live_lease_and_same_private_files_at_launch() {
    let place = fixture();
    let dir = &place.dir;
    let registration = crate::discord::fixture_control_grant(dir, "install").unwrap();
    let lock = || crate::discord::lock_control_grant(dir, "install", &registration.generation);
    assert!(lock().is_err());
    let lease = runtime::lock(&dir.join("bridge.lock")).unwrap();
    let _listener = runtime::bind(&dir.join("bridge.sock")).unwrap();
    let (guard, scope) = lock().unwrap();
    assert_eq!(scope["connector_pid"], std::process::id());
    assert_eq!(
        scope["connector_birth"],
        runtime::birth(std::process::id()).unwrap()
    );
    assert_eq!(scope["cwd_identity"], json!(identity(dir).unwrap()));
    assert!(place.lock().is_err());
    drop(guard);
    assert!(crate::discord::lock_control_grant(dir, "install", "other").is_err());
    fs::write(dir.join("token"), b"replacement-token").unwrap();
    assert!(lock().is_err());
    fs::write(dir.join("token"), b"fixture-token").unwrap();
    let cfg = presentation_config(dir, dir, "install").unwrap();
    assert_eq!(
        presentation_generation(dir, &cfg).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(lease);
    assert!(lock().is_err());
    let _lease = runtime::lock(&dir.join("bridge.lock")).unwrap();
    let path = dir.join(FILE);
    let contents = fs::read(&path).unwrap();
    for body in [vec![b' '; CAP + 1], b"{}".to_vec()] {
        fs::write(&path, body).unwrap();
        assert!(lock().is_err());
    }
    fs::write(&path, &contents).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(lock().is_err());
    fs::rename(&path, dir.join("foreign")).unwrap();
    symlink(dir.join("foreign"), &path).unwrap();
    assert!(lock().is_err());
    fs::remove_file(&path).unwrap();
    runtime::write_atomic(&path, |f| f.write_all(&contents)).unwrap();
    let vm_path = dir.join(config::VM_GRANT);
    let saved = runtime::read_json(&vm_path).unwrap();
    runtime::write_json(&vm_path, &saved).unwrap();
    assert!(
        lock().is_err(),
        "reissued VM grant invalidates command authority"
    );
    fs::remove_dir_all(dir).unwrap();
}
