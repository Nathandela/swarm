//! Private transport for the pinned DAVE helper. No media or credentials leave this module's pipes.
use super::call_floor::MAX_FRAME_AGE;
use super::call_helper::Helper;
use super::config::{invalid, snowflake};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const MAX_LINE: usize = 8192;
const PCM_ENCODED: usize = 1280;

pub(super) struct Media {
    child: Child,
    pipe: UnixStream,
    buffered: Vec<u8>,
    buffered_at: Instant,
    last_empty: Instant,
    guild: String,
    room: String,
    speakers: Vec<String>,
    bot: String,
    state: Option<Value>,
    server: Option<Value>,
    joined: bool,
    ready: bool,
    input_gaps: bool,
}

pub(super) enum Event {
    Join,
    Ready,
    InputGap,
    Audio { speaker: String, pcm: String },
}

impl Media {
    pub(super) fn start(
        helper: &Helper,
        guild: &str,
        room: &str,
        bot: &str,
        speakers: Vec<String>,
        input_gaps: bool,
    ) -> io::Result<Self> {
        if ![guild, room, bot].into_iter().all(snowflake)
            || !(1..=16).contains(&speakers.len())
            || input_gaps && speakers.len() != 1
            || speakers.iter().enumerate().any(|(i, speaker)| {
                !snowflake(speaker) || speaker == bot || speakers[..i].contains(speaker)
            })
        {
            return Err(invalid("invalid call helper scope"));
        }
        let (pipe, child_pipe) = UnixStream::pair()?;
        pipe.set_write_timeout(Some(Duration::from_millis(50)))?;
        let stdin: OwnedFd = child_pipe.try_clone()?.into();
        let stdout: OwnedFd = child_pipe.into();
        let child = helper
            .command()?
            .env_clear()
            .process_group(0)
            .stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| invalid("could not start call helper"))?;
        let mut media = Self {
            child,
            pipe,
            buffered: Vec::new(),
            buffered_at: Instant::now(),
            last_empty: Instant::now(),
            guild: guild.into(),
            room: room.into(),
            speakers,
            bot: bot.into(),
            state: None,
            server: None,
            joined: false,
            ready: false,
            input_gaps,
        };
        let mut start = json!({"type":"start", "guildId":guild, "channelId":room,
            "botId":bot, "speakers":media.speakers});
        if input_gaps {
            start["inputGaps"] = json!(true);
        }
        media.send(start)?;
        Ok(media)
    }

    fn send(&mut self, value: Value) -> io::Result<()> {
        let mut line = serde_json::to_vec(&value)?;
        if line.len() > MAX_LINE {
            return Err(invalid("call helper command exceeds pipe limit"));
        }
        line.push(b'\n');
        match self.pipe.write(&line) {
            Ok(written) if written == line.len() => Ok(()),
            _ => Err(invalid("call helper pipe write failed")),
        }
    }

    pub(super) fn play(&mut self, pcm: &str) -> io::Result<()> {
        if !self.ready || pcm.len() != PCM_ENCODED {
            return Err(invalid("call playback is outside the ready media session"));
        }
        self.send(json!({"type":"play", "pcm":pcm}))
    }

    pub(super) fn silence(&mut self) -> io::Result<()> {
        self.send(json!({"type":"clear"}))
    }

    // An incomplete event may be a terminal fault. Only grant after a clean drain.
    pub(super) fn can_authorize(&self) -> bool {
        self.ready
            && self.buffered.is_empty()
            && self.last_empty.elapsed() <= MAX_FRAME_AGE
            && matches!(
                crate::supervisor::runtime::child_exited(&self.child),
                Ok(false)
            )
    }

    pub(super) fn gateway(&mut self, event: &Value) -> io::Result<()> {
        let data = &event["d"];
        if !self.joined || data["guild_id"] != self.guild {
            return Err(invalid("voice dispatch is outside the pending join"));
        }
        let (kind, slot, payload) = match event["t"].as_str() {
            Some("VOICE_STATE_UPDATE")
                if data["user_id"] == self.bot
                    && data["channel_id"] == self.room
                    && ["self_mute", "self_deaf", "mute", "deaf", "suppress"]
                        .into_iter()
                        .all(|key| data[key] == false)
                    && credential(&data["session_id"]) =>
            {
                (
                    "voice_state",
                    &mut self.state,
                    json!({
                        "guild_id": self.guild, "user_id": self.bot, "channel_id": self.room,
                        "self_mute": false, "self_deaf": false, "mute": false, "deaf": false,
                        "session_id": data["session_id"],
                    }),
                )
            }
            Some("VOICE_SERVER_UPDATE")
                if credential(&data["token"]) && endpoint(&data["endpoint"]) =>
            {
                (
                    "voice_server",
                    &mut self.server,
                    json!({
                        "guild_id": self.guild, "endpoint": data["endpoint"], "token": data["token"],
                    }),
                )
            }
            _ => return Err(invalid("invalid Discord voice session material")),
        };
        if let Some(old) = slot {
            return if *old == payload {
                Ok(())
            } else {
                Err(invalid("Discord voice session material changed"))
            };
        }
        *slot = Some(payload.clone());
        self.send(json!({"type":kind, "data":payload}))
    }

    pub(super) fn poll(&mut self) -> io::Result<Option<Event>> {
        let exited = crate::supervisor::runtime::child_exited(&self.child)?;
        // A terminating helper can queue audio before its final rekey fault.
        for _ in 0..32 {
            let Some((event, received_at)) = self.read_event(exited)? else {
                if exited {
                    continue;
                }
                return Ok(None);
            };
            if event["type"] == "fault" {
                return Err(helper_fault(&event["code"], self.ready));
            }
            if !exited {
                let event = self.validate(event)?;
                if matches!(event, Event::Audio { .. }) && received_at.elapsed() > MAX_FRAME_AGE {
                    if self.input_gaps {
                        return Ok(Some(Event::InputGap));
                    }
                    return Err(invalid("stale call helper audio"));
                }
                return Ok(Some(event));
            }
            if !self.ready {
                break;
            }
        }
        Err(invalid("call helper exited"))
    }

    fn read_event(&mut self, exited: bool) -> io::Result<Option<(Value, Instant)>> {
        let previous = self.buffered.len();
        let now = Instant::now();
        if !self.buffered.contains(&b'\n') {
            let mut chunk = [0_u8; MAX_LINE + 1];
            // MSG_DONTWAIT leaves the separate bounded write behavior intact.
            use std::os::fd::AsRawFd;
            let n = unsafe {
                libc::recv(
                    self.pipe.as_raw_fd(),
                    chunk.as_mut_ptr().cast(),
                    chunk.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                return if exited {
                    Err(invalid("call helper exited"))
                } else if err.kind() == io::ErrorKind::WouldBlock {
                    self.last_empty = now;
                    Ok(None)
                } else {
                    Err(invalid("call helper pipe read failed"))
                };
            }
            if n == 0 {
                return Err(invalid(if exited {
                    "call helper exited"
                } else {
                    "call helper pipe closed"
                }));
            }
            // A complete line may have waited in the kernel throughout a Gateway stall.
            // Its earliest possible arrival is the last confirmed empty read.
            if previous == 0 {
                self.buffered_at = self.last_empty;
            }
            self.buffered.extend_from_slice(&chunk[..n as usize]);
        }
        let split = self.buffered.iter().position(|&b| b == b'\n');
        if split.unwrap_or(self.buffered.len()) > MAX_LINE {
            return Err(invalid("call helper event exceeds pipe limit"));
        }
        let Some(split) = split else {
            return Ok(None);
        };
        let event: Value = serde_json::from_slice(&self.buffered[..split])
            .map_err(|_| invalid("invalid call helper event"))?;
        let received_at = self.buffered_at;
        self.buffered.drain(..=split);
        // A split line keeps its first byte's age. Its suffix belongs to the newer read.
        if split >= previous {
            self.buffered_at = self.last_empty;
        }
        Ok(Some((event, received_at)))
    }

    fn validate(&mut self, event: Value) -> io::Result<Event> {
        match event["type"].as_str() {
            Some("gateway")
                if !self.joined
                    && event["data"]["op"] == 4
                    && event["data"]["d"]["guild_id"] == self.guild
                    && event["data"]["d"]["channel_id"] == self.room
                    && event["data"]["d"]["self_mute"] == false
                    && event["data"]["d"]["self_deaf"] == false =>
            {
                self.joined = true;
                Ok(Event::Join)
            }
            Some("ready")
                if self.joined && self.state.is_some() && self.server.is_some() && !self.ready =>
            {
                self.ready = true;
                Ok(Event::Ready)
            }
            Some("input_gap")
                if self.ready
                    && self.input_gaps
                    && matches!(
                        event["code"].as_str(),
                        Some("receive_stale" | "receive_discontinuity")
                    ) =>
            {
                Ok(Event::InputGap)
            }
            Some("audio") if self.ready => {
                let speaker = event["userId"].as_str().unwrap_or_default();
                let pcm = event["pcm"].as_str().unwrap_or_default();
                if !self.speakers.iter().any(|id| id == speaker)
                    || pcm.len() != PCM_ENCODED
                    || !pcm
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
                {
                    return Err(invalid("call helper returned unscoped audio"));
                }
                Ok(Event::Audio {
                    speaker: speaker.into(),
                    pcm: pcm.into(),
                })
            }
            _ => Err(invalid("invalid call helper event order or scope")),
        }
    }
}

