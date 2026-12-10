//! The carry's process control on a real host.
use super::{Entry, Host, source};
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

/// The daemon, or `None` when none answers.
fn dial_running() -> io::Result<Option<Client>> {
    match dial() {
        Ok(client) => Ok(Some(client)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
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
    let Some(mut client) = dial_running()? else {
        return Ok(None);
    };
    let caller = std::env::var("SWARM_SESSION_ID").unwrap_or_default();
    let saved = crate::environment::restore(&ipc::state_path()?).ok();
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
        let env = launch_env(&meta, &agent, saved.clone());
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
pub(super) fn spawn_worker(root: &Path, exe: &Path, op: &str) -> io::Result<Child> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join("carry.log"))?;
    let scoped = cfg!(target_os = "linux") && {
        let probe = user_systemd("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "true"])
            .output();
        let ok = probe.as_ref().is_ok_and(|out| out.status.success());
        if !ok {
            let reason = probe.map_or_else(
                |e| e.to_string(),
                |out| String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            );
            eprintln!("upgrade: systemd-run --user --scope is unavailable: {reason}");
        }
        ok
    };
    unscoped_allowed(scoped, std::env::var_os("INVOCATION_ID").is_some())?;
    let mut cmd = worker_command(exe, scoped, op);
    cmd.stdout(log.try_clone()?).stderr(log);
    spawn_scoped(cmd, scoped)
}

/// Spawns and, for a scoped command, waits until systemd moved the child into its scope;
/// a caller unit that ends earlier would still take the child with it.
fn spawn_scoped(mut cmd: Command, scoped: bool) -> io::Result<Child> {
    let own = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let child = cmd.spawn()?;
    let cgroup = format!("/proc/{}/cgroup", child.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while scoped
        && Instant::now() < deadline
        && fs::read_to_string(&cgroup).is_ok_and(|text| text == own)
    {
        sleep(Duration::from_millis(20));
    }
    Ok(child)
}

/// The daemon the worker starts inherits its scope and session, so it outlives the
/// worker, the calling shell and any oneshot or transient unit the caller ran in.
fn worker_command(exe: &Path, scoped: bool, op: &str) -> Command {
    let mut cmd = scoped_command(exe, &["upgrade", op], scoped);
    cmd.stdin(Stdio::null());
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
    fn connector(&mut self) -> io::Result<bool> {
        // Only the connector this installation launches; another prefix keeps its own.
        let launcher = self.root.join("swarm");
        let ours = user_systemd("systemctl")
            .args(["--user", "show", "--property=ExecStart", CONNECTOR])
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .contains(&format!("path={} ", launcher.display()))
            });
        Ok(cfg!(target_os = "linux") && ours && systemctl("is-active").unwrap_or(false))
    }

    fn stop_connector(&mut self) -> io::Result<()> {
        if !systemctl("stop")? {
            return Err(io::Error::other("could not stop the Discord connector"));
        }
        Ok(())
    }

    fn stop(&mut self, sessions: &mut Vec<Entry>) -> io::Result<()> {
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
                let busy = working(row, entry);
                if busy && Instant::now() < deadline {
                    waiting = true;
                } else {
                    Self::kill(&mut client, entry, busy)?;
                }
            }
            if !waiting {
                break;
            }
            sleep(Duration::from_secs(2));
        }
        // Sessions launched during the wait are carried too.
        if let Some(found) = snapshot()? {
            include(sessions, found);
        }
        let live = rows(&mut client)?;
        for entry in sessions.iter_mut().filter(|e| !e.stopped) {
            match live.get(&entry.id).filter(|row| running(row)) {
                Some(row) => {
                    let busy = entry.caller || working(row, entry);
                    Self::kill(&mut client, entry, busy)?;
                }
                None => entry.stopped = true,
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

    fn switch(&mut self, step: &str, from: &str) -> io::Result<()> {
        if super::super::already_switched(&self.root, from)? {
            eprintln!("carry: the release already switched from {from}");
            return Ok(());
        }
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

    fn start(&mut self) -> io::Result<()> {
        crate::bootstrap::start_saved(&self.root.join("swarm"))
    }

    fn start_connector(&mut self) -> io::Result<()> {
        if !systemctl("start")? {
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
        let Some(mut client) = dial_running()? else {
            return Ok(None);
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
                same_agent(&row, &conversation, entry).then(|| id.to_owned())
            }))
    }

    fn ended(&mut self, session: &str) -> io::Result<Option<String>> {
        let Some(mut client) = dial_running()? else {
            return Ok(None);
        };
        if !rows(&mut client)?.contains_key(session) {
            return Ok(Some("deleted after the carry".into()));
        }
        // A crash or reboot leaves no exit record; an owner stop or a provider exit does.
        let local = session.rsplit('/').next().unwrap_or_default();
        let exit = ipc::state_path()?
            .join("rust-v1")
            .join(local)
            .join("exit.json");
        Ok(exit.exists().then(|| "stopped after the carry".to_owned()))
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

/// Processes holding the installation lease, with their arguments after the executable.
fn holders(lease: &Path) -> Vec<(i32, Vec<String>)> {
    let Ok(lease) = fs::canonicalize(lease) else {
        return Vec::new();
    };
    if cfg!(target_os = "linux") {
        let Ok(processes) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        return processes
            .flatten()
            .filter_map(|process| {
                let pid = process.file_name().to_str()?.parse::<i32>().ok()?;
                let holds = fs::read_dir(process.path().join("fd"))
                    .ok()?
                    .flatten()
                    .any(|fd| fs::read_link(fd.path()).is_ok_and(|target| target == lease));
                let cmdline = fs::read(process.path().join("cmdline")).ok()?;
                let args = cmdline
                    .split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .skip(1)
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                holds.then_some((pid, args))
            })
            .collect();
    }
    let Ok(out) = Command::new("lsof").arg("-t").arg(&lease).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|pid| {
            let pid = pid.trim().parse::<i32>().ok()?;
            let ps = Command::new("ps")
                .args(["-o", "args=", "-p", &pid.to_string()])
                .output()
                .ok()?;
            let args = String::from_utf8_lossy(&ps.stdout)
                .split_whitespace()
                .skip(1)
                .map(str::to_owned)
                .collect();
            Some((pid, args))
        })
        .collect()
}

/// Refuses before anything stops when a writer holds the lease that the carry cannot stop.
pub(super) fn refuse_blockers(lease: &Path) -> io::Result<()> {
    let linux = cfg!(target_os = "linux");
    let blockers: Vec<_> = holders(lease)
        .into_iter()
        .filter(|(_, args)| blocking(&args.iter().map(String::as_str).collect::<Vec<_>>(), linux))
        .map(|(pid, args)| format!("{pid} (swarm {})", args.join(" ")))
        .collect();
    if blockers.is_empty() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "close these Swarm processes first; the carry cannot stop them: {}",
        blockers.join(", ")
    )))
}

