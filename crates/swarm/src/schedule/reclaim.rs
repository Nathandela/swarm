//! Reclaims finished scheduled worktrees (ADR-043). Any doubt keeps the worktree.
use super::{
    Job, Result,
    store::{Occurrence, Store, zero_time},
    workspace::{self, git_within, overlaps, string_path},
};
use crate::supervisor::runtime;
use jiff::Timestamp;
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const SETTING: &str = "worktree-cleanup.json";
const KEEP_NEWEST: usize = 2;
const MIN_AGE_SECONDS: i64 = 48 * 60 * 60;
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const REMOVE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const OUTPUT_LIMIT: usize = 64 << 20;

/// Ignored directories that package managers and test tools recreate.
const REBUILDABLE: [&str; 6] = [
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".turbo",
];

const UNFINISHED: &str = "run is not finished and released";
const NEWEST: &str = "among the newest two of its job";
const RECENT: &str = "finished less than 48 hours ago";
const SHARED: &str = "another automation uses it";
const UNPROVEN: &str = "not provably the worktree the scheduler created";
const BUSY: &str = "Git operation, lock or worktree setting in place";
const INDEX: &str = "submodule or hidden index entry";
const DIRTY: &str = "uncommitted changes";
const IGNORED: &str = "ignored files that may not be rebuildable";
const STASHED: &str = "stash made from its branch";
const UNPUSHED: &str = "commits not on a remote or the source branch";
const USED: &str = "in use by a session, discussion or process";
const USERS_UNKNOWN: &str = "its users could not be verified";
const UNVERIFIED: &str = "Git state could not be verified";
const INTERRUPTED: &str = "an earlier removal was interrupted";

#[derive(Serialize)]
pub(crate) struct Preview {
    pub automatic: bool,
    pub worktrees: Vec<Row>,
}

/// Names a run by its opaque ID, never by path or content.
#[derive(Serialize)]
pub(crate) struct Row {
    pub run: String,
    pub status: &'static str,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated_bytes: Option<u64>,
}

/// Reports whether a session or discussion uses a path. An error keeps the worktree.
pub(crate) type InUse<'a> = &'a dyn Fn(&Path) -> Result<bool>;

