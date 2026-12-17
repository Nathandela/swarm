mod support;
#[path = "support/temp.rs"]
mod test_temp;

use serde_json::{Value, json};
use std::fs::{self, DirBuilder};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const CLASSIC: &str = "20240229_123456_ab12cd";

struct Sandbox {
    path: PathBuf,
    daemon: Option<Child>,
}

impl Sandbox {
    fn new(suffix: &str) -> Self {
        let root = test_temp::root();
        let path = root.join(format!("rs{}{}", std::process::id(), suffix));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self {
            path: path.canonicalize().unwrap(),
            daemon: None,
        }
    }

    fn start(&mut self) -> Peer {
        self.daemon = Some(
            Command::new(support::executable())
                .env_clear()
                .env("HOME", &self.path)
                .env("PATH", "/usr/bin:/bin")
                .env("SWARM_DAEMON_STATE", &self.path)
                .env("SWARM_DAEMON_SOCK", self.path.join("d"))
                .arg("daemon")
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        );
        self.connect()
    }

    fn connect(&self) -> Peer {
        let socket = self.path.join("d");
        let stream = eventually(|| UnixStream::connect(&socket).ok());
        stream
            .set_read_timeout(Some(Duration::from_secs(12)))
            .unwrap();
        let mut peer = Peer {
            stream,
            endpoint: String::new(),
        };
        let reply = peer.query(json!({
            "op": "hello",
            "protocol_version": 1,
            "capabilities": ["resume-relocate"]
        }));
        assert_eq!(reply["op"], "hello", "{reply}");
        peer.endpoint = reply["endpoint_id"].as_str().unwrap().into();
        peer
    }

    fn restart(&mut self) -> Peer {
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        self.start()
    }

