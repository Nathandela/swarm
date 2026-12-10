//! The carry's process control on a real host.
use super::{Entry, Host};
use crate::ipc::{self, Client, field};
use crate::supervisor::runtime;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// How long running turns may finish before their sessions are stopped anyway.
const IDLE_WAIT: Duration = Duration::from_secs(300);
const EXIT_WAIT: Duration = Duration::from_secs(90);
const CONNECTOR: &str = "swarm-discord.service";
const CAPS: &[&str] = &["external-resume", "claude-external-resume-v1"];

fn dial() -> io::Result<Client> {
    Client::dial(&ipc::socket_path()?, CAPS)
}

fn running(row: &Value) -> bool {
    row["status"]["Process"] == "running"
}

fn rows(client: &mut Client) -> io::Result<BTreeMap<String, Value>> {
    Ok(client
        .sessions()?
        .into_iter()
        .map(|row| (field(&row, "id").to_owned(), row))
        .collect())
}

/// Records every running session, or `None` when no daemon answers.
pub(super) fn snapshot() -> io::Result<Option<Vec<Entry>>> {
    let mut client = match dial() {
        Ok(client) => client,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let caller = std::env::var("SWARM_SESSION_ID").unwrap_or_default();
    let state = ipc::state_path()?.join("rust-v1");
    let mut entries = Vec::new();
    for row in rows(&mut client)?.into_values().filter(running) {
        let id = field(&row, "id").to_owned();
        let local = id.rsplit('/').next().unwrap_or_default();
        let dir = state.join(local);
        let meta = runtime::read_json(&dir.join("session.json")).unwrap_or(Value::Null);
        let observed = runtime::read_json(&dir.join("observation.json")).unwrap_or(Value::Null);
        let agent = field(&row, "agent").to_owned();
        let cwd = field(&row, "cwd").to_owned();
        let conversation = field(&observed, "conversation_id").to_owned();
        let env = match meta["maintenance_env"].as_array() {
            Some(env) => env
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect(),
            None => crate::environment::reliable(
                &agent,
                std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
            ),
        };
        let fresh = match agent.as_str() {
            "codex" => conversation.is_empty(),
            "claude" => {
                conversation.is_empty()
                    || crate::providers::claude::transcript(
                        Path::new(field(&meta["claude_profile"], "home")),
                        Path::new(&cwd),
                        &conversation,
                    )
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            }
            _ => false,
        };
        entries.push(Entry {
            caller: !caller.is_empty() && (id == caller || local == caller),
            manager: field(&row, "role") == "manager",
            name: field(&row, "name").into(),
            tag: field(&row, "tag").into(),
            cols: meta["cols"].as_u64().unwrap_or(120),
            rows: meta["rows"].as_u64().unwrap_or(40),
            sandbox: field(&meta["codex_options"], "sandbox").into(),
            id,
            agent,
            cwd,
            env,
            conversation,
            fresh,
            ..Entry::default()
        });
    }
    Ok(Some(entries))
}

/// Runs `swarm upgrade carry` in its own session and, under a systemd user manager, its
/// own scope, so neither the caller's exit nor its unit stop ends the carry or the daemon
/// it starts.
pub(super) fn spawn_worker(root: &Path, exe: &Path) -> io::Result<Child> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join("carry.log"))?;
    let scoped = cfg!(target_os = "linux")
        && user_systemd("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
    worker_command(exe, scoped)
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
}

/// The daemon the worker starts inherits its scope and session, so it outlives the
/// worker, the calling shell and any oneshot or transient unit the caller ran in.
fn worker_command(exe: &Path, scoped: bool) -> Command {
    let mut cmd = if scoped {
        let mut cmd = user_systemd("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(exe);
        cmd
    } else {
        Command::new(exe)
    };
    cmd.args(["upgrade", "carry"]).stdin(Stdio::null());
    // SAFETY: setsid is async-signal-safe and uses no inherited Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    cmd
}

/// A systemd user command. Agent environments often lack the bus address.
fn user_systemd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
        cmd.env("XDG_RUNTIME_DIR", format!("/run/user/{}", runtime::uid()));
    }
    cmd.stdin(Stdio::null());
    cmd
}