// A helper can exit before its last event is read. Only fixed diagnostic labels may reach logs.
fn helper_fault(code: &Value, ready: bool) -> io::Error {
    if ready && code == "dave_changed" {
        return io::Error::new(io::ErrorKind::ConnectionAborted, "DAVE epoch changed");
    }
    invalid(match code.as_str() {
        Some("voice_error") => "voice transport error",
        Some("voice_disconnected") => "voice disconnected",
        Some("voice_timeout") => "voice connection timeout",
        Some("dave_required") => "DAVE unavailable",
        Some("dave_roster_mismatch") => "DAVE roster mismatch",
        Some("receive_error") => "receive stream error",
        Some("receive_discontinuity") => "receive discontinuity",
        Some("receive_backlog") => "receive backlog",
        Some("receive_stale") => "stale receive frame",
        Some("speaker_rebound") => "speaker changed stream",
        Some("invalid_opus") => "invalid Opus packet",
        Some("opus_duration") => "unexpected Opus frame duration",
        Some("playback_backlog") => "playback backlog",
        Some("playback_error") => "playback error",
        Some("pipe_error" | "pipe_blocked") => "helper pipe unavailable",
        Some("helper_error") => "voice helper exception",
        _ => "call helper reported media loss",
    })
}

fn credential(value: &Value) -> bool {
    value.as_str().is_some_and(|value| {
        (1..=1024).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
    })
}