/// Asks open boards to exit: they hold the shared lease and would restart the old daemon.
fn close_boards(lease: &Path) {
    if !cfg!(target_os = "linux") {
        return;
    }
    for (pid, args) in holders(lease) {
        if args.is_empty() {
            eprintln!("carry: closing board {pid}");
            // SAFETY: kill sends a signal to a process of this user.
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
    }
}

/// Any turn that is not idle is waited for, except in a session that never ran one.
fn working(row: &Value, entry: &Entry) -> bool {
    row["status"]["Turn"] != "idle" && !entry.fresh
}

/// Adds sessions launched while the carry waited, ahead of the caller.
fn include(sessions: &mut Vec<Entry>, found: Vec<Entry>) {
    for entry in found {
        if sessions.iter().all(|known| known.id != entry.id) {
            let at = sessions
                .iter()
                .position(|known| known.caller)
                .unwrap_or(sessions.len());
            sessions.insert(at, entry);
        }
    }
}

/// Lease holders the carry cannot stop: long-lived clients everywhere, and boards and the
/// connector where it cannot close them.
fn blocking(args: &[&str], linux: bool) -> bool {
    match args {
        [] | ["discord", "run", ..] => !linux,
        ["pilot" | "--pilot" | "watch", ..] => true,
        _ => false,
    }
}

fn unscoped_allowed(scoped: bool, in_unit: bool) -> io::Result<()> {
    if !scoped && in_unit {
        return Err(io::Error::other(
            "inside a systemd unit and systemd-run --user --scope failed; an unscoped carry would stop with the unit",
        ));
    }
    Ok(())
}

/// The session's own launch environment, else the daemon's saved one; never the
/// upgrader's, which may belong to an unrelated shell or agent.
fn launch_env(meta: &Value, agent: &str, saved: Option<Vec<String>>) -> Vec<String> {
    match meta["maintenance_env"].as_array() {
        Some(env) => env
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        None => crate::environment::reliable(agent, saved.unwrap_or_default()),
    }
}

/// Whether a running row is this agent: its recorded session, its conversation, a
/// successor resumed from it, or, after an interrupted launch, the same name and place.
fn same_agent(row: &Value, conversation: &str, entry: &Entry) -> bool {
    let id = field(row, "id");
    id == entry.id
        || id == entry.session
        || !entry.conversation.is_empty() && conversation == entry.conversation
        || field(row, "resumed_from") == source(entry)
        || entry.outcome == "launching"
            && field(row, "name") == entry.name
            && field(row, "agent") == entry.agent
            && field(row, "cwd") == entry.cwd
}

/// A command in its own session and, if `scoped`, its own systemd user scope.
fn scoped_command(program: &Path, args: &[&str], scoped: bool) -> Command {
    let mut cmd = if scoped {
        let mut cmd = user_systemd("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(program);
        cmd
    } else {
        Command::new(program)
    };
    cmd.args(args);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_carry_worker_runs_in_its_own_scope_when_a_user_manager_exists() {
        let exe = Path::new("/install/releases/1.0.13-x/swarm");
        let scoped = worker_command(exe, true, "carry-restore");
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
                "carry-restore"
            ]
        );
        let plain = worker_command(exe, false, "carry");
        assert_eq!(plain.get_program(), exe);
        assert_eq!(plain.get_args().collect::<Vec<_>>(), ["upgrade", "carry"]);
    }

    #[test]
    fn only_an_idle_turn_or_a_session_without_transcript_is_not_working() {
        let row = |turn: &str| json!({"status":{"Turn":turn}});
        let resumable = Entry::default();
        let never_ran = Entry {
            fresh: true,
            ..Entry::default()
        };
        assert!(!working(&row("idle"), &resumable));
        assert!(working(&row("active"), &resumable));
        assert!(working(&row("unknown"), &resumable));
        assert!(!working(&row("unknown"), &never_ran));
    }

    #[test]
    fn sessions_launched_during_the_wait_join_before_the_caller() {
        let named = |id: &str, caller| Entry {
            id: id.into(),
            caller,
            ..Entry::default()
        };
        let mut sessions = vec![named("a", false), named("me", true)];
        include(
            &mut sessions,
            vec![named("a", false), named("late", false), named("me", true)],
        );
        let ids: Vec<_> = sessions.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["a", "late", "me"]);
    }

    #[test]
    fn only_writers_the_carry_cannot_stop_block_it() {
        for args in [
            &["shim", "--rust-session", "x"][..],
            &["daemon"],
            &["upgrade", "carry"],
            &["schedule", "tick"],
            &["manager-mcp"],
            &["ls", "--json"],
        ] {
            assert!(!blocking(args, true), "{args:?}");
            assert!(!blocking(args, false), "{args:?}");
        }
        for args in [&["pilot"][..], &["--pilot"], &["watch", "x"]] {
            assert!(blocking(args, true), "{args:?}");
        }
        // Boards and the connector are closed by the carry on Linux only.
        assert!(!blocking(&[], true));
        assert!(blocking(&[], false));
        assert!(!blocking(&["discord", "run", "--unattended"], true));
        assert!(blocking(&["discord", "run", "--unattended"], false));
    }

    #[test]
    fn inside_a_systemd_unit_the_worker_must_be_scoped() {
        assert!(unscoped_allowed(true, true).is_ok());
        assert!(unscoped_allowed(false, false).is_ok());
        assert!(unscoped_allowed(false, true).is_err());
    }

    #[test]
    fn a_session_without_its_own_environment_gets_the_saved_daemon_environment() {
        let saved: Vec<String> = vec![
            "HOME=/home/owner".into(),
            "PATH=/bin".into(),
            "SECRET_TOKEN=x".into(),
        ];
        assert_eq!(
            launch_env(
                &json!({"maintenance_env":["HOME=/h"]}),
                "codex",
                Some(saved.clone())
            ),
            ["HOME=/h"]
        );
        assert_eq!(
            launch_env(&json!({}), "codex", Some(saved)),
            ["HOME=/home/owner", "PATH=/bin"]
        );
        assert!(launch_env(&json!({}), "codex", None).is_empty());
    }

    #[test]
    fn a_successor_is_recognised_by_conversation_lineage_or_an_interrupted_launch() {
        let entry = Entry {
            id: "e/a".into(),
            session: "e/a1".into(),
            agent: "agy".into(),
            name: "n".into(),
            cwd: "/w".into(),
            conversation: "c".into(),
            ..Entry::default()
        };
        assert!(same_agent(&json!({"id":"e/a1"}), "", &entry));
        assert!(same_agent(&json!({"id":"e/x"}), "c", &entry));
        assert!(same_agent(
            &json!({"id":"e/x","resumed_from":"e/a1"}),
            "",
            &entry
        ));
        let other = json!({"id":"e/x","name":"n","agent":"agy","cwd":"/w"});
        assert!(!same_agent(&other, "", &entry));
        let launching = Entry {
            outcome: "launching".into(),
            ..entry
        };
        assert!(same_agent(&other, "", &launching));
    }

    /// Runs inside the oneshot unit started by `a_scoped_child_outlives_a_oneshot_unit`.
    #[test]
    #[ignore = "helper run inside a systemd oneshot unit"]
    #[allow(clippy::zombie_processes)] // The probe exits and leaves both children to the unit.
    fn scope_probe_child() {
        let Some(pids) = std::env::var_os("SWARM_CARRY_SCOPE_PIDS") else {
            return;
        };
        let sleep = Path::new("/bin/sleep");
        let scoped = spawn_scoped(scoped_command(sleep, &["300"], true), true).unwrap();
        let plain = spawn_scoped(scoped_command(sleep, &["300"], false), false).unwrap();
        fs::write(pids, format!("{} {}", scoped.id(), plain.id())).unwrap();
    }

    #[test]
    #[ignore = "needs a systemd user manager; starts and stops a dummy sleep only"]
    fn a_scoped_child_outlives_a_oneshot_unit() {
        let dir =
            crate::test_temp::root().join(format!("swarm-scope-{}", runtime::random_id().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let pids = dir.join("pids");
        let status = user_systemd("systemd-run")
            .args(["--user", "--wait", "--collect", "--quiet"])
            .args(["-p", "Type=oneshot"])
            .arg(format!(
                "--setenv=SWARM_CARRY_SCOPE_PIDS={}",
                pids.display()
            ))
            .arg(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "upgrade::transaction::carry::live::tests::scope_probe_child",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let text = fs::read_to_string(&pids).unwrap();
        let (scoped, plain) = text.split_once(' ').unwrap();
        let (scoped, plain): (i32, i32) = (scoped.parse().unwrap(), plain.parse().unwrap());
        // The unit has ended and systemd stopped its cgroup.
        sleep(Duration::from_millis(500));
        let alive = |pid: i32| {
            fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
                s.rsplit_once(") ")
                    .is_some_and(|(_, rest)| !rest.starts_with('Z'))
            })
        };
        let (scoped_alive, plain_alive) = (alive(scoped), alive(plain));
        let cgroup = fs::read_to_string(format!("/proc/{scoped}/cgroup")).unwrap_or_default();
        // SAFETY: both are this test's own dummy sleep processes.
        unsafe {
            libc::kill(scoped, libc::SIGTERM);
            libc::kill(plain, libc::SIGTERM);
        }
        fs::remove_dir_all(dir).unwrap();
        assert!(scoped_alive, "the scoped child died with the oneshot unit");
        assert!(cgroup.contains(".scope"), "{cgroup}");
        assert!(
            !plain_alive,
            "control: an unscoped child dies with the unit"
        );
    }
}
