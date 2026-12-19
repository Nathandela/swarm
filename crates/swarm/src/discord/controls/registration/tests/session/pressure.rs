//! Hold the primary writer, manager, REST source, launch callback and one read callback together.
use super::*;
use crate::discord::dispatcher::Dispatcher;
use std::{collections::BTreeMap, os::unix::net::UnixStream, sync::atomic::Ordering, sync::mpsc};
type WitnessWire = (u64, TcpStream, Value);
const LIMIT: Duration = Duration::from_secs(2);

fn simulated_supervisor(listener: UnixListener, endpoint: String) -> io::Result<UnixStream> {
    listener.set_nonblocking(true)?;
    let stop = Instant::now() + WAIT;
    loop {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < stop => {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(e) => return Err(e),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(LIMIT))?;
        let mut hello = runtime::read_control(&mut stream)?;
        assert_eq!(hello["op"], "hello");
        if !hello["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "manager-launch")
        {
            continue;
        }
        hello["endpoint_id"] = json!(endpoint);
        runtime::write_control(&mut stream, &hello)?;
        match runtime::read_control(&mut stream) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => continue, // open() verification
            Err(e) => return Err(e),
            Ok(packet) => {
                assert_eq!(packet["op"], "owner_launch_status");
                assert_eq!(packet["subject_operation_id"], "fixture-launch");
                return Ok(stream);
            }
        }
    }
}

fn answer(mut stream: TcpStream, status: u16, body: &str) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn take_wire(rx: &mpsc::Receiver<WitnessWire>, id: u64) -> (TcpStream, Value) {
    let (received, tcp, data) = rx.recv_timeout(LIMIT).expect("missing held request");
    assert_eq!(received, id);
    (tcp, data)
}

fn under_pressure(
    h: &mut Harness,
    rx: &mpsc::Receiver<WitnessWire>,
    native: &thread::JoinHandle<io::Result<()>>,
) -> io::Result<Value> {
    let state = h.controls.endpoint.state.clone();
    let voice = state.voice.clone();
    let _room = voice.setup_witness();
    let api = state.api.clone();
    let cfg = h.cfg.clone();
    let read = thread::spawn(move || api.owner_message(&cfg, "101"));
    let (http, body) = take_wire(rx, 0);
    assert_eq!(body["id"], "101");

    let base = (spawn::now_ms() - 1_420_070_400_000) << 22;
    h.dispatch(
        base + 1,
        "spawn",
        json!([{"type":3,"name":"cli","value":"codex"},
        {"type":3,"name":"prompt","value":"PRIVATE fixture, do not run"}]),
    );
    let (launch, receipt) = take_wire(rx, base + 1);
    assert!(receipt.as_str().unwrap().starts_with("Received."));
    assert_eq!(h.controls.endpoint.launch.active.load(Ordering::Acquire), 1);

    h.dispatch(base + 2, "status", json!([]));
    let (blocked, old) = take_wire(rx, base + 2);
    assert!(old.as_str().unwrap().contains("1 waiting"));
    let held = Instant::now();
    let voice_start = voice.reserve(voice.epoch(), base + 3, h.sequence, "codex")?;
    assert!(voice.current(&voice_start));
    // Make the held callback slow without putting any delay in a production code path.
    thread::sleep(Duration::from_millis(150));
    let mut awaiting = BTreeMap::new();
    for (n, verb) in ["status", "queue", "pending", "agents", "recover"]
        .into_iter()
        .enumerate()
    {
        let id = base + 4 + n as u64;
        awaiting.insert(id, (verb, Instant::now()));
        h.dispatch(id, verb, json!([]));
    }
    let stop = Instant::now();
    h.dispatch(base + 9, "hangup", json!([]));
    awaiting.insert(base + 9, ("hangup_receipt", stop));
    while voice.current(&voice_start) {
        assert!(stop.elapsed() < LIMIT);
        thread::yield_now();
    }
    let stop_us = stop.elapsed().as_micros();
    assert!(voice.superseded(&voice_start));
    let ping = Instant::now();
    h.heartbeat();
    let heartbeat_us = ping.elapsed().as_micros();
    let mut samples = json!({"hangup_fence":stop_us,"heartbeat":heartbeat_us});
    // Correlate out-of-order responses by snowflake, never by request position.
    while !awaiting.is_empty() {
        let (id, stream, text) = rx.recv_timeout(LIMIT).expect("missing callback");
        let (verb, start) = awaiting.remove(&id).expect("unknown or duplicate callback");
        let message = text.as_str().unwrap();
        assert!(verb == "hangup_receipt" || message.contains("checked <t:"));
        assert!(!message.contains("PRIVATE") && !message.contains("fixture-token"));
        assert!(
            match verb {
                "status" => message.contains("Connected") && message.contains("1 waiting"),
                "queue" => message.contains("Saved") && message.contains("cancel `"),
                "pending" =>
                    message.contains("Decisions")
                        && message.contains("3 agents need local attention"),
                "agents" =>
                    message.contains("Agents")
                        && message.contains("30")
                        && message.contains("Agent 1"),
                "recover" => message.contains("1 waiting"),
                "hangup_receipt" => message.contains("Voice stopped"),
                _ => false,
            },
            "unexpected redacted content for {verb}"
        );
        answer(stream, 204, "")?;
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(3));
        samples[verb] = json!(elapsed.as_micros());
    }
    assert!(!read.is_finished() && !native.is_finished());
    assert_eq!(h.controls.status()["missed"], 0);
    assert_eq!(h.controls.endpoint.launch.active.load(Ordering::Acquire), 1);
    let fds = fs::read_dir(if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    })?
    .count();
    let hold_us = held.elapsed().as_micros();
    answer(blocked, 204, "")?;
    // The launch is never authorized: explicitly withhold a successful acknowledgement.
    answer(launch, 503, "")?;
    answer(http, 200, &body.to_string())?;
    assert_eq!(read.join().unwrap()?.unwrap()["id"], "101");
    eventually(|| {
        h.controls.endpoint.launch.active.load(Ordering::Acquire) == 0
            && h.controls.status()["missed"] == 1
    });
    assert!(rx.try_recv().is_err());
    assert!(
        !h.bot
            .place
            .dir
            .join("rust-control-launches-v1.json")
            .exists()
    );
    Ok(
        json!({"latency_us":samples,"held_us":hold_us,"fd_sample":fds,
        "confirmed_reads":5,"callback_misses":h.controls.status()["missed"],"injected_503":1,
        "gateway_sequence":h.sequence,"control_background_threads":h.controls.workers.len()}),
    )
}

