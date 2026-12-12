//! A managed installation holds a shared lease before any command can reach a writer.
mod archive;
mod go_cutover;
pub(crate) mod pins;
mod signers;
pub(crate) mod transaction;
pub(crate) use go_cutover::bound_state as bound_go_state;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;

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
    let installation = managed_installation()?;
    if let Some((_, exe)) = &installation
        && !running_slot(exe)
    {
        return Err(invalid("managed slot does not match the running build"));
    }
    Ok(installation)
}

fn managed_installation() -> io::Result<Option<(PathBuf, PathBuf)>> {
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
                "admission.lock",
                "pins",
                "routes",
                "inflight",
                "effects",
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

fn running_build() -> String {
    format!(
        "{}-{}",
        option_env!("SWARM_BUILD_VERSION").unwrap_or("dev"),
        option_env!("SWARM_BUILD_COMMIT").unwrap_or("dev")
    )
}

// Darwin can resolve the launch symlink to a newer image after exec.
fn running_slot(exe: &Path) -> bool {
    exe.parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == running_build().as_str())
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

pub(crate) struct WriterLease {
    registration: Option<pins::Registration>,
    _generation: File,
    _lock: File,
    _service: Option<File>,
    admission: Option<File>,
    root: PathBuf,
    slot: String,
    unfinished: Option<(PathBuf, File)>,
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Some((marker, held)) = self.unfinished.take()
            && pins::current(&marker, &held).is_ok()
        {
            let _ = fs::remove_file(&marker);
            let _ = File::open(marker.parent().unwrap()).and_then(|dir| dir.sync_all());
        }
    }
}

fn admit_writer(root: &Path, callback: bool) -> io::Result<File> {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(25);
    let path = root.join("admission.lock");
    loop {
        match pins::shared(&path, true) {
            Err(e)
                if callback
                    && e.kind() == io::ErrorKind::WouldBlock
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            result => return result,
        }
    }
}