fn endpoint(value: &Value) -> bool {
    let Some(value) = value.as_str() else {
        return false;
    };
    // Discord regional servers can route by ID. Forward the complete address to the adapter.
    let (authority, route) = value
        .split_once('/')
        .map_or((value, None), |(host, id)| (host, Some(id)));
    let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        && (port == "443" && route.is_none()
            || host.to_ascii_lowercase().ends_with(".discord.media"))
        && port
            .parse::<u16>()
            .is_ok_and(|p| p != 0 && p.to_string() == port)
        && route.is_none_or(snowflake)
}

impl Drop for Media {
    fn drop(&mut self) {
        let _ = self.pipe.shutdown(std::net::Shutdown::Both);
        // The group leader remains reserved until wait(), including after exit.
        let _ = unsafe { libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn helper_diagnostics_do_not_echo_untrusted_details() {
        assert_eq!(
            helper_fault(&json!("receive_backlog"), true).to_string(),
            "receive backlog"
        );
        assert_eq!(
            helper_fault(&json!("fault with private text"), true).to_string(),
            "call helper reported media loss"
        );
        assert_ne!(
            helper_fault(&json!("dave_changed"), false).kind(),
            io::ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn voice_server_accepts_a_single_discord_route_without_url_syntax() {
        for address in [
            "voice.invalid",
            "example.invalid:443",
            "sweetwater-12345.discord.media:2048",
            "weu.discord.media:443/1234567890123456789",
            "weu.discord.media/1234567890123456789",
        ] {
            assert!(endpoint(&json!(address)), "{address}");
        }
        for address in [
            "wss://weu.discord.media:443/123",
            "voice.invalid/123",
            "voice.invalid:2048",
            "bad@weu.discord.media:443/123",
            "weu.discord.media:0/123",
            "weu.discord.media:65536/123",
            "weu.discord.media:443/",
            "weu.discord.media:443/0",
            "weu.discord.media:443/18446744073709551616",
            "weu.discord.media:443/123/456",
            "weu.discord.media:443/../123",
            "weu.discord.media:443/123?v=8",
            "weu.discord.media:443/123#x",
        ] {
            assert!(!endpoint(&json!(address)), "{address}");
        }
    }

    fn wait(media: &mut Media) -> io::Result<Event> {
        let limit = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(event) = media.poll()? {
                return Ok(event);
            }
            assert!(Instant::now() < limit, "helper did not emit an event");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn stale_buffered_audio_cannot_become_a_fresh_turn() {
        let root = std::env::temp_dir().join(crate::supervisor::runtime::random_id().unwrap());
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let helper = root.join("helper");
        fs::write(&helper, "read -r start\nread -r stop\n").unwrap();
        let mut media = Media::start(
            &Helper::Fixture(helper),
            "1",
            "2",
            "3",
            vec!["4".into()],
            false,
        )
        .unwrap();
        media.ready = true;
        media.buffered =
            serde_json::to_vec(&json!({"type":"audio","userId":"4","pcm":"A".repeat(PCM_ENCODED)}))
                .unwrap();
        media.buffered.push(b'\n');
        let frame = media.buffered.clone();
        media.buffered_at = Instant::now() - Duration::from_millis(140);
        assert!(matches!(media.poll(), Err(e) if e.to_string() == "stale call helper audio"));
        let gap = json!({"type":"input_gap","code":"receive_discontinuity"});
        assert!(media.validate(gap.clone()).is_err());
        media.input_gaps = true;
        assert!(matches!(media.validate(gap), Ok(Event::InputGap)));
        assert!(
            media
                .validate(json!({"type":"input_gap","code":"unknown"}))
                .is_err()
        );
        media.buffered = frame;
        media.buffered_at = Instant::now() - Duration::from_millis(140);
        assert!(matches!(media.poll(), Ok(Some(Event::InputGap))));
        media.ready = false;
        assert!(
            media
                .validate(json!({"type":"input_gap","code":"receive_stale"}))
                .is_err()
        );
        drop(media);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn complete_audio_waiting_in_the_kernel_is_not_retimestamped_on_poll() {
        let root = crate::test_temp::root().join(crate::supervisor::runtime::random_id().unwrap());
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let helper = root.join("helper");
        let frame = json!({"type":"audio","userId":"4","pcm":"A".repeat(PCM_ENCODED)});
        fs::write(
            &helper,
            format!(
                r#"read -r start
read -r trigger
printf '%s\n' '{frame}'
: > "$0.written"
read -r stop
"#
            ),
        )
        .unwrap();
        let mut media = Media::start(
            &Helper::Fixture(helper.clone()),
            "1",
            "2",
            "3",
            vec!["4".into()],
            false,
        )
        .unwrap();
        media.ready = true;
        assert!(media.poll().unwrap().is_none());
        media.silence().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !helper.with_extension("written").exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(media.buffered.is_empty());
        std::thread::sleep(MAX_FRAME_AGE + Duration::from_millis(5));
        assert!(!media.can_authorize());
        assert!(matches!(media.poll(), Err(e) if e.to_string() == "stale call helper audio"));
        drop(media);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rekey_fault_survives_the_helpers_immediate_exit() {
        let dir = std::env::temp_dir().join(format!(
            "swarm-rekey-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&dir).unwrap();
        let helper = dir.join("helper");
        let script = r#"#!/bin/sh
read -r start
printf '%s
' '{"type":"gateway","data":{"op":4,"d":{"guild_id":"1","channel_id":"2","self_deaf":false,"self_mute":false}}}'
read -r state
read -r server
printf '%s
' '{"type":"ready"}'
read -r clear
printf '%s\n' '{"type":"audio","userId":"4","pcm":"FRAME"}' '{"type":"fault","code":"dave_changed"}'
exit 1
"#;
        fs::write(&helper, script.replace("FRAME", &"A".repeat(PCM_ENCODED))).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let mut media = Media::start(
            &Helper::Fixture(helper),
            "1",
            "2",
            "3",
            vec!["4".into()],
            false,
        )
        .unwrap();
        assert!(matches!(wait(&mut media).unwrap(), Event::Join));
        media.gateway(&json!({"t":"VOICE_STATE_UPDATE","d":{"guild_id":"1","channel_id":"2","user_id":"3",
            "session_id":"fixture","self_mute":false,"self_deaf":false,"mute":false,"deaf":false,"suppress":false}})).unwrap();
        media.gateway(&json!({"t":"VOICE_SERVER_UPDATE","d":{"guild_id":"1","endpoint":"voice.invalid","token":"fixture"}})).unwrap();
        assert!(matches!(wait(&mut media).unwrap(), Event::Ready));
        media.silence().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !crate::supervisor::runtime::child_exited(&media.child).unwrap() {
            assert!(Instant::now() < deadline, "fixture helper did not exit");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!media.can_authorize());
        assert!(
            matches!(wait(&mut media),Err(err) if err.kind() == io::ErrorKind::ConnectionAborted)
        );
        drop(media);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "needs Node 24.17 and npm ci for the pinned bundle; uses only the private pipe"]
    fn exact_pinned_helper_runs_with_descendant_permission_removed() {
        let root = std::path::PathBuf::from(std::env::var_os("SWARM_TEST_HELPER_ROOT").unwrap());
        let node = fs::canonicalize(std::env::var_os("SWARM_TEST_HELPER_NODE").unwrap()).unwrap();
        let helper = Helper::pinned(&root.join("swarm-discord-voice"), node.clone()).unwrap();
        let mut media = Media::start(&helper, "1", "2", "3", vec!["4".into()], false).unwrap();
        assert!(matches!(wait(&mut media).unwrap(), Event::Join));
        drop(media);
        let denied = std::process::Command::new(node)
            .args(["--permission","--allow-addons","--eval",
                "try {require('node:child_process').spawn('/bin/true'); process.exit(1)} catch(e) {process.exit(e.code==='ERR_ACCESS_DENIED'?0:2)}"])
            .env_clear().output().unwrap();
        assert!(
            denied.status.success(),
            "node permitted detached process creation"
        );
    }

    #[test]
    fn reaps_group_even_after_leader_exits_with_inherited_media_pipe() {
        let dir = std::env::temp_dir().join(format!("swarm-call-group-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        let pidfile = dir.join("child");
        let script = format!(
            "#!/bin/sh\n/bin/sleep 30 &\nprintf '%s' \"$!\" > '{}'\nexit 0\n",
            pidfile.display()
        );
        fs::write(&helper, script).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let mut media = Media::start(
            &Helper::Fixture(helper),
            "1",
            "2",
            "3",
            vec!["4".into()],
            false,
        )
        .unwrap();
        assert!(matches!(wait(&mut media),Err(err) if err.to_string() == "call helper exited"));
        let pid: libc::pid_t = fs::read_to_string(pidfile).unwrap().parse().unwrap();
        drop(media);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if unsafe { libc::kill(pid, 0) } == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                break;
            }
            #[cfg(target_os = "linux")]
            if fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    stat.rsplit_once(") ")
                        .map(|(_, rest)| rest.starts_with("Z"))
                })
                == Some(true)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "helper descendant survived revocation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn process_pipe_rejects_unscoped_and_oversized_events() {
        let dir = std::env::temp_dir().join(format!("swarm-call-media-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let helper = dir.join("helper");
        let gateway = r#"{"type":"gateway","data":{"op":4,"d":{"guild_id":"1","channel_id":"2","self_deaf":false,"self_mute":false}}}"#;
        for (output, error) in [
            (
                format!(
                    "{{\"type\":\"audio\",\"userId\":\"9\",\"pcm\":\"{}\"}}",
                    "A".repeat(1280)
                ),
                "call helper returned unscoped audio",
            ),
            (
                "x".repeat(MAX_LINE + 1),
                "call helper event exceeds pipe limit",
            ),
        ] {
            fs::write(&helper, format!(
                "#!/bin/sh\nread -r start\n[ \"$start\" = '{{\"type\":\"start\",\"guildId\":\"1\",\"channelId\":\"2\",\"botId\":\"3\",\"speakers\":[\"4\"]}}' ] || exit 1\nprintf '%s\\n' '{gateway}'\nread -r first\nread -r second\nprintf '%s\\n' '{{\"type\":\"ready\"}}' \"{{\\\"type\\\":\\\"audio\\\",\\\"userId\\\":\\\"4\\\",\\\"pcm\\\":\\\"{}\\\"}}\" '{output}'\nread -r stop\n",
                "A".repeat(1280),
            )).unwrap();
            fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
            // A concurrent fixture child can hold the script open until its exec.
            let _write_fd = fs::OpenOptions::new().write(true).open(&helper).unwrap();
            let mut media = Media::start(
                &Helper::Fixture(helper.clone()),
                "1",
                "2",
                "3",
                vec!["4".into()],
                false,
            )
            .unwrap();
            assert!(matches!(wait(&mut media).unwrap(), Event::Join));
            let state = json!({"t":"VOICE_STATE_UPDATE","d":{"guild_id":"1","channel_id":"2",
                "user_id":"3","session_id":"test-session","self_mute":false,
                "self_deaf":false,"mute":false,"deaf":false,"suppress":false}});
            let server = json!({"t":"VOICE_SERVER_UPDATE","d":{"guild_id":"1",
                "endpoint":"example.invalid:443","token":"test-token"}});
            let halves = if error.contains("limit") {
                [&state, &server]
            } else {
                [&server, &state]
            };
            for event in halves {
                media.gateway(event).unwrap();
            }
            media.gateway(&state).unwrap();

            assert!(matches!(wait(&mut media).unwrap(), Event::Ready));
            assert!(
                matches!(wait(&mut media).unwrap(), Event::Audio { speaker, pcm }
                if speaker == "4" && pcm.len() == 1280)
            );
            assert!(matches!(wait(&mut media), Err(e) if e.to_string() == error));
            let pid = media.child.id();
            drop(media);
            assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