fn systemctl(op: &str) -> io::Result<bool> {
    Ok(user_systemd("systemctl")
        .args(["--user", op, "--quiet", CONNECTOR])
        .status()?
        .success())
}

pub(super) struct Live {
    pub root: PathBuf,
    pub exe: PathBuf,
}

impl Live {
    fn kill(client: &mut Client, entry: &mut Entry, busy: bool) -> io::Result<()> {
        eprintln!("carry: stopping {} ({})", entry.name, entry.id);
        client.request("kill", Some(&entry.id), "ok")?;
        entry.stopped = true;
        entry.busy = busy;
        Ok(())
    }
}

impl Host for Live {
    fn stop_connector(&mut self) -> io::Result<bool> {
        // Only the connector this installation launches; another prefix keeps its own.
        let launcher = self.root.join("swarm");
        let ours = user_systemd("systemctl")
            .args(["--user", "show", "--property=ExecStart", CONNECTOR])
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .contains(&format!("path={} ", launcher.display()))
            });
        if !cfg!(target_os = "linux") || !ours || !systemctl("is-active").unwrap_or(false) {
            return Ok(false);
        }
        if !systemctl("stop")? {
            return Err(io::Error::other("could not stop the Discord connector"));
        }
        Ok(true)
    }

    fn stop(&mut self, sessions: &mut [Entry]) -> io::Result<()> {
        let mut client = dial()?;
        let deadline = Instant::now() + IDLE_WAIT;
        // Idle sessions stop at once; running turns get until the deadline. The caller
        // runs this upgrade, so it stops last without waiting.
        loop {
            let live = rows(&mut client)?;
            let mut waiting = false;
            for entry in sessions.iter_mut().filter(|e| !e.stopped && !e.caller) {
                let Some(row) = live.get(&entry.id).filter(|row| running(row)) else {
                    entry.stopped = true;
                    continue;
                };
                // An unknown turn (a session that never ran one) is not waited for.
                let working = row["status"]["Turn"] == "active";
                if working && Instant::now() < deadline {
                    waiting = true;
                } else {
                    Self::kill(&mut client, entry, working)?;
                }
            }
            if !waiting {
                break;
            }
            sleep(Duration::from_secs(2));
        }
        let live = rows(&mut client)?;
        for entry in sessions.iter_mut().filter(|e| !e.stopped) {
            if live.get(&entry.id).is_some_and(running) {
                Self::kill(&mut client, entry, true)?;
            } else {
                entry.stopped = true;
            }
        }
        let deadline = Instant::now() + EXIT_WAIT;
        while rows(&mut client)?
            .iter()
            .any(|(id, row)| running(row) && sessions.iter().any(|e| &e.id == id))
        {
            if Instant::now() >= deadline {
                return Err(io::Error::other("sessions did not stop"));
            }
            sleep(Duration::from_secs(1));
        }
        Ok(())
    }

    fn switch(&mut self, step: &str) -> io::Result<()> {
        close_boards(&self.root.join("writers.lock"));
        crate::bootstrap::stop()?;
        let options = super::super::Options {
            step,
            dist: None,
            json: true,
            allow_downgrade: false,
            check_media: false,
            carry: false,
            dry_run: false,
        };
        // A schedule tick or a closing board can hold the shared lease for a moment.
        let mut attempt = 0;
        loop {
            match super::super::transaction(&self.root, &self.exe, &options) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && attempt < 10 => {
                    attempt += 1;
                    sleep(Duration::from_secs(3));
                }
                Err(e) => return Err(e),
                Ok(_) => break,
            }
        }
        let receipt = runtime::read_json(&self.root.join("upgrade.json"))?;
        match field(&receipt, "outcome") {
            "activated" | "rolled-back" => Ok(()),
            outcome => Err(io::Error::other(format!(
                "{outcome}: {}",
                field(&receipt, "detail")
            ))),
        }
    }

    fn start(&mut self, connector: bool) -> io::Result<()> {
        crate::bootstrap::start_saved(&self.root.join("swarm"))?;
        if connector && !systemctl("start")? {
            return Err(io::Error::other("could not start the Discord connector"));
        }
        Ok(())
    }

    fn launch(&mut self, entry: &Entry, options: Value) -> io::Result<String> {
        let reply = dial()?.exchange(
            json!({"op":"launch","launch":{
                "agent":entry.agent,"name":entry.name,"cwd":entry.cwd,"env":entry.env,
                "cols":entry.cols,"rows":entry.rows,"options":options,
            }}),
            "launch",
            ipc::launch_timeout(&entry.agent),
        )?;
        let id = field(&reply["session"], "id");
        if id.is_empty() {
            return Err(io::Error::other("launch returned no session"));
        }
        eprintln!("carry: relaunched {} ({}) as {id}", entry.name, entry.id);
        Ok(id.into())
    }

    fn set_tag(&mut self, session: &str, tag: &str) -> io::Result<()> {
        dial()?
            .request_body(json!({"op":"set_tag","session_id":session,"tag":tag}), "ok")
            .map(drop)
    }

    fn running(&mut self, entry: &Entry) -> io::Result<Option<String>> {
        let mut client = match dial() {
            Ok(client) => client,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let state = ipc::state_path()?.join("rust-v1");
        Ok(rows(&mut client)?
            .into_values()
            .filter(running)
            .find_map(|row| {
                let id = field(&row, "id");
                let local = id.rsplit('/').next().unwrap_or_default();
                let conversation = runtime::read_json(&state.join(local).join("observation.json"))
                    .map(|seen| field(&seen, "conversation_id").to_owned())
                    .unwrap_or_default();
                (id == entry.id
                    || id == entry.session
                    || !entry.conversation.is_empty() && conversation == entry.conversation)
                    .then(|| id.to_owned())
            }))
    }

    fn nudge(&mut self, session: &str, text: &str) -> io::Result<()> {
        // Input sent before the provider is ready would be lost.
        let mut client = dial()?;
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline
            && rows(&mut client)?
                .get(session)
                .is_none_or(|row| row["status"]["Turn"] != "idle")
        {
            sleep(Duration::from_secs(2));
        }
        client
            .request_body(
                json!({"op":"send_input","session_id":session,"send_input":{"text":text,"submit":true}}),
                "ok",
            )
            .map(drop)
    }
}

