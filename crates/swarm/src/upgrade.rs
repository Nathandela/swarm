//! A managed installation holds a shared lease before any command can reach a writer.
mod archive;
mod go_cutover;
pub(crate) mod live_journal;
pub(crate) mod pins;
mod signers;
mod transaction;
pub(crate) use go_cutover::bound_state as bound_go_state;
pub(crate) use pins::PinSpec;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Mutex, OnceLock};

pub(crate) const ADMISSION_LOCK: &str = "admission.lock";
pub(crate) const ADOPTION_GRANT_FD_ENV: &str = "SWARM_LIVE_SWITCH_GRANT_FD";
pub(crate) const HOOK_RETRY_ENV: &str = "SWARM_HOOK_ADMISSION_RETRY";
const STALE_SLOT_ERROR: &str = "release is no longer active; use the managed swarm launcher";

#[derive(Clone, Debug)]
pub(crate) struct VerifiedInstall {
    pub root: PathBuf,
    pub exe: PathBuf,
    pub slot: String,
}

static VERIFIED: OnceLock<VerifiedInstall> = OnceLock::new();
static ACTIVE_LEASE: Mutex<Option<WriterLease>> = Mutex::new(None);

fn invalid(reason: &str) -> io::Error {
    io::Error::other(reason)
}

fn managed_candidate() -> io::Result<Option<(PathBuf, PathBuf)>> {
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let Some(generation) = exe.parent() else {
        return Ok(None);
    };
    let Some(releases) = generation.parent() else {
        return Ok(None);
    };
    if releases.file_name().is_none_or(|name| name != "releases") {
        return Ok(None);
    }
    let root = releases
        .parent()
        .ok_or_else(|| invalid("invalid release root"))?;
    Ok(Some((root.into(), exe)))
}

pub(crate) fn identify() -> io::Result<Option<(PathBuf, PathBuf)>> {
    let Some((root, exe)) = managed_candidate()? else {
        return Ok(None);
    };
    let generation = exe.parent().expect("managed generation");
    let releases = generation.parent().expect("managed releases");
    let marker = root.join(".swarm-managed");
    match fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A damaged managed prefix must never turn an inactive slot into an unmanaged writer.
            for name in [
                "writers.lock",
                "admin.lock",
                ADMISSION_LOCK,
                "routes",
                "inflight",
                "effects",
                pins::DIR,
                "proofs",
            ] {
                match fs::symlink_metadata(root.join(name)) {
                    Ok(_) => return Err(invalid("managed installation marker is missing")),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
        Ok(_) => {
            let mut version = Vec::new();
            owner_file(&marker, false)?
                .take(3)
                .read_to_end(&mut version)?;
            if version != b"2\n" {
                return Err(invalid("invalid managed installation marker"));
            }
        }
    }
    // Darwin can report the launch symlink. A switch between exec and
    // canonicalization must never grant the old image the new writer lease.
    let build = format!(
        "{}-{}",
        option_env!("SWARM_BUILD_VERSION").unwrap_or("dev"),
        option_env!("SWARM_BUILD_COMMIT").unwrap_or("dev")
    );
    if generation
        .file_name()
        .is_none_or(|name| name != build.as_str())
    {
        return Err(invalid("managed slot does not match the running build"));
    }
    for dir in [root.as_path(), releases, generation] {
        let meta = fs::symlink_metadata(dir)?;
        if !meta.is_dir()
            || meta.uid() != crate::supervisor::runtime::uid()
            || meta.mode() & 0o077 != 0
        {
            return Err(invalid(
                "managed release directories must belong to this user and be private",
            ));
        }
    }
    Ok(Some((root, exe)))
}

fn owner_file(path: &Path, create: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != crate::supervisor::runtime::uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(invalid("invalid managed installation owner file"));
    }
    Ok(file)
}

pub(crate) fn ensure_admission_lock(root: &Path) -> io::Result<File> {
    let path = root.join(ADMISSION_LOCK);
    match owner_file(&path, false) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)
            {
                Ok(file) => {
                    file.sync_all()?;
                    File::open(root)?.sync_all()?;
                    drop(file);
                    owner_file(&path, false)
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => owner_file(&path, false),
                Err(err) => Err(err),
            }
        }
        Err(error) => Err(error),
    }
}

