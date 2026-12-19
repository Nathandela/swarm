//! Private MCP transport for the manager's deliberately authenticated publish call.
use crate::socket::DeadlineReader;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const BRIDGE_RESPONSE_LIMIT: usize = 16_384;

const TURN_GUIDANCE: &str = "Lead with a result or blocker. Skip routine check-ins. Ask only when a specific answer would change what you do. When the current input says personal DM controls are available, use presentation v1 for requested watches and one decision per action. Keep paid work, deletion and tool permissions manual. A progress reply does not finish the current turn. After a direct reply or a handoff to a linked worker, finish the turn so later Discord messages can be delivered. When work is delegated, let worker mailbox notes wake you instead of repeatedly polling for them. For a voice request, start the final reply with one short, self-contained plain sentence on its own line, including any essential qualification. Keep code, links and logs in later lines. Never include credentials or private identifiers in speech.";

pub(crate) fn run(args: &[String]) -> u8 {
    match args {
        [socket, auth, conversation, session] => {
            match serve(Path::new(socket), Path::new(auth), conversation, session) {
                Ok(()) => 0,
                Err(err) => {
                    eprintln!("manager-mcp: {err}");
                    1
                }
            }
        }
        _ => 2,
    }
}

fn serve(socket: &Path, auth: &Path, conversation: &str, session: &str) -> io::Result<()> {
    if !socket.is_absolute()
        || !auth.is_absolute()
        || socket.parent() != auth.parent()
        || !conversation.starts_with("discord-teammate-dt_")
        || conversation.len() > 128
        || !crate::supervisor::runtime::valid_id(session)
    {
        return Err(refusal("invalid private manager bridge coordinate"));
    }
    let credential = read_credential(auth)?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let mut line = Vec::new();
        let read = (&mut input).take(16_385).read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(());
        }
        if read > 16_384 || !line.ends_with(b"\n") {
            return Err(refusal("manager MCP frame exceeds its bound"));
        }
        let request: Value = serde_json::from_slice(&line)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        if !(id.is_string() || id.is_u64() || id.is_i64()) {
            return Err(refusal("invalid manager MCP request identifier"));
        }
        let response = match request["method"].as_str() {
            Some("initialize") => {
                let version = request["params"]["protocolVersion"]
                    .as_str()
                    .filter(|version| {
                        matches!(*version, "2024-11-05" | "2025-03-26" | "2025-06-18")
                    })
                    .unwrap_or("2025-03-26");
                json!({"result":{"protocolVersion":version,"capabilities":{"tools":{}},
                    "serverInfo":{"name":"swarm_voice","version":"1"},"instructions":TURN_GUIDANCE}})
            }
            Some("tools/list") => json!({"result":{"tools":[{
                "name":"publish", "description":"Publish to the discussion. Use final=false only for a material update. A saved indicator already acknowledges a personal request. Use a distinct output_id and increasing sequence for each post, and final=true for the last reply before finishing the turn. Reuse the original arguments on an exact retry. Select file_ids from the exact worker completion you read. In a linked guild text discussion, use recipient_id for a direct reply and include the verified participant's recipient_message_id if they did not start this turn.",
                "inputSchema":{"type":"object","additionalProperties":false,
                    "properties":{"output_id":{"type":"string"},"sequence":{"type":"integer","minimum":1},
                        "text":{"type":"string"},"final":{"type":"boolean"},
                        "presentation":crate::discord::presentation_schema(),
                        "file_ids":{"type":"array","minItems":1,"maxItems":10,"items":{"type":"string"}},
                        "recipient_id":{"type":"string"},"recipient_message_id":{"type":"string"}},
                    "required":["output_id","sequence","text","final"]}
            },{
                "name":"swarm_mailbox","description":"Inspect a live Antigravity worker, stage an exact owner mailbox offer or revoke command, or read an operation receipt.",
                "inputSchema":{"type":"object","additionalProperties":false,
                    "properties":{"action":{"enum":["inspect","offer","revoke","status"]},"session":{"type":"string"},
                        "incarnation":{"type":"string"},"attempt":{"type":"string"},"operation":{"type":"string"}},
                    "required":["action"]}
            },{
                "name":"swarm_read_note","description":"List worker notes for the active turn, or ingest one exact selected note.",
                "inputSchema":{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string"},"session":{"type":"string"},"session_instance":{"type":"string"},"attempt":{"type":"string"}}}
            },{
                "name":"swarm_reply","description":"Answer a needs-input worker note bound to the active turn.",
                "inputSchema":{"type":"object","additionalProperties":false,"properties":{"id":{"type":"string"},"session":{"type":"string"},"session_instance":{"type":"string"},"attempt":{"type":"string"},"text":{"type":"string"}},"required":["text"]}
            },{
                "name":"swarm_read_attachment","description":"Read a pinned received file from the active Discord turn by attachment ID and SHA256. Data is base64 and each read returns the next byte offset.",
                "inputSchema":{"type":"object","additionalProperties":false,
                    "properties":{"id":{"type":"string"},"sha256":{"type":"string"},"offset":{"type":"integer","minimum":0}},
                    "required":["id","sha256","offset"]}
            },{
                "name":"swarm_create","description":"Launch a worker in an approved project using a stable action ID.",
                "inputSchema":{"type":"object","additionalProperties":false,"properties":{
                    "action_id":{"type":"string"},"agent":{"enum":["codex","claude"]},
                    "cwd":{"type":"string"},"prompt":{"type":"string"},"name":{"type":"string"},
                    "model":{"type":"string"},"worktree":{"type":"boolean"}
                },"required":["action_id","agent","cwd","prompt"]}
            },{
                "name":"swarm_status","description":"Check an exact returned worker action ID after an uncertain launch.",
                "inputSchema":{"type":"object","additionalProperties":false,
                    "properties":{"action_id":{"type":"string"}},"required":["action_id"]}
            },{
                "name":"swarm_list","description":"List exact enrolled workers belonging to this discussion.",
                "inputSchema":{"type":"object","additionalProperties":false,"properties":{
                    "limit":{"type":"integer","minimum":0,"maximum":50},"after_session_id":{"type":"string"}
                }}
            },{
                "name":"swarm_send","description":"Queue an instruction for an exact enrolled Codex worker and inspect the durable action receipt.",
                "inputSchema":{"type":"object","additionalProperties":false,"properties":{
                    "session":{"type":"string"},"session_instance":{"type":"string"},
                    "action_id":{"type":"string"},"text":{"type":"string"}
                },"required":["session","session_instance","action_id","text"]}
            },{
                "name":"swarm_read","description":"Read the exact qualified native worker result for the selected session incarnation.",
                "inputSchema":{"type":"object","additionalProperties":false,"properties":{
                    "session":{"type":"string"},"session_instance":{"type":"string"},
                    "limit":{"type":"integer","minimum":1,"maximum":4096},"source":{"type":"string"},"job_id":{"type":"string"},"attempt_id":{"type":"string"},"native_turn_id":{"type":"string"}
                },"required":["session","session_instance"]}
            }]}}),
            Some("tools/call") => {
                let params = &request["params"];
                let reply = if matches!(
                    params["name"].as_str(),
                    Some(
                        "publish"
                            | "swarm_read_note"
                            | "swarm_reply"
                            | "swarm_read_attachment"
                            | "swarm_mailbox"
                            | "swarm_create"
                            | "swarm_status"
                            | "swarm_list"
                            | "swarm_read"
                            | "swarm_send"
                    )
                ) && (params["name"] != "swarm_mailbox" || late_mail())
                    && params["arguments"].is_object()
                    && params["_meta"].is_object()
                {
                    let call = json!({"version":1,"conversation_id":conversation,"session_id":session,
                        "call":{"name":params["name"],"arguments":params["arguments"],"meta":params["_meta"]}});
                    bridge_call(socket, &credential, &call)
                } else {
                    Err(refusal("unsupported or unproved manager tool call"))
                };
                match reply {
                    Ok(reply) => {
                        json!({"result":{"content":[{"type":"text","text":reply.to_string()}]}})
                    }
                    Err(_) => {
                        json!({"result":{"isError":true,"content":[{"type":"text","text":"Manager request was not confirmed."}]}})
                    }
                }
            }
            Some("ping") => json!({"result":{}}),
            _ => json!({"error":{"code":-32601,"message":"Method not found"}}),
        };
        let mut response = response;
        if !late_mail()
            && let Some(tools) = response["result"]["tools"].as_array_mut()
        {
            tools.retain(|tool| tool["name"] != "swarm_mailbox");
        }
        if request["method"] == "tools/list"
            && std::env::var("SWARM_MANAGER_VM_CLI").as_deref() == Ok("1")
            && let Some(tools) = response["result"]["tools"].as_array_mut()
        {
            tools.retain(|tool| {
                !matches!(
                    tool["name"].as_str(),
                    Some(
                        "swarm_create"
                            | "swarm_status"
                            | "swarm_list"
                            | "swarm_read"
                            | "swarm_send"
                    )
                )
            });
        }
        response["jsonrpc"] = json!("2.0");
        response["id"] = id.clone();
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

pub(crate) fn read_credential(auth: &Path) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(auth)?;
    let meta = file.metadata()?;
    // SAFETY: geteuid takes no arguments.
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(refusal("manager bridge credential lacks owner custody"));
    }
    let mut contents = String::new();
    file.take(65).read_to_string(&mut contents)?;
    if contents.len() != 64
        || !contents
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(refusal("manager bridge credential is invalid"));
    }
    Ok(contents)
}