#[test]
#[ignore = "local timing witness, run scripts/verification/discord_controls.py on an idle target"]
fn integrated_stalled_manager_witness() -> io::Result<()> {
    let mut h = Harness::new()?;
    h.gateway.get_mut().set_nodelay(true)?;
    let root = &h.bot.place.dir;
    let mut inbox = Inbox::open(root, &h.cfg)?;
    inbox.enable_replies("100")?;
    let source = json!({"id":"101","type":0,"author":{"id":"233"},"channel_id":"344","content":"PRIVATE","attachments":[]});
    inbox.admit(&source)?.unwrap();
    let endpoint = crate::supervisor::endpoint(root);
    let listener = runtime::bind(&root.join("daemon.sock"))?;
    let peer = endpoint.clone();
    let supervisor = thread::spawn(move || simulated_supervisor(listener, peer));
    let dispatcher = Dispatcher::open(&h.cfg, root)?.map_err(io::Error::other)?;
    inbox.set_manager(json!({"generation":1,"manager_cli":"codex","launch_operation":"fixture-launch","launch":dispatcher.launch()}))?;
    h.controls.ready();
    h.controls.refresh(&inbox, Some(&dispatcher), true);
    let rows: Vec<_> = (1u64..=30)
        .map(|n| {
            json!({"id":format!("{endpoint}/{n:024x}"),
        "endpoint_id":endpoint,"agent":"codex","name":format!("Agent {n}"),
        "group":if n<=3 {"needs_input"} else {"working"},"status":{"Process":"running"}})
        })
        .collect();
    h.controls
        .endpoint
        .state
        .cache
        .update_roster(&endpoint, &rows);
    let lease = inbox.late_writer()?;
    let original = fs::read(root.join("rust-text-v1.json"))?;
    let (tx, rx) = mpsc::sync_channel(8);
    {
        let mut remote = h.bot.remote.lock().unwrap();
        remote.source = source;
        remote.held = Some(tx);
    }
    let cfg = h.cfg.clone();
    let api = h.controls.endpoint.state.api.clone();
    let native = thread::spawn(move || dispatcher.tick(&cfg, &mut inbox, &api));
    let blocked = supervisor.join().unwrap()?;
    let report = under_pressure(&mut h, &rx, &native)?;
    drop(blocked);
    assert!(native.join().unwrap().is_err());
    assert_eq!(
        fs::read(h.bot.place.dir.join("rust-text-v1.json"))?,
        original
    );
    drop(lease);
    assert!(h.bot.remote.lock().unwrap().notices.is_empty());
    eprintln!("DISCORD_SAMPLE {report}");
    Ok(())
}