pub(crate) struct WriterLease {
    admission: Option<File>,
    _lock: File,
    unfinished: Option<PathBuf>,
    inflight_name: Option<String>,
    pin: Option<pins::ActivePin>,
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some(pin) = self.pin.take() {
            pin.remove();
        }
        if let Some(marker) = self.unfinished.take() {
            let _ = fs::remove_file(&marker);
            let _ = File::open(marker.parent().unwrap()).and_then(|dir| dir.sync_all());
        }
    }
}

pub(crate) struct LeaseGuard;

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = ACTIVE_LEASE.lock() {
            let _ = slot.take();
        }
    }
}

pub(crate) fn verified_install() -> Option<&'static VerifiedInstall> {
    VERIFIED.get()
}

/// Keep activation excluded if the connector dies while its media child is unloading.
pub(crate) fn media_admission() -> io::Result<Option<File>> {
    let guard = ACTIVE_LEASE
        .lock()
        .map_err(|_| invalid("installation lease lock poisoned"))?;
    guard
        .as_ref()
        .map(|lease| {
            lease
                .admission
                .as_ref()
                .ok_or_else(|| invalid("media requires the active installation lease"))?
                .try_clone()
        })
        .transpose()
}

pub(crate) fn inflight_name() -> Option<String> {
    ACTIVE_LEASE
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().and_then(|lease| lease.inflight_name.clone()))
}

pub(crate) fn publish_pin(spec: PinSpec) -> io::Result<()> {
    let Some(install) = VERIFIED.get() else {
        return Ok(());
    };
    let mut guard = ACTIVE_LEASE
        .lock()
        .map_err(|_| invalid("installation lease lock poisoned"))?;
    let Some(lease) = guard.as_mut() else {
        return Ok(());
    };
    let pin = pins::publish(&install.root, &install.slot, spec)?;
    if let Some(previous) = lease.pin.replace(pin) {
        previous.remove();
    }
    let _ = lease.admission.take();
    Ok(())
}

/// Removes the active pin immediately before an intentional `std::process::exit`
/// (which skips `Drop` destructors).
pub(crate) fn release_pin() {
    if let Ok(mut guard) = ACTIVE_LEASE.lock()
        && let Some(lease) = guard.as_mut()
        && let Some(pin) = lease.pin.take()
    {
        pin.remove();
    }
}

pub(crate) fn recovery_held() -> io::Result<bool> {
    let root = if let Some(install) = VERIFIED.get() {
        Some(install.root.clone())
    } else {
        identify()?.map(|(root, _)| root)
    };
    let Some(root) = root else {
        return Ok(false);
    };
    Ok(live_journal::is_pending(&root)?
        || transaction::carry::pending(&root.join(transaction::carry::MANIFEST))?)
}

pub(crate) fn live_switch_pending() -> bool {
    if let Some(install) = VERIFIED.get() {
        return live_journal::is_pending(&install.root).unwrap_or(true);
    }
    match identify() {
        Ok(Some((root, _))) => live_journal::is_pending(&root).unwrap_or(true),
        Ok(None) => false,
        Err(_) => false,
    }
}

pub(crate) fn is_hook_admission_race(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock || error.to_string() == STALE_SLOT_ERROR
}

pub(crate) fn stable_launcher_for_retry() -> Option<PathBuf> {
    if let Some(install) = VERIFIED.get() {
        return Some(install.root.join("swarm"));
    }
    managed_candidate()
        .ok()
        .flatten()
        .map(|(root, _)| root.join("swarm"))
}

fn shared_lock(path: &Path, file: &File) -> io::Result<()> {
    // SAFETY: flock borrows the live file descriptor retained for this command's lifetime.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "installation is changing, retry after upgrade finishes",
            ));
        }
        return Err(error);
    }
    let disk = fs::symlink_metadata(path)?;
    let held = file.metadata()?;
    if disk.dev() != held.dev() || disk.ino() != held.ino() {
        return Err(invalid("managed installation lease was replaced"));
    }
    Ok(())
}