/// Asks open boards to exit: they hold the shared lease and would restart the old daemon.
fn close_boards(lease: &Path) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let Ok(lease) = fs::canonicalize(lease) else {
        return;
    };
    let Ok(processes) = fs::read_dir("/proc") else {
        return;
    };
    for process in processes.flatten() {
        let Some(pid) = process
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i32>().ok())
        else {
            continue;
        };
        let board = fs::read(process.path().join("cmdline"))
            .is_ok_and(|cmd| cmd.split(|b| *b == 0).filter(|a| !a.is_empty()).count() == 1);
        let holds = fs::read_dir(process.path().join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| fs::read_link(fd.path()).is_ok_and(|target| target == lease))
        });
        if board && holds {
            eprintln!("carry: closing board {pid}");
            // SAFETY: kill sends a signal to a process of this user.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_carry_worker_runs_in_its_own_scope_when_a_user_manager_exists() {
        let exe = Path::new("/install/releases/1.0.13-x/swarm");
        let scoped = worker_command(exe, true);
        assert_eq!(scoped.get_program(), "systemd-run");
        assert_eq!(
            scoped.get_args().collect::<Vec<_>>(),
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "/install/releases/1.0.13-x/swarm",
                "upgrade",
                "carry"
            ]
        );
        let plain = worker_command(exe, false);
        assert_eq!(plain.get_program(), exe);
        assert_eq!(plain.get_args().collect::<Vec<_>>(), ["upgrade", "carry"]);
    }
}