pub(crate) fn proposal_key(credential: &str, instance: &str) -> String {
    crate::supervisor::mail::proof(credential, &format!("mailbox-proposal-v1/{instance}"))
}

pub(crate) fn mailbox_cli(args: &[String]) -> u8 {
    fn run(args: &[String]) -> io::Result<()> {
        let (action, session, operation) = match args
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice()
        {
            ["request", "--session", session] => {
                ("request", *session, crate::ipc::spawn::new_id()?)
            }
            ["request", "--session", session, "--operation-id", id] => {
                ("request", *session, id.to_string())
            }
            ["status", "--operation-id", id] => ("status", "", id.to_string()),
            _ => {
                return Err(refusal(
                    "usage: swarm mailbox request --session FULL_SESSION [--operation-id ID] | status --operation-id ID",
                ));
            }
        };
        if operation.len() > 100
            || !operation
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b':')
        {
            return Err(refusal("invalid mailbox operation ID"));
        }
        let socket = std::env::var_os("SWARM_MAILBOX_REQUEST_SOCKET").ok_or_else(|| {
            refusal("mailbox requests require a link-capable personal VM dispatcher shell")
        })?;
        let key = std::env::var("SWARM_MAILBOX_REQUEST_PROOF")
            .map_err(|_| refusal("mailbox proposal credential unavailable"))?;
        eprintln!("operation_id={operation}");
        let call = json!({"action":action,"session":session,"operation":operation});
        let result = bridge_rpc(Path::new(&socket), &key, &call, "/manager/mailbox")?;
        if result["operation"] != operation {
            return Err(refusal(
                "uncorrelated mailbox receipt; check status with the same operation ID",
            ));
        }
        if matches!(result["state"].as_str(), Some("refused" | "unconfirmed")) {
            return Err(refusal(crate::ipc::field(&result, "reason")));
        }
        println!("{result}");
        Ok(())
    }
    match run(args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("mailbox: {err}");
            1
        }
    }
}