fn adopting_tx_id(args: &[std::ffi::OsString]) -> Option<&str> {
    if args.len() == 3
        && args[0].to_str() == Some("daemon")
        && args[1].to_str() == Some("--adopt-live-switch")
    {
        args[2].to_str()
    } else {
        None
    }
}

pub(crate) fn writer(args: &[std::ffi::OsString]) -> io::Result<Option<LeaseGuard>> {
    let Some((root, exe)) = identify()? else {
        return Ok(None);
    };
    let generation = exe
        .parent()
        .and_then(Path::file_name)
        .ok_or_else(|| invalid("invalid managed release generation"))?;
    let slot = generation
        .to_str()
        .ok_or_else(|| invalid("invalid managed release slot name"))?
        .to_owned();
    let admission = if let Some(tx_id) = adopting_tx_id(args) {
        let fd_text = std::env::var(ADOPTION_GRANT_FD_ENV)
            .map_err(|_| invalid("live-switch adoption requires a private admission grant"))?;
        live_journal::verify_inherited_grant(&root, &slot, tx_id, &fd_text)?;
        None
    } else {
        let admission_file = ensure_admission_lock(&root)?;
        shared_lock(&root.join(ADMISSION_LOCK), &admission_file)?;
        if live_journal::is_pending(&root)? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "interrupted live switch is pending; run `swarm upgrade --activate` to recover",
            ));
        }
        Some(admission_file)
    };
    let lock_path = root.join("writers.lock");
    let lock = owner_file(&lock_path, false)?;
    shared_lock(&lock_path, &lock)?;
    if fs::canonicalize(root.join("swarm"))? != exe {
        return Err(invalid(STALE_SLOT_ERROR));
    }
    go_cutover::admit(&root, args)?;
    let marker = root.join("effects").join(generation);
    owner_file(&marker, true)?.sync_all()?;
    File::open(marker.parent().unwrap())?.sync_all()?;
    let role = args.first().and_then(|arg| arg.to_str());
    let second = args.get(1).and_then(|arg| arg.to_str());
    let supervised_effect = matches!(
        role,
        Some("shim" | "schedule-receipt-bridge" | "schedule-agy-worker")
    ) || matches!(
        (role, second),
        (Some("discord"), Some("run")) | (Some("schedule"), Some("tick"))
    );
    let (unfinished, inflight_name) = if supervised_effect {
        let pid = std::process::id();
        let birth = crate::supervisor::runtime::birth(pid)?;
        let name = format!("{pid}-{birth}");
        let path = root.join("inflight").join(&name);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(generation.as_encoded_bytes())?;
        file.sync_all()?;
        File::open(path.parent().unwrap())?.sync_all()?;
        (Some(path), Some(name))
    } else {
        (None, None)
    };
    let _ = VERIFIED.set(VerifiedInstall { root, exe, slot });
    *ACTIVE_LEASE
        .lock()
        .map_err(|_| invalid("installation lease lock poisoned"))? = Some(WriterLease {
        admission,
        _lock: lock,
        unfinished,
        inflight_name,
        pin: None,
    });
    Ok(Some(LeaseGuard))
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    if let Some(install) = VERIFIED.get() {
        return Ok(install.root.join("swarm"));
    }
    match identify()? {
        Some((root, _)) => Ok(root.join("swarm")),
        None => std::env::current_exe(),
    }
}

/// Returns this process's own verified slot executable (cached at admission so
/// long-lived roles never re-resolve through a switched symlink).
pub(crate) fn pinned_exe() -> io::Result<PathBuf> {
    if let Some(install) = VERIFIED.get() {
        return Ok(install.exe.clone());
    }
    std::env::current_exe()
}

const USAGE: &str = "usage: swarm upgrade [--stage|--activate [--carry]|--rollback|--unattended [--carry]] [--allow-downgrade] [--check-media] [--json] [--dist DIRECTORY]\n       swarm restore [--dry-run]";