pub(crate) fn enabled(state: &Path) -> io::Result<bool> {
    match runtime::read_json(&state.join(SETTING)) {
        Ok(value) if value == json!({"enabled":true}) => Ok(true),
        Ok(_) => Err(io::Error::other("unrecognized worktree cleanup setting")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

pub(crate) fn set_enabled(state: &Path, on: bool) -> io::Result<()> {
    if on {
        runtime::private_dir(state)?;
        return runtime::write_json(&state.join(SETTING), &json!({"enabled":true}));
    }
    match fs::remove_file(state.join(SETTING)) {
        Ok(()) => fs::File::open(state)?.sync_all(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

struct Candidate<'a> {
    run: &'a Occurrence,
    tree: PathBuf,
    present: bool,
    newest: bool,
}

/// Isolated worktrees that still exist, or whose recorded removal has not been confirmed.
fn candidates<'a>(state: &Path, runs: &'a [Occurrence]) -> Vec<Candidate<'a>> {
    let mut found: Vec<_> = runs
        .iter()
        .filter(|run| {
            !run.workspace.is_empty()
                && run.workspace != run.source_directory
                && run.workspace_reclaimed_at == zero_time()
        })
        .filter_map(|run| {
            let tree = workspace::assigned(state, run).ok()?;
            let present = match fs::symlink_metadata(&tree) {
                Ok(_) => true,
                Err(err) => err.kind() != io::ErrorKind::NotFound,
            };
            (present || run.workspace_removal_started_at != zero_time()).then_some(Candidate {
                run,
                tree,
                present,
                newest: false,
            })
        })
        .collect();
    found.sort_by_key(|c| std::cmp::Reverse(c.run.due_at.parse::<Timestamp>().ok()));
    let mut seen = BTreeMap::new();
    for candidate in found.iter_mut().filter(|c| c.present) {
        let count = seen.entry(&candidate.run.job_id).or_insert(0);
        candidate.newest = *count < KEEP_NEWEST;
        *count += 1;
    }
    found.reverse();
    found
}

/// What the schedule record alone says. None means the worktree itself must be checked.
fn record_blocker(
    candidate: &Candidate,
    runs: &[Occurrence],
    jobs: &[Job],
    now: Timestamp,
) -> Option<&'static str> {
    let Candidate { run, tree, .. } = candidate;
    let settled = |state: &str| {
        matches!(
            state,
            "complete" | "stopped" | "rejected" | "workspace_busy"
        )
    };
    let finished = match run.state.as_str() {
        "ready" => run.projected_at != zero_time() && run.released_at != zero_time(),
        // These states follow only a verified stop or refusal of every attempt.
        "incomplete" | "exhausted" => true,
        _ => false,
    };
    if !finished || run.attempts.is_empty() || !run.attempts.iter().all(|a| settled(&a.state)) {
        return Some(UNFINISHED);
    }
    if candidate.newest {
        return Some(NEWEST);
    }
    let Ok(outcome) = run.outcome_at() else {
        return Some(UNFINISHED);
    };
    if now.as_second() - outcome.max(run.released_at).as_second() < MIN_AGE_SECONDS {
        return Some(RECENT);
    }
    let shared = jobs
        .iter()
        .any(|job| overlaps(tree, Path::new(job.directory())))
        || runs.iter().any(|other| {
            other.id != run.id
                && other.reserves()
                && [&other.workspace, &other.source_directory]
                    .into_iter()
                    .any(|path| !path.is_empty() && overlaps(tree, Path::new(path)))
        });
    shared.then_some(SHARED)
}

fn blocker(
    state: &Path,
    candidate: &Candidate,
    runs: &[Occurrence],
    jobs: &[Job],
    now: Timestamp,
    in_use: InUse,
) -> Option<&'static str> {
    if let Some(reason) = record_blocker(candidate, runs, jobs, now) {
        return Some(reason);
    }
    if !candidate.present {
        return None;
    }
    let checked = git_blocker(state, candidate).unwrap_or(Some(UNVERIFIED));
    if checked.is_some() && candidate.run.workspace_removal_started_at != zero_time() {
        return Some(INTERRUPTED);
    }
    checked.or_else(|| {
        let used =
            in_use(&candidate.tree).and_then(|used| Ok(used || process_uses(&candidate.tree)?));
        match used {
            Ok(false) => None,
            Ok(true) => Some(USED),
            Err(_) => Some(USERS_UNKNOWN),
        }
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    git_within(dir, args, OUTPUT_LIMIT, GIT_TIMEOUT)
}

/// Checks everything that removal would lose. Git repeats its own checks when it removes.
fn git_blocker(state: &Path, candidate: &Candidate) -> Result<Option<&'static str>> {
    let Candidate { run, tree, .. } = candidate;
    let source = Path::new(&run.source_directory);
    let private = |path: &Path| -> io::Result<bool> {
        let meta = fs::symlink_metadata(path)?;
        // SAFETY: geteuid has no arguments or side effects.
        Ok(meta.is_dir() && meta.uid() == unsafe { libc::geteuid() })
    };
    let root = workspace::root(state)?;
    if !private(&root)?
        || fs::symlink_metadata(&root)?.mode() & 0o077 != 0
        || !private(tree)?
        || fs::canonicalize(tree)? != *tree
    {
        return Ok(Some(UNPROVEN));
    }
    let locate = |dir: &Path, what: &str| {
        git(dir, &["rev-parse", "--path-format=absolute", what]).map(PathBuf::from)
    };
    let common = locate(source, "--git-common-dir")?;
    let admin = locate(tree, "--git-dir")?;
    if locate(tree, "--git-common-dir")? != common
        || locate(tree, "--show-toplevel")? != *tree
        || admin.parent() != Some(&common.join("worktrees"))
    {
        return Ok(Some(UNPROVEN));
    }

    for name in [
        "locked",
        "index.lock",
        "HEAD.lock",
        "config.worktree",
        "modules",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        match fs::symlink_metadata(admin.join(name)) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            _ => return Ok(Some(BUSY)),
        }
    }
    let private_refs = ["refs/worktree", "refs/bisect", "refs/rewritten"];
    if !git(tree, &[&["for-each-ref"], &private_refs[..]].concat())?.is_empty() {
        return Ok(Some(BUSY));
    }

    // Status does not report files behind these index flags.
    let index = git(tree, &["ls-files", "-v", "--stage", "-z"])?;
    if index
        .split_terminator('\0')
        .any(|entry| !entry.starts_with("H 100") && !entry.starts_with("H 120"))
    {
        return Ok(Some(INDEX));
    }

    let status = git(
        tree,
        &[
            "-c",
            "core.fsmonitor=false",
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ],
    )?;
    let entries: Vec<_> = status.split_terminator('\0').collect();
    if entries.iter().any(|entry| !entry.starts_with("!! ")) {
        return Ok(Some(DIRTY));
    }
    // Git exits with an error when the setting is absent.
    let named = git(
        source,
        &["config", "--local", "--get-all", "swarm.rebuildable"],
    )
    .unwrap_or_default();
    let rebuildable = |path: &Path| {
        path.components()
            .any(|part| REBUILDABLE.iter().any(|name| part.as_os_str() == *name))
            || named
                .lines()
                .any(|name| !name.is_empty() && path.starts_with(name))
    };
    if !entries
        .iter()
        .all(|entry| rebuildable(Path::new(&entry[3..])))
    {
        return Ok(Some(IGNORED));
    }

    let branch = |dir: &Path| git(dir, &["symbolic-ref", "-q", "HEAD"]).ok();
    let created = format!("swarm/automation/{}", run.id);
    let current = branch(tree).unwrap_or_default();
    let current = current.trim_start_matches("refs/heads/");
    // Some Git versions name only the last component of the branch.
    let short = |name: &str| name.rsplit('/').next().unwrap_or_default().to_owned();
    let names = [
        current.to_owned(),
        short(current),
        short(&created),
        created,
        "(no branch)".into(),
    ];
    let stashes = git(tree, &["stash", "list", "--format=%gs"])?;
    if stashes.lines().any(|line| {
        line.split_once("n ").is_none_or(|(_, rest)| {
            names
                .iter()
                .any(|name| !name.is_empty() && rest.starts_with(&format!("{name}:")))
        })
    }) {
        return Ok(Some(STASHED));
    }

    // The worktree's own reflog goes with it, so commits it alone remembers count too.
    let mut commits = BTreeSet::from([git(tree, &["rev-parse", "--verify", "HEAD^{commit}"])?]);
    match fs::read_to_string(admin.join("logs/HEAD")) {
        Ok(log) => commits.extend(
            log.lines()
                .flat_map(|line| line.split(' ').take(2))
                .filter(|id| id.bytes().any(|b| b != b'0'))
                .map(str::to_owned),
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    if commits.len() > 2000 {
        return Ok(Some(UNPUSHED));
    }
    let merged = branch(source);
    let mut query = vec!["rev-list", "--max-count=1"];
    query.extend(commits.iter().map(String::as_str));
    query.extend(["--not", "--remotes"]);
    query.extend(merged.as_deref());
    Ok((!git(tree, &query)?.is_empty()).then_some(UNPUSHED))
}

/// Looks for a process working in, running from or holding a file of the worktree. Processes of
/// other accounts and protected ones cannot be inspected.
#[cfg(target_os = "linux")]
fn process_uses(tree: &Path) -> Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let process = entry?.path();
        if !process
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().iter().all(u8::is_ascii_digit))
        {
            continue;
        }
        let open = fs::read_dir(process.join("fd"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|fd| fd.path());
        if [process.join("cwd"), process.join("exe")]
            .into_iter()
            .chain(open)
            .any(|link| fs::read_link(link).is_ok_and(|path| path.starts_with(tree)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(not(target_os = "linux"))]
fn process_uses(tree: &Path) -> Result<bool> {
    let mut command = std::process::Command::new("/usr/sbin/lsof");
    command.args(["-n", "-P", "-w", "-F", "n"]);
    let open = workspace::bounded(command, "lsof", OUTPUT_LIMIT, GIT_TIMEOUT)?;
    Ok(open
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .any(|path| Path::new(path).starts_with(tree)))
}

fn allocated(tree: &Path, deadline: Instant) -> Option<u64> {
    let mut total = 0;
    let mut pending = vec![tree.to_owned()];
    while let Some(path) = pending.pop() {
        if Instant::now() >= deadline {
            return None;
        }
        let meta = fs::symlink_metadata(&path).ok()?;
        total += meta.blocks() * 512;
        if meta.is_dir() {
            for entry in fs::read_dir(&path).ok()? {
                pending.push(entry.ok()?.path());
            }
        }
    }
    Some(total)
}

fn open(state: &Path) -> Result<Option<(PathBuf, Store)>> {
    let Some(store) = Store::existing(state, Path::new("/etc/localtime"))? else {
        return Ok(None);
    };
    Ok(Some((fs::canonicalize(state)?, store)))
}

/// Read-only. None when this state directory has no schedule catalog.
pub(crate) fn preview(state: &Path, now: Timestamp, in_use: InUse) -> Result<Option<Preview>> {
    let Some((state, store)) = open(state)? else {
        return Ok(None);
    };
    let (runs, jobs) = (store.runs()?, store.jobs()?);
    let deadline = Instant::now() + Duration::from_secs(20);
    let worktrees = candidates(&state, &runs)
        .iter()
        .map(|candidate| {
            let blocker = blocker(&state, candidate, &runs, &jobs, now, in_use);
            Row {
                run: candidate.run.id.clone(),
                status: if blocker.is_some() {
                    "kept"
                } else {
                    "eligible"
                },
                reason: blocker.unwrap_or("finished, clean and pushed"),
                allocated_bytes: allocated(&candidate.tree, deadline),
            }
        })
        .collect();
    Ok(Some(Preview {
        automatic: enabled(&state)?,
        worktrees,
    }))
}

/// Removes at most one eligible worktree and returns its run. `hold` must stop new sessions from
/// starting in the path before the checks begin, or return false.
pub(crate) fn sweep(
    state: &Path,
    now: Timestamp,
    in_use: InUse,
    hold: &dyn Fn(&Path) -> bool,
) -> Result<Option<String>> {
    let Some((state, store)) = open(state)? else {
        return Ok(None);
    };
    let (runs, jobs) = (store.runs()?, store.jobs()?);
    for candidate in candidates(&state, &runs) {
        if record_blocker(&candidate, &runs, &jobs, now).is_some() {
            continue;
        }
        if !hold(&candidate.tree) {
            return Ok(None);
        }
        if blocker(&state, &candidate, &runs, &jobs, now, in_use).is_none() {
            remove(&store, &candidate, now)?;
            return Ok(Some(candidate.run.id.clone()));
        }
    }
    Ok(None)
}

fn remove(store: &Store, candidate: &Candidate, now: Timestamp) -> Result<()> {
    let Candidate { run, tree, .. } = candidate;
    let source = Path::new(&run.source_directory);
    let path = string_path(tree)?;
    store.update(&run.id, |run| {
        if run.workspace_removal_started_at == zero_time() {
            run.workspace_removal_started_at = now;
        }
        Ok(())
    })?;
    let registered = git(source, &["worktree", "list", "--porcelain"])?
        .lines()
        .any(|line| line.strip_prefix("worktree ") == Some(path));
    if registered {
        let args = ["worktree", "remove", path];
        git_within(source, &args, OUTPUT_LIMIT, REMOVE_TIMEOUT)?;
    }
    match fs::symlink_metadata(tree) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        _ => return Err("worktree is still present after removal".into()),
    }
    store.update(&run.id, |run| {
        run.workspace_reclaimed_at = now;
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