fn bridge_call(socket: &Path, credential: &str, call: &Value) -> io::Result<Value> {
    bridge_rpc(socket, credential, call, "/manager/call")
}

fn bridge_rpc(socket: &Path, credential: &str, call: &Value, path: &str) -> io::Result<Value> {
    let meta = fs::symlink_metadata(socket)?;
    // SAFETY: geteuid takes no arguments.
    if !meta.file_type().is_socket()
        || meta.nlink() != 1
        || meta.mode() & 0o777 != 0o600
        || meta.uid() != unsafe { libc::geteuid() }
    {
        return Err(refusal("manager socket lacks owner custody"));
    }
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let body = serde_json::to_vec(call)?;
    if body.len() > 8192 {
        return Err(refusal("manager tool body too large"));
    }
    let mut headers = String::new();
    write!(&mut headers,"POST {path} HTTP/1.0\r\nHost: voice\r\nAuthorization: Bearer {credential}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",body.len()).unwrap();
    stream.write_all(headers.as_bytes())?;
    stream.write_all(&body)?;
    let mut output = Vec::new();
    DeadlineReader(
        &stream,
        Instant::now()
            + if path == "/manager/mailbox" {
                Duration::from_secs(15)
            } else {
                response_budget(call)
            },
    )
    .take((BRIDGE_RESPONSE_LIMIT + 1) as u64)
    .read_to_end(&mut output)?;
    let separator = output
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .ok_or_else(|| refusal("manager bridge response is incomplete"))?;
    if output.len() > BRIDGE_RESPONSE_LIMIT
        || !(output.starts_with(b"HTTP/1.0 200 ") || output.starts_with(b"HTTP/1.1 200 "))
    {
        return Err(refusal("manager bridge rejected the tool call"));
    }
    let result: Value = serde_json::from_slice(&output[separator + 4..])?;
    if !result["data"].is_object() || !result["error"].is_null() {
        return Err(refusal("manager bridge did not acknowledge the tool call"));
    }
    Ok(result["data"].clone())
}