fn external_owner() -> (&'static str, &'static str) {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|path| fs::canonicalize(path).ok());
    let Some(exe) = exe else {
        return ("unknown", "installation owner is unresolved");
    };
    let path = exe.to_string_lossy();
    if cfg!(target_os = "macos")
        && ["/Caskroom/", "/Cellar/", "/homebrew/"]
            .iter()
            .any(|part| path.contains(part))
    {
        return ("brew", "brew upgrade --cask swarm owns this installation");
    }
    for (key, suffix, owner, detail) in [
        ("CARGO_HOME", "bin", "cargo", "cargo owns this installation"),
        ("GOBIN", "", "go", "go install owns this installation"),
        ("GOPATH", "bin", "go", "go install owns this installation"),
    ] {
        if std::env::var_os(key)
            .map(PathBuf::from)
            .and_then(|path| path.join(suffix).canonicalize().ok())
            .as_deref()
            == exe.parent()
        {
            return (owner, detail);
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for (relative, owner, detail) in [
            (".cargo/bin", "cargo", "cargo owns this installation"),
            ("go/bin", "go", "go install owns this installation"),
        ] {
            if home.join(relative).canonicalize().ok().as_deref() == exe.parent() {
                return (owner, detail);
            }
        }
    }
    #[cfg(target_os = "linux")]
    for (tool, flag, owner, detail) in [
        ("/usr/bin/dpkg", "-S", "dpkg", "apt owns this installation"),
        ("/usr/bin/rpm", "-qf", "rpm", "dnf owns this installation"),
    ] {
        if Command::new(tool)
            .arg(flag)
            .arg(&exe)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
        {
            return (owner, detail);
        }
    }
    (
        "unknown",
        "use the installer, package manager, or Cargo that owns this binary",
    )
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedCli {
    step: &'static str,
    dist: Option<PathBuf>,
    json: bool,
    allow_downgrade: bool,
    check_media: bool,
    carry: bool,
    dry_run: bool,
}

fn parse_cli(args: &[String], env_dist: Option<PathBuf>) -> Result<ParsedCli, String> {
    const BOOL: &[&str] = &[
        "stage",
        "activate",
        "rollback",
        "unattended",
        "allow-downgrade",
        "json",
        "check-media",
        "carry",
        "dry-run",
    ];
    let operation: Option<&'static str> = args.first().and_then(|name| match name.as_str() {
        "status" => Some("status"),
        "stage" => Some("stage"),
        "activate" => Some("activate"),
        "rollback" => Some("rollback"),
        "seal-go-rollback" => Some("seal-go-rollback"),
        "carry" => Some("carry"),
        "carry-restore" => Some("carry-restore"),
        "restore" => Some("restore"),
        _ => None,
    });
    let rest = if operation.is_some() {
        &args[1..]
    } else {
        args
    };
    if matches!(
        operation,
        Some("seal-go-rollback" | "carry" | "carry-restore")
    ) {
        if !rest.is_empty() {
            return Err(format!(
                "usage: swarm upgrade {}",
                operation.unwrap_or_default()
            ));
        }
        return Ok(ParsedCli {
            step: operation.unwrap(),
            dist: None,
            json: false,
            allow_downgrade: false,
            check_media: false,
            carry: false,
            dry_run: false,
        });
    }
    let mut set = BTreeSet::new();
    let mut explicit = BTreeMap::new();
    let mut cli_dist = None;
    let names = [BOOL, &["dist"]].concat();
    let parsed = crate::flags::options(rest, &names, BOOL, |name, value| {
        if name == "dist" {
            cli_dist = Some(PathBuf::from(value));
        } else {
            let enabled = crate::flags::parse_bool(name, value)?;
            explicit.insert(name.to_owned(), enabled);
            if enabled {
                set.insert(name.to_owned());
            } else {
                set.remove(name);
            }
        }
        Ok(())
    });
    match parsed {
        Ok([]) => {}
        Err(problem) => return Err(problem),
        Ok(_) => return Err(String::new()),
    }
    if operation == Some("restore") {
        if cli_dist.is_some() || explicit.keys().any(|name| name != "dry-run") {
            return Err("swarm restore only accepts --dry-run".into());
        }
        return Ok(ParsedCli {
            step: "restore",
            dist: None,
            json: false,
            allow_downgrade: false,
            check_media: false,
            carry: false,
            dry_run: set.contains("dry-run"),
        });
    }
    let primary: Vec<&'static str> = ["stage", "activate", "rollback", "unattended"]
        .into_iter()
        .filter(|name| set.contains(*name))
        .collect();
    if primary.len() > 1 {
        return Err(format!(
            "contradictory upgrade operations: --{}",
            primary.join(" --")
        ));
    }
    if let Some(op) = operation {
        if primary.iter().any(|flag| *flag != op) {
            return Err(format!(
                "contradictory upgrade operation {op} and --{}",
                primary[0]
            ));
        }
        if explicit.get(op) == Some(&false) {
            return Err(format!(
                "contradictory upgrade operation {op} with --{op}=false"
            ));
        }
    }
    let step = primary.first().copied().or(operation).unwrap_or("check");
    if set.contains("dry-run") {
        return Err("--dry-run is only valid with `swarm restore`".into());
    }
    if set.contains("carry") && !matches!(step, "activate" | "unattended") {
        return Err(format!("--carry is not valid with {step}"));
    }
    if set.contains("allow-downgrade") && !matches!(step, "check" | "stage" | "activate") {
        return Err(format!("--allow-downgrade is not valid with {step}"));
    }
    if set.contains("check-media") && !matches!(step, "stage" | "unattended") {
        return Err(format!("--check-media is not valid with {step}"));
    }
    if cli_dist.is_some() && !matches!(step, "check" | "stage" | "unattended") {
        return Err(format!("--dist is not valid with {step}"));
    }
    let dist = if matches!(step, "check" | "stage" | "unattended") {
        cli_dist.or(env_dist)
    } else {
        None
    };
    Ok(ParsedCli {
        step,
        dist,
        json: set.contains("json"),
        allow_downgrade: set.contains("allow-downgrade"),
        check_media: set.contains("check-media"),
        carry: set.contains("carry"),
        dry_run: false,
    })
}