    fn ls_json(&self) -> Vec<Value> {
        let output = Command::new(support::executable())
            .env_clear()
            .env("HOME", &self.path)
            .env("PATH", "/usr/bin:/bin")
            .env("SWARM_DAEMON_STATE", &self.path)
            .env("SWARM_DAEMON_SOCK", self.path.join("d"))
            .args(["ls", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "swarm ls --json failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn launch(&self, peer: &mut Peer, cwd: &Path, options: Value) -> Value {
        peer.query(json!({
            "op": "launch",
            "launch": {
                "agent": "hermes",
                "name": "Resume Target",
                "cwd": cwd,
                "env": [
                    format!("PATH={}:/usr/bin:/bin", self.path.display()),
                    format!("HOME={}", self.path.display()),
                    format!("HERMES_HOME={}/h", self.path.display())
                ],
                "cols": 80,
                "rows": 24,
                "options": options
            }
        }))
    }

    fn install_hermes_fixture(&self) {
        let binary = self.path.join("hermes");
        fs::write(
            &binary,
            format!(
                r#"#!/bin/sh
if [ "$1" = "--version" ]; then
    echo "Hermes Agent v0.22.5 (fixture)"
    exit 0
fi
if [ "$1" = "--profile" ]; then shift 2; fi
if [ "$2" = "--cli" ]; then
    printf '│ Nous Research │\r\n│ Session: {CLASSIC} │\r\n──────\r\n❯\r\n──────\r\n'
fi
exec sleep 20
"#
            ),
        )
        .unwrap();
        fs::set_permissions(binary, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(daemon) = &mut self.daemon {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct Peer {
    stream: UnixStream,
    endpoint: String,
}

impl Peer {
    fn write_frame(&mut self, request: &Value) {
        let payload = serde_json::to_vec(request).unwrap();
        self.stream
            .write_all(&((payload.len() as u32 + 1).to_be_bytes()))
            .unwrap();
        self.stream.write_all(&[1]).unwrap();
        self.stream.write_all(&payload).unwrap();
    }

    fn read_frame(&mut self) -> Value {
        let mut size = [0; 4];
        self.stream.read_exact(&mut size).unwrap();
        let mut frame = vec![0; u32::from_be_bytes(size) as usize];
        self.stream.read_exact(&mut frame).unwrap();
        assert_eq!(frame[0], 1);
        serde_json::from_slice(&frame[1..]).unwrap()
    }

    fn query(&mut self, mut request: Value) -> Value {
        request["endpoint_id"] = json!(self.endpoint);
        self.write_frame(&request);
        self.read_frame()
    }

    fn view(&mut self, id: &str) -> Value {
        let list = self.query(json!({"op": "list"}));
        list["sessions"]
            .as_array()
            .unwrap_or_else(|| panic!("{list}"))
            .iter()
            .find(|row| row["id"] == id)
            .cloned()
            .unwrap_or_default()
    }

    fn next_event(&mut self, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for event");
            let frame = self.read_frame();
            if frame["op"] == "event" && predicate(&frame["session"]) {
                return frame["session"].clone();
            }
        }
    }
}

fn eventually<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(output) = attempt() {
            return output;
        }
        assert!(Instant::now() < end, "condition timed out");
        thread::sleep(Duration::from_millis(30));
    }
}

fn write_private_json(path: &Path, value: &Value) {
    fs::write(path, value.to_string()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn write_persisted_codex(
    root: &Path,
    id: &str,
    created_at: &str,
    cwd: &Path,
    thread: &str,
    resumed_from: Option<&str>,
    prelaunch_error: Option<&str>,
) {
    let dir = root.join("rust-v1").join(id);
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let token = "abcdef0123456789abcdef01";
    let mut session = json!({
        "schema": 1,
        "id": id,
        "token": token,
        "cwd": cwd,
        "name": "Codex Chain",
        "created_at": created_at,
        "cols": 80,
        "rows": 24,
        "tag": "",
        "lineage": {},
        "provider": {"name": "codex", "mode": "managed", "version": "0.118.0"},
    });
    if let Some(source) = resumed_from {
        session["codex_resume"] = json!({"thread": thread, "resumed_from": source});
    }
    write_private_json(&dir.join("session.json"), &session);
    if resumed_from.is_none() {
        write_private_json(
            &dir.join("observation.json"),
            &json!({"token": token, "conversation_id": thread}),
        );
    }
    let exit = match prelaunch_error {
        Some(error) => json!({"token": token, "error": error}),
        None => json!({"token": token, "code": 0, "signal": null}),
    };
    write_private_json(&dir.join("exit.json"), &exit);
}

#[test]
fn resumed_sessions_supersede_predecessors_in_list_ls_events_and_restart() {
    let mut fixture = Sandbox::new("a");
    fixture.install_hermes_fixture();
    let mut peer = fixture.start();
    let workspace = fixture.path.join("workspace");
    DirBuilder::new().mode(0o700).create(&workspace).unwrap();

    let first_reply = fixture.launch(&mut peer, &workspace, json!({}));
    assert_eq!(first_reply["op"], "launch", "{first_reply}");
    let first = first_reply["session"]["id"].as_str().unwrap().to_owned();
    eventually(|| {
        let row = peer.view(&first);
        (row["status"]["Turn"] == "idle" && row["conversation_id"] == CLASSIC).then_some(())
    });

    assert_eq!(
        peer.query(json!({"op": "kill", "session_id": first}))["op"],
        "ok"
    );
    eventually(|| (peer.view(&first)["status"]["Process"] == "exited").then_some(()));

    let mut subscriber = fixture.connect();
    assert_eq!(subscriber.query(json!({"op": "subscribe"}))["op"], "ok");

    let second_reply = fixture.launch(&mut peer, &workspace, json!({"resume_from": first}));
    assert_eq!(second_reply["op"], "launch", "{second_reply}");
    let second = second_reply["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(second_reply["session"]["resumed_from"], json!(first));
    assert_eq!(second_reply["session"]["supersedes"], json!([first]));

    let launch_event = subscriber.next_event(|row| row["id"] == second);
    assert_eq!(launch_event["supersedes"], json!([first]));

    // Raw list preserves both IDs with supersession metadata; swarm ls hides the dead predecessor.
    assert_eq!(peer.view(&first)["superseded_by"], json!(second));
    assert_eq!(peer.view(&second)["supersedes"], json!([first]));
    let visible = fixture.ls_json();
    let visible_ids: Vec<_> = visible
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(visible_ids, [second.as_str()], "{visible:?}");

    // Events emitted for the superseded predecessor still carry superseded_by.
    assert_eq!(
        peer.query(json!({"op": "rename", "session_id": first, "name": "Old Attempt"}))["op"],
        "ok"
    );
    let old_event = subscriber.next_event(|row| row["id"] == first && row["name"] == "Old Attempt");
    assert_eq!(old_event["superseded_by"], json!(second));

    // A third generation supersedes both earlier attempts, both while running and once exited.
    assert_eq!(
        peer.query(json!({"op": "kill", "session_id": second}))["op"],
        "ok"
    );
    eventually(|| (peer.view(&second)["status"]["Process"] == "exited").then_some(()));
    let third_reply = fixture.launch(&mut peer, &workspace, json!({"resume_from": second}));
    assert_eq!(third_reply["op"], "launch", "{third_reply}");
    let third = third_reply["session"]["id"].as_str().unwrap().to_owned();

    let mut expected_prior = vec![first.clone(), second.clone()];
    expected_prior.sort();
    assert_eq!(peer.view(&first)["superseded_by"], json!(third));
    assert_eq!(peer.view(&second)["superseded_by"], json!(third));
    assert_eq!(peer.view(&third)["supersedes"], json!(expected_prior));
    let visible = fixture.ls_json();
    let visible_ids: Vec<_> = visible
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(visible_ids, [third.as_str()], "{visible:?}");

    // Stopping the latest attempt keeps predecessors hidden, including across daemon restart.
    assert_eq!(
        peer.query(json!({"op": "kill", "session_id": third}))["op"],
        "ok"
    );
    eventually(|| (peer.view(&third)["status"]["Process"] == "exited").then_some(()));
    let visible = fixture.ls_json();
    assert_eq!(visible.len(), 1, "{visible:?}");
    assert_eq!(visible[0]["id"], json!(third));

    peer = fixture.restart();
    let visible = fixture.ls_json();
    assert_eq!(visible.len(), 1, "{visible:?}");
    assert_eq!(visible[0]["id"], json!(third));
    assert_eq!(peer.view(&first)["superseded_by"], json!(third));
    assert_eq!(peer.view(&second)["superseded_by"], json!(third));

    // Deleting the newest attempt exposes its predecessor cleanly without stale annotations.
    assert_eq!(
        peer.query(json!({"op": "delete", "session_id": third}))["op"],
        "ok"
    );
    let visible = fixture.ls_json();
    assert_eq!(visible.len(), 1, "{visible:?}");
    assert_eq!(visible[0]["id"], json!(second));
    assert_eq!(peer.view(&first)["superseded_by"], json!(second));
    assert_eq!(peer.view(&second)["supersedes"], json!([first]));

    for id in [&second, &first] {
        assert_eq!(
            peer.query(json!({"op": "delete", "session_id": id}))["op"],
            "ok"
        );
    }
}

#[test]
fn persisted_codex_resume_chains_handle_prelaunch_failures_and_conversation_conflicts() {
    let mut fixture = Sandbox::new("b");
    let workspace = fixture.path.join("workspace");
    DirBuilder::new().mode(0o700).create(&workspace).unwrap();

    // Start once to learn the deterministic endpoint id for this state root.
    let mut peer = fixture.start();
    let endpoint = peer.endpoint.clone();
    let root_id = "111111111111111111111111";
    let failed_id = "222222222222222222222222";
    let conflict_id = "333333333333333333333333";
    let recovered_id = "444444444444444444444444";
    let root_qualified = format!("{endpoint}/{root_id}");

    write_persisted_codex(
        &fixture.path,
        root_id,
        "2026-12-17T10:00:01Z",
        &workspace,
        "01955555-5555-7555-8555-555555555555",
        None,
        None,
    );
    write_persisted_codex(
        &fixture.path,
        failed_id,
        "2026-12-17T10:00:02Z",
        &workspace,
        "01955555-5555-7555-8555-555555555555",
        Some(&root_qualified),
        Some("worker exited during launch"),
    );
    write_persisted_codex(
        &fixture.path,
        conflict_id,
        "2026-12-17T10:00:03Z",
        &workspace,
        "01966666-6666-7666-8666-666666666666",
        Some(&root_qualified),
        None,
    );

    peer = fixture.restart();
    let visible = fixture.ls_json();
    let mut visible_ids: Vec<_> = visible
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    visible_ids.sort();
    assert_eq!(
        visible_ids,
        [
            root_qualified.as_str(),
            &format!("{endpoint}/{conflict_id}")
        ],
        "{visible:?}"
    );
    assert_eq!(
        peer.view(&format!("{endpoint}/{failed_id}"))["superseded_by"],
        json!(root_qualified)
    );
    assert_eq!(
        peer.view(&root_qualified)["supersedes"],
        json!([format!("{endpoint}/{failed_id}")])
    );

    // Once a clean successor exists for the same thread, it supersedes both the root and failed attempt.
    write_persisted_codex(
        &fixture.path,
        recovered_id,
        "2026-12-17T10:00:04Z",
        &workspace,
        "01955555-5555-7555-8555-555555555555",
        Some(&root_qualified),
        None,
    );
    peer = fixture.restart();
    let visible = fixture.ls_json();
    let mut visible_ids: Vec<_> = visible
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    visible_ids.sort();
    assert_eq!(
        visible_ids,
        [
            format!("{endpoint}/{conflict_id}"),
            format!("{endpoint}/{recovered_id}")
        ],
        "{visible:?}"
    );
    assert_eq!(
        peer.view(&root_qualified)["superseded_by"],
        json!(format!("{endpoint}/{recovered_id}"))
    );
    assert_eq!(
        peer.view(&format!("{endpoint}/{failed_id}"))["superseded_by"],
        json!(format!("{endpoint}/{recovered_id}"))
    );
    assert_eq!(
        peer.view(&format!("{endpoint}/{recovered_id}"))["supersedes"],
        json!([root_qualified, format!("{endpoint}/{failed_id}")])
    );
}