pub(crate) fn writer(args: &[std::ffi::OsString]) -> io::Result<Option<WriterLease>> {
    let Some((root, exe)) = managed_installation()? else {
        return Ok(None);
    };
    let launcher = root.join("swarm");
    let callback = matches!(
        args.first().and_then(|s| s.to_str()),
        Some("hook" | "native-input")
    ) && std::env::args_os().next().as_deref() == Some(launcher.as_os_str());
    let stale = !running_slot(&exe);
    if !callback && stale {
        return Err(invalid("managed slot does not match the running build"));
    }
    let adoption =
        matches!(args, [arg] if arg == "daemon") && crate::bootstrap::admit_adoption(&root)?;
    let admission = if adoption {
        None
    } else {
        let admission = admit_writer(&root, callback)?;
        if transaction::handoff::pending(&root)? {
            return Err(invalid("unfinished activation requires upgrade recovery"));
        }
        Some(admission)
    };
    let role = args.first().and_then(|arg| arg.to_str());
    let second = args.get(1).and_then(|arg| arg.to_str());
    let service = matches!(
        role,
        Some("schedule-receipt-bridge" | "schedule-agy-worker")
    ) || matches!(
        (role, second),
        (Some("discord"), Some("run")) | (Some("schedule"), Some("tick"))
    );
    // A live board can reconnect across adoption, but cannot safely survive disruptive carry.
    let service_lock =
        (service || args.is_empty() || matches!(role, Some("watch" | "pilot" | "--pilot")))
            .then(|| pins::shared(&root.join("service.lock"), true))
            .transpose()?;
    let lock = pins::shared(&root.join("writers.lock"), false)?;
    if stale || fs::canonicalize(&launcher)? != exe {
        if callback {
            use std::os::unix::process::CommandExt;
            // A direct slot argv[0] prevents another retry. Stdin is still untouched.
            let target = transaction::hook_target(&root, &running_build())?;
            return Err(std::process::Command::new(target).args(args).exec());
        }
        return Err(invalid(
            "release is no longer active; use the managed swarm launcher",
        ));
    }
    go_cutover::admit(&root, args)?;
    let generation = exe.parent().unwrap().file_name().unwrap();
    let slot = generation
        .to_str()
        .ok_or_else(|| invalid("invalid release slot"))?
        .to_owned();
    let pin = pins::generation(&root, &slot)?;
    let marker = root.join("effects").join(generation);
    owner_file(&marker, true)?.sync_all()?;
    File::open(marker.parent().unwrap())?.sync_all()?;
    let unfinished = if service || role == Some("shim") {
        let pid = std::process::id();
        let birth = crate::supervisor::runtime::birth(pid)?;
        let path = root.join("inflight").join(format!("{pid}-{birth}"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(generation.as_encoded_bytes())?;
        file.sync_all()?;
        File::open(path.parent().unwrap())?.sync_all()?;
        Some((path, file))
    } else {
        None
    };
    let _ = LAUNCHER.set(launcher);
    Ok(Some(WriterLease {
        registration: None,
        _generation: pin,
        _lock: lock,
        _service: service_lock,
        admission,
        root,
        slot,
        unfinished,
    }))
}

static LAUNCHER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(crate) fn managed_launcher() -> io::Result<Option<PathBuf>> {
    if let Some(path) = LAUNCHER.get() {
        return Ok(Some(path.clone()));
    }
    Ok(identify()?.map(|(root, _)| root.join("swarm")))
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    match managed_launcher()? {
        Some(path) => Ok(path),
        None => std::env::current_exe(),
    }
}

const USAGE: &str = "usage: swarm upgrade [--stage|--activate [--carry]|--rollback|--unattended [--carry]] [--allow-downgrade] [--check-media] [--json] [--dist DIRECTORY]\n       swarm upgrade status\n       swarm restore [--dry-run]\n       --carry stops sessions and attempts to resume them. A refused resume can start fresh.";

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

fn parse(args: &[String]) -> Result<transaction::Options<'_>, String> {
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
    let operation = args.first().map(String::as_str).filter(|name| {
        matches!(
            *name,
            "status"
                | "stage"
                | "activate"
                | "rollback"
                | "seal-go-rollback"
                | "carry"
                | "carry-restore"
                | "restore"
        )
    });
    let args = if operation.is_some() {
        &args[1..]
    } else {
        args
    };
    if matches!(
        operation,
        Some("seal-go-rollback" | "carry" | "carry-restore")
    ) && !args.is_empty()
    {
        return Err("internal operation takes no options".into());
    }
    let mut set = std::collections::BTreeSet::new();
    let mut dist = None;
    let names = [BOOL, &["dist"]].concat();
    let parsed = crate::flags::options(args, &names, BOOL, |name, value| {
        if name == "dist" {
            if value.is_empty() || dist.replace(PathBuf::from(value)).is_some() {
                return Err("invalid or repeated --dist".into());
            }
        } else if crate::flags::parse_bool(name, value)? {
            set.insert(name.to_owned());
        } else if operation == Some(name) {
            return Err(format!("cannot disable the selected {name} operation"));
        } else {
            set.remove(name);
        }
        Ok(())
    })?;
    if !parsed.is_empty() {
        return Err("unexpected argument".into());
    }
    let mut steps = ["rollback", "activate", "unattended", "stage"]
        .into_iter()
        .filter(|name| set.contains(*name));
    let step = steps.next().or(operation).unwrap_or("check");
    if steps.next().is_some() || operation.is_some_and(|op| op != step) {
        return Err("select one upgrade operation".into());
    }
    let carry = set.contains("carry");
    if carry && !matches!(step, "activate" | "unattended")
        || set.contains("allow-downgrade")
            && (carry || !matches!(step, "check" | "stage" | "activate"))
        || set.contains("check-media") && !matches!(step, "stage" | "unattended")
        || dist.is_some() && !matches!(step, "check" | "stage" | "unattended")
        || set.contains("dry-run") && step != "restore"
        || step == "restore" && set.contains("json")
    {
        return Err(format!("incompatible options for {step}"));
    }
    Ok(transaction::Options {
        step,
        dist: dist.or_else(|| crate::ipc::env_path("SWARM_UPGRADE_DIST")),
        json: set.contains("json"),
        allow_downgrade: set.contains("allow-downgrade"),
        check_media: set.contains("check-media"),
        carry,
        dry_run: set.contains("dry-run"),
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
    let opts = match parse(&args) {
        Ok(opts) => opts,
        Err(problem) => {
            if !problem.is_empty() {
                eprintln!("{problem}");
            }
            eprintln!("{USAGE}");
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
            if opts.json {
                let value = if opts.step == "check" {
                    serde_json::json!({"Action":"refuse","Reason":detail,"Latest":"","Owner":owner,"RefuseOutcome":outcome})
                } else {
                    serde_json::json!({"installed":version,"owner":owner,"outcome":outcome,"detail":detail})
                };
                println!("{value}");
            } else if opts.step == "check" {
                println!("installed {version}, latest (unresolved): would refuse ({detail})");
            } else {
                println!("{outcome}: {detail}");
            }
            return Ok(0);
        };
        transaction::run(&root, &exe, opts)
    })();
    result.unwrap_or_else(|error| {
        eprintln!("swarm upgrade: {error}");
        1
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn callback_waits_for_admission_but_never_bypasses_it() {
        use std::{fs, io, thread, time::Duration};
        let root = crate::test_temp::root().join(crate::supervisor::runtime::random_id().unwrap());
        fs::create_dir(&root).unwrap();
        let barrier = super::pins::barrier(&root).unwrap();
        assert_eq!(
            super::admit_writer(&root, false).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        thread::scope(|scope| {
            let callback = scope.spawn(|| super::admit_writer(&root, true));
            thread::sleep(Duration::from_millis(50));
            assert!(!callback.is_finished());
            drop(barrier);
            let permit = callback.join().unwrap().unwrap();
            assert_eq!(
                super::pins::barrier(&root).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            drop(permit);
        });
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn carry_is_an_explicit_modifier_and_actions_cannot_override_each_other() {
        for (line, step, carry) in [
            ("activate --json", "activate", false),
            ("--activate -carry=false --json", "activate", false),
            ("activate --carry --json", "activate", true),
            ("--unattended --carry --json", "unattended", true),
            ("--stage --activate=false --json", "stage", false),
            ("status --rollback=false --json", "status", false),
        ] {
            let args: Vec<_> = line.split_whitespace().map(String::from).collect();
            let opts = super::parse(&args).unwrap();
            assert_eq!((opts.step, opts.carry, opts.json), (step, carry, true));
        }
        for line in [
            "--carry",
            "--stage --carry",
            "--rollback --carry",
            "--unattended --allow-downgrade",
            "--activate --carry --allow-downgrade",
            "status --activate",
            "stage --rollback",
            "--stage --activate",
            "--unattended --activate",
            "activate --activate=false",
            "activate --dist /other",
            "restore --dist /other",
            "carry --json",
        ] {
            let args: Vec<_> = line.split_whitespace().map(String::from).collect();
            assert!(super::parse(&args).is_err(), "{line}");
        }
    }

    #[test]
    fn dry_run_belongs_to_restore_alone() {
        let args = |line: &str| line.split(' ').map(Into::into).collect::<Vec<_>>();
        assert_eq!(super::run(&args("--activate --dry-run")), 2);
        assert_eq!(super::run(&args("restore --activate")), 2);
        assert_eq!(super::run(&args("restore --json")), 2);
    }
}