pub(crate) fn run(args: &[std::ffi::OsString]) -> u8 {
    let Some(args) = args
        .iter()
        .map(|arg| arg.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("{USAGE}");
        return 2;
    };
    let inside_handoff =
        std::env::var_os("SWARM_UPGRADE_HANDOFF").is_some_and(|value| !value.is_empty());
    if args.first().is_some_and(|arg| arg == "install") {
        if inside_handoff {
            eprintln!("upgrade: refusing to run inside an activation handoff");
            return 1;
        }
        return transaction::first_install::run(&args[1..]);
    }
    let cli = match parse_cli(&args, crate::ipc::env_path("SWARM_UPGRADE_DIST")) {
        Ok(cli) => cli,
        Err(problem) => {
            if !problem.is_empty() {
                eprintln!("{problem}");
            }
            if !problem.starts_with("usage:") {
                eprintln!("{USAGE}");
            }
            return 2;
        }
    };
    let result = (|| -> io::Result<u8> {
        if inside_handoff {
            return Err(invalid("refusing to run inside an activation handoff"));
        }
        let Some((root, exe)) = identify()? else {
            let (owner, detail) = external_owner();
            let version = option_env!("SWARM_BUILD_VERSION").unwrap_or("dev");
            let outcome = if version == "dev" {
                "refused-dev"
            } else {
                "refused-owner"
            };
            if cli.json {
                let value = if cli.step == "check" {
                    serde_json::json!({"Action":"refuse","Reason":detail,"Latest":"","Owner":owner,"RefuseOutcome":outcome})
                } else {
                    serde_json::json!({"installed":version,"owner":owner,"outcome":outcome,"detail":detail})
                };
                println!("{value}");
            } else if cli.step == "check" {
                println!("installed {version}, latest (unresolved): would refuse ({detail})");
            } else {
                println!("{outcome}: {detail}");
            }
            return Ok(0);
        };
        transaction::run(
            &root,
            &exe,
            transaction::Options {
                step: cli.step,
                dist: cli.dist,
                json: cli.json,
                allow_downgrade: cli.allow_downgrade,
                check_media: cli.check_media,
                carry: cli.carry,
                dry_run: cli.dry_run,
            },
        )
    })();
    result.unwrap_or_else(|error| {
        eprintln!("swarm upgrade: {error}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(line: &str) -> Vec<String> {
        if line.is_empty() {
            Vec::new()
        } else {
            line.split(' ').map(str::to_owned).collect()
        }
    }

    #[test]
    fn dry_run_belongs_to_restore_alone() {
        let args = |line: &str| line.split(' ').map(Into::into).collect::<Vec<_>>();
        assert_eq!(super::run(&args("--activate --dry-run")), 2);
        assert_eq!(super::run(&args("restore --activate")), 2);
        assert_eq!(super::run(&args("restore --json")), 2);
    }

    #[test]
    fn parse_cli_covers_positional_aliases_explicit_false_and_contradictory_flags() {
        let env_dist = Some(PathBuf::from("/env/dist"));
        let check = parse_cli(&vec_s(""), env_dist.clone()).unwrap();
        assert_eq!(check.step, "check");
        assert_eq!(check.dist, env_dist);

        let explicit_false = parse_cli(&vec_s("--stage=false --json"), None).unwrap();
        assert_eq!(explicit_false.step, "check");
        assert!(explicit_false.json);

        let act = parse_cli(&vec_s("activate --carry=false --json"), env_dist.clone()).unwrap();
        assert_eq!(act.step, "activate");
        assert!(!act.carry);
        assert!(act.json);
        assert_eq!(act.dist, None);

        let act_carry = parse_cli(&vec_s("activate --carry"), None).unwrap();
        assert_eq!(act_carry.step, "activate");
        assert!(act_carry.carry);

        let unatt = parse_cli(
            &vec_s("--unattended --allow-downgrade=false --carry"),
            env_dist.clone(),
        )
        .unwrap();
        assert_eq!(unatt.step, "unattended");
        assert!(unatt.carry);
        assert!(!unatt.allow_downgrade);
        assert_eq!(unatt.dist, env_dist);

        let restore_dry = parse_cli(&vec_s("restore --dry-run"), None).unwrap();
        assert_eq!(restore_dry.step, "restore");
        assert!(restore_dry.dry_run);

        let restore_false = parse_cli(&vec_s("restore --dry-run=false"), None).unwrap();
        assert_eq!(restore_false.step, "restore");
        assert!(!restore_false.dry_run);

        let status = parse_cli(&vec_s("status --json"), env_dist).unwrap();
        assert_eq!(status.step, "status");
        assert!(status.json);

        for invalid_case in [
            "--activate --rollback",
            "stage --activate",
            "activate --activate=false",
            "status --stage",
            "--stage --carry",
            "--rollback --carry",
            "--carry",
            "--unattended --allow-downgrade",
            "--rollback --allow-downgrade",
            "--rollback --check-media",
            "--activate --check-media",
            "--activate --dist /tmp/d",
            "status --dist /tmp/d",
            "--activate --dry-run",
            "restore --json",
            "restore --carry",
            "carry --json",
        ] {
            assert!(
                parse_cli(&vec_s(invalid_case), None).is_err(),
                "expected contradictory/invalid error for: {invalid_case}"
            );
        }
    }

    #[test]
    fn admission_lock_is_private_and_preserves_existing_inode() {
        let root = crate::test_temp::root().join(format!(
            "swarm-admit-lock-{}",
            crate::supervisor::runtime::random_id().unwrap()
        ));
        crate::supervisor::runtime::private_dir(&root).unwrap();
        let first = ensure_admission_lock(&root).unwrap();
        let first_id = (
            first.metadata().unwrap().dev(),
            first.metadata().unwrap().ino(),
        );
        let second = ensure_admission_lock(&root).unwrap();
        let second_id = (
            second.metadata().unwrap().dev(),
            second.metadata().unwrap().ino(),
        );
        assert_eq!(first_id, second_id);
        fs::remove_dir_all(root).unwrap();
    }
}
