mod support;
#[path = "support/temp.rs"]
mod test_temp;

use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::Path,
    process::{Command, Output},
};

#[test]
fn a_scheduled_worker_without_a_manager_is_directed_to_schedule_complete() {
    let output = Command::new(support::executable())
        .args([
            "teammate", "message", "--kind", "complete", "--text", "done",
        ])
        .env_clear()
        .env("SWARM_SCHEDULE_RUN", "run")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "teammate: this is a scheduled run with no manager to message; finish it with \"$SWARM_SCHEDULE_BIN\" schedule complete --summary TEXT [--link URL]\n"
    );
}

#[test]
fn worker_file_help_and_kind_refusal_match_go() {
    for flag in ["-h", "--help"] {
        let output = Command::new(support::executable())
            .args(["teammate", "message", flag])
            .env_clear()
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        let help = String::from_utf8(output.stderr).unwrap();
        assert!(help.starts_with("Usage of teammate message:\n"));
        assert!(help.contains("PDF, image, CSV, Office, ZIP or text"));
        assert!(help.contains("repeatable, up to 10 files, 8 MiB total"));
    }
    let output = Command::new(support::executable())
        .args([
            "teammate",
            "message",
            "--kind",
            "needs-input",
            "--file",
            "report.txt",
        ])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(output.stderr, b"teammate: files require --kind complete\n");
}

fn frame(stream: &mut impl Read) -> Value {
    let mut size = [0; 4];
    stream.read_exact(&mut size).unwrap();
    let mut buffer = vec![0; u32::from_be_bytes(size) as usize];
    stream.read_exact(&mut buffer).unwrap();
    assert_eq!(buffer[0], 1);
    serde_json::from_slice(&buffer[1..]).unwrap()
}

#[test]
fn dispatcher_guide_explains_mailbox_fallback_and_preserves_spawn_route() {
    let output = Command::new(support::executable())
        .arg("dispatcher-guide")
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success());
    let guide = String::from_utf8(output.stdout).unwrap();
    assert!(guide.contains("Start work with ordinary swarm spawn on this supervisor."));
    assert!(guide.contains("Use swarm teammate message for worker notifications."));
    assert!(guide.contains("self-contained sentence on the first line"));
    assert!(guide.contains("explain that automatic updates are unavailable."));
    assert!(guide.contains(
        "Direct swarm message and swarm send text to the dispatcher cannot deliver worker updates."
    ));
}

fn write_frame(stream: &mut impl Write, body: Value) {
    let body = serde_json::to_vec(&body).unwrap();
    stream
        .write_all(&((body.len() + 1) as u32).to_be_bytes())
        .unwrap();
    stream.write_all(&[1]).unwrap();
    stream.write_all(&body).unwrap();
}
fn cli(path: &Path, args: &[&str]) -> Output {
    Command::new(support::executable())
        .arg("teammate")
        .args(args)
        .env_clear()
        .env("SWARM_WORKER_MAILBOX_SOCKET", path)
        .env("SWARM_SESSION_ID", "worker")
        .env("SWARM_WORKER_MAILBOX_PROOF", "a".repeat(64))
        .output()
        .unwrap()
}
#[test]
fn ordinary_teammate_cli_uses_exact_go_wire_receipts_and_rejects_uncorrelated_ack() {
    let dir = test_temp::root().join(format!("mail-wire-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("socket");
    let listener = UnixListener::bind(&path).unwrap();
    let server = std::thread::spawn(move || {
        for (position, action) in ["message", "receipt", "reply", "receipt"]
            .into_iter()
            .enumerate()
        {
            let (mut stream, _) = listener.accept().unwrap();
            let hello = frame(&mut stream);
            assert_eq!(
                hello["capabilities"],
                json!(["dispatcher-worker-mail", "dispatcher-worker-mail-files"])
            );
            write_frame(
                &mut stream,
                json!({"op":"hello","endpoint_id":"fixture","protocol_version":1,
                "capabilities":["dispatcher-worker-mail"]}),
            );
            let request = frame(&mut stream);
            assert_eq!(request["op"], "worker_mail");
            assert_eq!(request["session_id"], "fixture/worker");
            assert_eq!(request["endpoint_id"], "fixture");
            let mail = &request["worker_mail"];
            assert_eq!(mail["proof"], "a".repeat(64));
            assert_eq!(mail["id"], "original-id");
            assert_eq!(mail["action"], action);
            if action == "message" {
                assert_eq!(mail["text"], "Which path?");
                assert_eq!(mail["kind"], "needs-input");
            }
            let mut reply = json!({"op":"worker_mail","endpoint_id":"fixture","session_id":"fixture/worker",
                "worker_mail_receipt":{"id":"original-id","state":"queued"}});
            if action == "reply" {
                reply["worker_mail_receipt"] =
                    json!({"id":"original-id","state":"available","text":"Use src"});
            }
            if position == 3 {
                reply["worker_mail_receipt"]["id"] = json!("unrelated-id");
            }
            write_frame(&mut stream, reply);
        }
    });
    for (position, args) in [
        vec![
            "message",
            "--id",
            "original-id",
            "--kind",
            "needs-input",
            "--text",
            "Which path?",
        ],
        vec!["receipt", "--id", "original-id"],
        vec!["reply", "--id", "original-id", "--wait", "2s"],
        vec!["receipt", "--id", "original-id"],
    ]
    .into_iter()
    .enumerate()
    {
        let out = cli(&path, &args);
        if position == 3 {
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("uncorrelated receipt"));
            continue;
        }
        assert!(out.status.success(), "{out:?}");
        let wire = serde_json::from_slice::<Value>(&out.stdout).unwrap();
        assert_eq!(wire["id"], "original-id");
        if args[0] == "reply" {
            assert_eq!(wire["text"], "Use src");
        }
    }
    server.join().unwrap();
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn late_client_sends_only_hello_to_an_old_or_unproved_custom_socket_peer() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    use std::time::Duration;
    let root = test_temp::root().join(format!("late-peer-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let root = root.canonicalize().unwrap();
    let socket = root.join("different.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let meta = root.metadata().unwrap();
    let hash = Sha256::digest(root.as_os_str().as_encoded_bytes());
    let endpoint = format!(
        "ep-{:02x}{:02x}{:02x}{:02x}",
        hash[0], hash[1], hash[2], hash[3]
    );
    let route =
        json!({"root":root,"socket":socket,"endpoint":endpoint,"identity":[meta.dev(),meta.ino()]});
    let claimed = route.clone();
    let server = std::thread::spawn(move || {
        for capability in [false, true] {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let request = frame(&mut peer);
            assert_eq!(request["op"], "hello");
            assert!(request["session_id"].is_null());
            let mut hello =
                json!({"op":"hello","protocol_version":1,"endpoint_id":claimed["endpoint"]});
            if capability {
                hello["capabilities"] = json!(["late-worker-mail-v1"]);
                hello["late_mail_route"] = claimed.clone();
            }
            write_frame(&mut peer, hello);
            assert_eq!(
                peer.read(&mut [0]).unwrap(),
                0,
                "client sent worker data to an unproved peer"
            );
        }
    });
    let attempt = format!("late-v1-{}", "a".repeat(64));
    for _ in 0..2 {
        let output = Command::new(support::executable())
            .args([
                "teammate",
                "message",
                "--attempt",
                &attempt,
                "--text",
                "fixture private note",
            ])
            .env_clear()
            .env("SWARM_LATE_MAIL_ROUTE", route.to_string())
            .env("SWARM_SESSION_ID", "a".repeat(24))
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
    server.join().unwrap();
    fs::remove_dir_all(root).unwrap();
}
