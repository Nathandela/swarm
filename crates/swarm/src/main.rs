mod board;
mod bootstrap;
mod checkout;
mod clean;
mod discord;
mod doctor;
mod environment;
mod flags;
mod hook;
mod ipc;
mod json_fields;
mod launch_profiles;
mod manager_mcp;
mod manager_prompt;
mod providers;
mod recovery;
mod refresh;
mod release;
mod schedule;
mod service_unit;
mod setup_trust;
mod shim;
mod socket;
mod supervisor;
mod teammate;
mod terminal_mouse;
#[cfg(test)]
#[path = "../tests/support/temp.rs"]
mod test_temp;
mod upgrade;
mod workspace;

use std::io::{self, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant};

const USAGE: &str = include_str!("usage.txt");
const GUIDE: &str = include_str!("../assets/swarm-dispatcher/guide.txt");
const SKILL: &str = include_str!("../assets/swarm-dispatcher/SKILL.md");

fn guide(args: &[String]) -> u8 {
    let output = match args {
        [] => GUIDE,
        [one] if one == "--skill" => SKILL,
        [one] if one == "--help" || one == "-h" => "swarm dispatcher-guide [--skill]\n",
        _ => {
            eprintln!("usage: swarm dispatcher-guide [--skill]");
            return 2;
        }
    };
    u8::from(io::stdout().lock().write_all(output.as_bytes()).is_err())
}

fn admit_writer(args: &[std::ffi::OsString]) -> io::Result<Option<upgrade::LeaseGuard>> {
    let hook_role = matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("hook" | "native-input")
    );
    if !hook_role {
        return upgrade::writer(args);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match upgrade::writer(args) {
            Ok(guard) => return Ok(guard),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error)
                if upgrade::is_hook_admission_race(&error)
                    && std::env::var_os(upgrade::HOOK_RETRY_ENV).is_none() =>
            {
                let Some(launcher) = upgrade::stable_launcher_for_retry() else {
                    return Err(error);
                };
                // Re-resolve through the stable managed launcher at most once before
                // reading stdin or posting any provider hook effect.
                let exec_err = Command::new(launcher)
                    .args(args)
                    .env(upgrade::HOOK_RETRY_ENV, "1")
                    .exec();
                return Err(exec_err);
            }
            Err(error) => return Err(error),
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|s| s == "upgrade") {
        return ExitCode::from(upgrade::run(&args[1..]));
    }
    if args.first().is_some_and(|s| s == "restore") {
        if args.iter().any(|s| s == "--help" || s == "-h") {
            recovery::help();
            return ExitCode::SUCCESS;
        }
        if args.iter().any(|s| {
            s.to_str().is_some_and(|s| {
                matches!(
                    s.trim_start_matches('-').split('=').next(),
                    Some("last-boot" | "session")
                )
            })
        }) {
            return ExitCode::from(recovery::run(&args));
        }
        return ExitCode::from(upgrade::run(&args));
    }
    let read_only = args.first().is_some_and(|arg| {
        [
            "--help",
            "-h",
            "help",
            "version",
            "--version",
            "doctor",
            "release-info",
            "release-check-media",
            "dispatcher-guide",
        ]
        .iter()
        .any(|name| arg == *name)
    });
    let stopped_go_inspection = matches!(args.as_slice(), [verb, action, ..]
        if verb == "daemon" && action == "inspect-stopped-go");
    let inventory = args.first().is_some_and(|arg| arg == "checkout")
        && args.get(1).is_some_and(|arg| arg == "inventory");
    // These commands decide writer custody after parsing their policy and dry-run flags.
    let maintenance = matches!(
        args.first().and_then(|arg| arg.to_str()),
        Some("refresh" | "relogin")
    );
    let _installation = if read_only || inventory || maintenance || stopped_go_inspection {
        None
    } else {
        match admit_writer(&args) {
            Ok(lock) => lock,
            Err(error) => {
                eprintln!("swarm: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    if args.first().is_some_and(|s| s == "setup-trust") {
        return ExitCode::from(setup_trust::run(&args[1..]));
    }
    let Ok(args): Result<Vec<_>, _> = args.into_iter().map(|s| s.into_string()).collect() else {
        eprintln!("swarm: invalid UTF-8 argument");
        return ExitCode::from(2);
    };
    let code = match args.first().map(String::as_str) {
        Some("version" | "--version") => {
            println!(
                "swarm {} (Rust)",
                option_env!("SWARM_BUILD_VERSION").unwrap_or("dev")
            );
            0
        }
        Some("--help" | "-h" | "help") => {
            print!("{USAGE}");
            0
        }
        Some("--pilot") => ipc::pilot::run(&args[1..], true),
        Some("pilot") => ipc::pilot::run(&args[1..], false),
        Some("daemon") => supervisor::run(&args[1..]),
        Some(verb @ ("refresh" | "relogin")) => refresh::run(verb, &args[1..]),
        Some("hook") => hook::run(&args[1..]),
        Some("native-input") => providers::agy_input::cli(&args[1..]),
        Some("shim") => shim::run(&args[1..]),
        Some("checkout") => checkout::run(&args[1..]),
        Some("clean") => clean::run(&args[1..]),
        Some("doctor") => doctor::run(&args[1..]),
        Some("release-info") if args.len() == 1 => {
            println!("{}", release::info());
            0
        }
        Some("release-check-media") if args.len() == 1 => discord::check_packaged_media(),
        Some("discord") => discord::run(&args[1..]),
        Some("schedule") => schedule::run(&args[1..]),
        Some("schedule-receipt-bridge") => schedule::worker::bridge(),
        Some("schedule-agy-worker") => schedule::agy::worker(&args[1..]),
        Some("mailbox") => manager_mcp::mailbox_cli(&args[1..]),
        Some("manager-mcp") => manager_mcp::run(&args[1..]),
        Some("dispatcher-guide") => guide(&args[1..]),
        Some("teammate") => teammate::run(&args[1..]),
        Some(
            "reattach" | "ls" | "peek" | "watch" | "handoff" | "spawn" | "message" | "requests"
            | "decide" | "send" | "kill",
        ) => ipc::run(&args) as u8,
        None if !io::stdin().is_terminal() || !io::stdout().is_terminal() => {
            eprintln!("swarm: not a terminal; the TUI needs an interactive terminal");
            1
        }
        None => board::run(),
        _ => {
            eprint!("{USAGE}");
            2
        }
    };
    ExitCode::from(code)
}