fn late_mail() -> bool {
    std::env::var("SWARM_MANAGER_LATE_MAIL").as_deref() == Ok("1")
}

fn response_budget(request: &Value) -> Duration {
    let call = &request["call"];
    if call["name"] == "swarm_mailbox" {
        return Duration::from_secs(15);
    }
    if call["name"] == "swarm_create"
        && let Some(agent @ ("codex" | "claude")) = call["arguments"]["agent"].as_str()
    {
        return crate::ipc::launch_timeout(agent) + Duration::from_secs(2);
    }
    Duration::from_secs(5)
}

fn refusal(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::runtime;
    use std::io::BufReader;
    use std::os::unix::fs::symlink;

    #[test]
    fn enrolled_create_has_time_to_finish_launching() {
        let mut request = json!({"version":1,"conversation_id":"discord-teammate-dt_fixture",
            "session_id":"local","call":{"name":"swarm_create","arguments":{"agent":"codex"},
            "meta":{"threadId":"native","callId":"observed"}}});
        assert_eq!(response_budget(&request), Duration::from_secs(102));
        request["call"]["arguments"]["agent"] = json!("claude");
        assert_eq!(response_budget(&request), Duration::from_secs(12));
        request["call"]["arguments"]["agent"] = json!("codex");
        request["call"]["name"] = json!("swarm_status");
        assert_eq!(response_budget(&request), Duration::from_secs(5));
    }

    #[test]
    fn private_bridge_preserves_exact_call_coordinates_and_refuses_replaced_socket() {
        let dir =
            crate::test_temp::root().join(format!("mcp-{}", &runtime::random_id().unwrap()[..12]));
        runtime::private_dir(&dir).unwrap();
        let socket = dir.join("bridge.sock");
        let listener = runtime::bind(&socket).unwrap();
        let credential = "a".repeat(64);
        let call = json!({"version":1,"conversation_id":"discord-teammate-dt_fixture","session_id":"local",
            "call":{"name":"publish","arguments":{"text":"scoped reply"},
                "meta":{"threadId":"native","callId":"observed"}}});
        let expected_call = call.clone();
        let expected_auth = format!("Authorization: Bearer {credential}\r\n");
        let server = std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut read = BufReader::new(&mut peer);
            let mut first = String::new();
            read.read_line(&mut first).unwrap();
            assert_eq!(first, "POST /manager/call HTTP/1.0\r\n");
            let mut length = 0;
            let mut authorised = false;
            loop {
                let mut header = String::new();
                assert!(read.read_line(&mut header).unwrap() > 0);
                if header == "\r\n" {
                    break;
                }
                if let Some(n) = header.strip_prefix("Content-Length: ") {
                    length = n.trim().parse().unwrap();
                }
                authorised |= header == expected_auth;
            }
            assert!(authorised);
            let mut bytes = vec![0; length];
            read.read_exact(&mut bytes).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                expected_call
            );
            peer.write_all(
                b"HTTP/1.0 200 OK\r\nContent-Length: 26\r\n\r\n{\"data\":{\"state\":\"queued\"}}",
            )
            .unwrap();
        });
        assert_eq!(
            bridge_call(&socket, &credential, &call).unwrap(),
            json!({"state":"queued"})
        );
        server.join().unwrap();
        fs::remove_file(&socket).unwrap();
        symlink(dir.join("missing.sock"), &socket).unwrap();
        assert!(bridge_call(&socket, &credential, &call).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
