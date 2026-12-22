use super::*;
use crate::schedule::{
    Calendar, Spec, Temp, id,
    store::{Attempt, Completion, Occurrence, Store},
    workspace,
};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
};

const START: &str = "2026-01-01T12:00:00Z";

fn at(hours: i64) -> Timestamp {
    START.parse::<Timestamp>().unwrap() + jiff::SignedDuration::from_hours(hours)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@invalid.example",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub(crate) struct Fixture {
    dir: Temp,
    pub(crate) state: PathBuf,
    repo: PathBuf,
    store: Store,
    job: String,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let dir = Temp::new();
        let (state, repo) = (dir.0.join("state"), dir.0.join("repo"));
        let store = Store::open(&state, Path::new("/etc/localtime")).unwrap();
        git(&dir.0, &["init", "-q", "--bare", "remote.git"]);
        git(&dir.0, &["init", "-q", "-b", "main", "repo"]);
        fs::write(repo.join("file.txt"), "one\n").unwrap();
        fs::write(
            repo.join(".gitignore"),
            "node_modules/\n__pycache__/\n.env\nbuilt/\n",
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        let remote = dir.0.join("remote.git");
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "origin", "main"]);
        let job = store
            .create(
                Spec {
                    name: "Fixture".into(),
                    prompt: "Work".into(),
                    directory: repo.to_str().unwrap().into(),
                    authority: "agent-default".into(),
                    workspace: "worktree".into(),
                    agents: vec!["codex".into()],
                    calendar: Calendar {
                        kind: "cron".into(),
                        time_zone: "UTC".into(),
                        cron: "* * * * *".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                at(0),
                true,
            )
            .unwrap()
            .id;
        Self {
            dir,
            state,
            repo,
            store,
            job,
        }
    }

    /// A finished run whose worktree does not exist yet.
    fn record(&self, hour: i64) -> (Occurrence, PathBuf) {
        let run = self
            .store
            .claim_manual(&self.job, &id(at(hour)).unwrap(), at(hour))
            .unwrap();
        let (source, work) = workspace::describe(&self.state, &run, true).unwrap();
        let run = self
            .store
            .update(&run.id, |run| {
                run.source_directory = source;
                run.workspace = work;
                run.state = "ready".into();
                run.completion = Some(Completion {
                    summary: "Done".into(),
                    links: Vec::new(),
                });
                run.completed_at = at(hour);
                run.projected_at = at(hour);
                run.released_at = at(hour);
                run.attempts.push(Attempt {
                    id: id(at(hour)).unwrap(),
                    agent: "codex".into(),
                    session_id: "fixture/worker".into(),
                    state: "complete".into(),
                    started_at: at(hour),
                    updated_at: at(hour),
                    ..Default::default()
                });
                Ok(())
            })
            .unwrap();
        let tree = workspace::assigned(&self.state, &run).unwrap();
        (run, tree)
    }

    /// A run whose worker finished at the given hour, with one pushed commit.
    fn finished(&self, hour: i64) -> (String, PathBuf) {
        let (run, tree) = self.record(hour);
        workspace::ensure(&self.state, &run).unwrap();
        fs::write(tree.join("work.txt"), &run.id).unwrap();
        git(&tree, &["add", "."]);
        git(&tree, &["commit", "-qm", "work"]);
        git(&tree, &["push", "-q", "origin", "HEAD"]);
        (run.id, tree)
    }

    /// Two later runs, so earlier ones are not among the newest two. Only their presence counts,
    /// and plain directories keep the number of Git processes in the suite down.
    fn newer(&self) {
        for hour in [60, 61] {
            fs::create_dir_all(self.record(hour).1).unwrap();
        }
    }

    pub(crate) fn oldest(&self) -> (String, PathBuf) {
        let oldest = self.finished(0);
        self.newer();
        oldest
    }

    fn sweep(&self) -> Option<String> {
        sweep(&self.state, at(72), &|_| Ok(false), &|_| true).unwrap()
    }

    fn row(&self, run: &str, now: Timestamp, used: bool) -> (&'static str, &'static str) {
        preview(&self.state, now, &|_| Ok(used))
            .unwrap()
            .expect("a schedule catalog")
            .worktrees
            .into_iter()
            .find(|row| row.run == run)
            .map(|row| (row.status, row.reason))
            .expect("a listed worktree")
    }

    #[track_caller]
    fn all_kept(&self, runs: &[(String, &str)]) {
        self.newer();
        let shown = preview(&self.state, at(72), &|_| Ok(false))
            .unwrap()
            .unwrap();
        for (run, reason) in runs {
            let row = shown.worktrees.iter().find(|row| row.run == *run).unwrap();
            assert_eq!((row.status, row.reason), ("kept", *reason));
        }
        assert_eq!(self.sweep(), None);
    }

    #[track_caller]
    fn kept(&self, run: &str, tree: &Path, reason: &str) {
        assert_eq!(self.row(run, at(72), false), ("kept", reason));
        assert_eq!(self.sweep(), None);
        assert!(fs::symlink_metadata(tree).is_ok());
    }
}

#[test]
fn a_finished_pushed_worktree_is_removed_and_its_branch_and_history_stay() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    fs::create_dir_all(tree.join("node_modules/pkg")).unwrap();
    fs::write(tree.join("node_modules/pkg/index.js"), "x").unwrap();
    let head = git(&tree, &["rev-parse", "HEAD"]);
    assert_eq!(f.row(&run, at(72), false).0, "eligible");
    assert!(tree.exists(), "preview must not change anything");
    let shown = preview(&f.state, at(72), &|_| Ok(false)).unwrap();
    let shown = serde_json::to_string(&shown).unwrap();
    assert!(!shown.contains(f.dir.0.to_str().unwrap()), "{shown}");

    assert_eq!(f.sweep(), Some(run.clone()));

    assert!(!tree.exists());
    let branch = format!("swarm/automation/{run}");
    assert_eq!(git(&f.repo, &["rev-parse", &branch]), head);
    assert!(!git(&f.repo, &["worktree", "list"]).contains(&run));
    let saved = f.store.occurrence(&run).unwrap();
    assert_eq!(saved.workspace_reclaimed_at, at(72));
    assert_eq!(Path::new(&saved.workspace), tree);
    assert_eq!(saved.state, "ready");
    assert_eq!(f.store.history(&f.job).unwrap().len(), 3);
    assert_eq!(f.sweep(), None, "the newest two stay");
}

#[test]
fn one_sweep_removes_at_most_one_worktree() {
    let f = Fixture::new();
    let first = f.finished(0).1;
    f.finished(1);
    f.newer();
    let remaining = || fs::read_dir(first.parent().unwrap()).unwrap().count();
    assert!(f.sweep().is_some());
    assert_eq!(remaining(), 3);
    assert!(f.sweep().is_some());
    assert_eq!(remaining(), 2);
}

#[test]
fn the_newest_two_and_anything_younger_than_48_hours_stay() {
    let f = Fixture::new();
    let (old, _) = f.finished(0);
    let (middle, _) = f.finished(10);
    let (new, _) = f.finished(20);
    let now = at(1000);
    assert_eq!(f.row(&old, now, false).0, "eligible");
    for run in [&middle, &new] {
        assert_eq!(
            f.row(run, now, false),
            ("kept", "among the newest two of its job")
        );
    }
    let recent = ("kept", "finished less than 48 hours ago");
    assert_eq!(f.row(&old, at(47), false), recent);
    assert_eq!(f.row(&old, at(-1), false), recent);
    assert_eq!(f.row(&old, at(49), false).0, "eligible");
}

#[test]
fn an_unfinished_or_unreleased_run_stays() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    for state in ["working", "needs-input", "attention", "queued", "blocked"] {
        f.store
            .update(&run, |run| {
                run.state = state.into();
                Ok(())
            })
            .unwrap();
        f.kept(&run, &tree, "run is not finished and released");
    }
    let f = Fixture::new();
    let run = f
        .store
        .claim_manual(&f.job, &id(at(0)).unwrap(), at(0))
        .unwrap();
    let (source, work) = workspace::describe(&f.state, &run, true).unwrap();
    let run = f
        .store
        .update(&run.id, |run| {
            (run.source_directory, run.workspace) = (source, work);
            run.state = "ready".into();
            Ok(())
        })
        .unwrap();
    workspace::ensure(&f.state, &run).unwrap();
    f.newer();
    let tree = PathBuf::from(&run.workspace);
    f.kept(&run.id, &tree, "run is not finished and released");
}

#[test]
fn a_stopped_incomplete_run_is_released_without_a_release_time() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    let set = |attempt: &str| {
        f.store
            .update(&run, |run| {
                run.state = "incomplete".into();
                run.attempts[0].state = attempt.into();
                Ok(())
            })
            .unwrap();
    };
    set("unknown");
    f.kept(&run, &tree, "run is not finished and released");
    set("stopped");
    assert_eq!(f.sweep(), Some(run));
}

#[test]
fn uncommitted_work_and_unknown_ignored_files_stay() {
    type Change = fn(&Path);
    let cases: [(Change, &str); 7] = [
        (
            |t| fs::write(t.join("file.txt"), "edited").unwrap(),
            "uncommitted changes",
        ),
        (
            |t| {
                fs::write(t.join("file.txt"), "staged").unwrap();
                git(t, &["add", "file.txt"]);
            },
            "uncommitted changes",
        ),
        (
            |t| fs::write(t.join("note.md"), "new").unwrap(),
            "uncommitted changes",
        ),
        (
            |t| fs::write(t.join(".env"), "KEY=1").unwrap(),
            "ignored files that may not be rebuildable",
        ),
        (
            |t| {
                fs::create_dir(t.join("built")).unwrap();
                fs::write(t.join("built/app"), "x").unwrap();
            },
            "ignored files that may not be rebuildable",
        ),
        (
            |t| {
                git(t, &["update-index", "--skip-worktree", "file.txt"]);
                fs::write(t.join("file.txt"), "hidden").unwrap();
            },
            "submodule or hidden index entry",
        ),
        (
            |t| {
                git(t, &["update-index", "--assume-unchanged", "file.txt"]);
                fs::write(t.join("file.txt"), "hidden").unwrap();
            },
            "submodule or hidden index entry",
        ),
    ];
    let f = Fixture::new();
    let kept = cases.map(|(change, reason)| {
        let (run, tree) = f.finished(0);
        change(&tree);
        (run, reason)
    });
    f.all_kept(&kept);
}

#[test]
fn an_owner_can_name_more_rebuildable_paths() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    fs::create_dir_all(tree.join("src/__pycache__")).unwrap();
    fs::write(tree.join("src/__pycache__/a.pyc"), "x").unwrap();
    fs::create_dir(tree.join("built")).unwrap();
    fs::write(tree.join("built/app"), "x").unwrap();
    git(&f.repo, &["config", "--add", "swarm.rebuildable", ""]);
    git(&f.repo, &["config", "--add", "swarm.rebuildable", "buil"]);
    f.kept(&run, &tree, "ignored files that may not be rebuildable");
    git(&f.repo, &["config", "--add", "swarm.rebuildable", "built"]);
    assert_eq!(f.sweep(), Some(run));
}

#[test]
fn commits_that_exist_nowhere_else_stay() {
    type Change = fn(&Path);
    let cases: [Change; 3] = [
        |t| {
            git(t, &["commit", "-q", "--allow-empty", "-m", "local"]);
        },
        |t| {
            git(t, &["checkout", "-q", "--detach"]);
            git(t, &["commit", "-q", "--allow-empty", "-m", "detached"]);
        },
        |t| {
            git(t, &["checkout", "-q", "--detach"]);
            git(t, &["commit", "-q", "--allow-empty", "-m", "abandoned"]);
            git(t, &["checkout", "-q", "-"]);
        },
    ];
    let f = Fixture::new();
    let kept = cases.map(|change| {
        let (run, tree) = f.finished(0);
        change(&tree);
        (run, "commits not on a remote or the source branch")
    });
    f.all_kept(&kept);
}

#[test]
fn a_renamed_branch_merged_into_the_source_branch_is_enough() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    git(&tree, &["checkout", "-qb", "nightly/fix"]);
    git(&tree, &["commit", "-q", "--allow-empty", "-m", "local"]);
    f.kept(&run, &tree, "commits not on a remote or the source branch");
    git(
        &f.repo,
        &["merge", "-q", "--no-ff", "-m", "m", "nightly/fix"],
    );
    assert_eq!(f.sweep(), Some(run));
    git(&f.repo, &["rev-parse", "--verify", "nightly/fix"]);
}

#[test]
fn unfinished_git_operations_locks_submodules_and_stashes_stay() {
    fn admin(tree: &Path) -> PathBuf {
        git(tree, &["rev-parse", "--absolute-git-dir"]).into()
    }
    type Change = fn(&Fixture, &Path);
    let busy = "Git operation, lock or worktree setting in place";
    let cases: [(Change, &str); 8] = [
        (
            |f, t| {
                git(&f.repo, &["worktree", "lock", t.to_str().unwrap()]);
            },
            busy,
        ),
        (
            |_, t| fs::write(admin(t).join("index.lock"), "").unwrap(),
            busy,
        ),
        (
            |_, t| {
                let head = git(t, &["rev-parse", "HEAD"]);
                fs::write(admin(t).join("MERGE_HEAD"), head).unwrap();
            },
            busy,
        ),
        (
            |_, t| fs::create_dir(admin(t).join("rebase-merge")).unwrap(),
            busy,
        ),
        (
            |_, t| fs::write(admin(t).join("BISECT_LOG"), "").unwrap(),
            busy,
        ),
        (
            |_, t| {
                git(t, &["update-ref", "refs/worktree/keep", "HEAD"]);
            },
            busy,
        ),
        (
            |f, t| {
                let remote = f.dir.0.join("remote.git");
                git(
                    t,
                    &[
                        "submodule",
                        "--quiet",
                        "add",
                        "-b",
                        "main",
                        remote.to_str().unwrap(),
                        "sub",
                    ],
                );
                git(t, &["commit", "-qm", "sub"]);
                git(t, &["push", "-q", "origin", "HEAD"]);
            },
            busy,
        ),
        (
            |_, t| {
                fs::write(t.join("file.txt"), "wip").unwrap();
                git(t, &["stash", "push", "-q"]);
            },
            "stash made from its branch",
        ),
    ];
    let f = Fixture::new();
    let kept = cases.map(|(change, reason)| {
        let (run, tree) = f.finished(0);
        change(&f, &tree);
        (run, reason)
    });
    f.all_kept(&kept);
}

#[test]
fn a_stash_holds_a_worktree_unless_it_names_another_branch() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    fs::write(f.repo.join("file.txt"), "wip").unwrap();
    git(&f.repo, &["stash", "push", "-q"]);
    assert_eq!(f.row(&run, at(72), false).0, "eligible");
    git(&tree, &["checkout", "-q", "--detach"]);
    fs::write(tree.join("file.txt"), "wip").unwrap();
    git(&tree, &["stash", "push", "-qm", "named"]);
    f.kept(&run, &tree, "stash made from its branch");
}

#[test]
fn a_replaced_or_foreign_directory_stays() {
    let unproven = "not provably the worktree the scheduler created";
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    let moved = f.dir.0.join("moved");
    fs::rename(&tree, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &tree).unwrap();
    f.kept(&run, &tree, unproven);
    assert!(moved.join("file.txt").exists());

    let f = Fixture::new();
    let (run, tree) = f.oldest();
    fs::remove_dir_all(&tree).unwrap();
    git(
        &f.dir.0,
        &["clone", "-q", "remote.git", tree.to_str().unwrap()],
    );
    f.kept(&run, &tree, unproven);
}

#[test]
fn runs_in_the_source_checkout_are_never_listed() {
    let f = Fixture::new();
    f.oldest();
    let run = f
        .store
        .claim_manual(&f.job, &id(at(0)).unwrap(), at(0))
        .unwrap();
    let source = f.repo.to_str().unwrap().to_owned();
    f.store
        .update(&run.id, |run| {
            run.source_directory = source.clone();
            run.workspace = source;
            run.state = "incomplete".into();
            Ok(())
        })
        .unwrap();
    let rows = preview(&f.state, at(72), &|_| Ok(false)).unwrap().unwrap();
    assert!(rows.worktrees.iter().all(|row| row.run != run.id));
    f.sweep();
    assert!(f.repo.join("file.txt").exists());
}

#[test]
fn a_run_in_a_subdirectory_reclaims_its_whole_worktree_only() {
    let f = Fixture::new();
    fs::create_dir(f.repo.join("sub")).unwrap();
    fs::write(f.repo.join("sub/a"), "a").unwrap();
    git(&f.repo, &["add", "."]);
    git(&f.repo, &["commit", "-qm", "sub"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);
    f.newer();
    let run = f
        .store
        .claim_manual(&f.job, &id(at(0)).unwrap(), at(0))
        .unwrap();
    let (_, work) = workspace::describe(&f.state, &run, true).unwrap();
    let run = f
        .store
        .update(&run.id, |run| {
            run.source_directory = f.repo.join("sub").to_str().unwrap().into();
            run.workspace = format!("{work}/sub");
            run.state = "incomplete".into();
            run.attempts.push(Attempt {
                id: id(at(0)).unwrap(),
                state: "stopped".into(),
                started_at: at(0),
                updated_at: at(0),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    workspace::ensure(&f.state, &run).unwrap();
    assert_eq!(f.sweep(), Some(run.id));
    assert!(!Path::new(&work).exists());
    assert!(f.repo.join("sub/a").exists());
}

#[test]
fn anything_using_the_worktree_keeps_it() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    let used = "in use by a session, discussion or process";
    assert_eq!(f.row(&run, at(72), true), ("kept", used));
    let failed = |_: &Path| -> Result<bool> { Err("unreadable".into()) };
    assert_eq!(sweep(&f.state, at(72), &failed, &|_| true).unwrap(), None);
    let rows = preview(&f.state, at(72), &failed).unwrap().unwrap();
    let reasons: Vec<_> = rows.worktrees.iter().map(|row| row.reason).collect();
    assert!(reasons.contains(&"its users could not be verified"));
    let refused = sweep(&f.state, at(72), &|_| Ok(false), &|_| false).unwrap();
    assert_eq!(refused, None);

    let mut process = Command::new("sleep")
        .arg("60")
        .current_dir(&tree)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let row = f.row(&run, at(72), false);
    process.kill().unwrap();
    process.wait().unwrap();
    assert_eq!(row, ("kept", used));

    let mut spec = f.store.job(&f.job).unwrap().spec;
    spec.directory = tree.to_str().unwrap().into();
    f.store.create(spec, at(0), true).unwrap();
    f.kept(&run, &tree, "another automation uses it");
}

#[test]
fn a_crash_after_removal_is_recorded_on_the_next_sweep() {
    for registered in [false, true] {
        let f = Fixture::new();
        let (run, tree) = f.oldest();
        f.store
            .update(&run, |run| {
                run.workspace_removal_started_at = at(70);
                Ok(())
            })
            .unwrap();
        if registered {
            fs::remove_dir_all(&tree).unwrap();
        } else {
            git(&f.repo, &["worktree", "remove", tree.to_str().unwrap()]);
        }
        let gone = |_: &Path| -> Result<bool> { Err("nothing to inspect".into()) };
        let swept = sweep(&f.state, at(72), &gone, &|_| true).unwrap();
        assert_eq!(swept, Some(run.clone()));
        assert!(!git(&f.repo, &["worktree", "list"]).contains(&run));
        let saved = f.store.occurrence(&run).unwrap();
        assert_eq!(saved.workspace_removal_started_at, at(70));
        assert_eq!(saved.workspace_reclaimed_at, at(72));
    }
}

#[test]
fn a_partly_removed_worktree_is_kept_and_named() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    f.store
        .update(&run, |run| {
            run.workspace_removal_started_at = at(70);
            Ok(())
        })
        .unwrap();
    fs::remove_file(tree.join("file.txt")).unwrap();
    f.kept(&run, &tree, "an earlier removal was interrupted");
}

#[test]
fn a_worktree_someone_else_removed_is_neither_listed_nor_marked() {
    let f = Fixture::new();
    let (run, tree) = f.oldest();
    git(&f.repo, &["worktree", "remove", tree.to_str().unwrap()]);
    let rows = preview(&f.state, at(72), &|_| Ok(false)).unwrap().unwrap();
    assert_eq!(rows.worktrees.len(), 2);
    assert_eq!(f.sweep(), None);
    let saved = serde_json::to_value(f.store.occurrence(&run).unwrap()).unwrap();
    assert!(saved.get("workspace_reclaimed_at").is_none());
}

#[test]
fn the_setting_is_off_until_enabled_and_a_damaged_one_is_an_error() {
    let f = Fixture::new();
    assert!(!enabled(&f.state).unwrap());
    set_enabled(&f.state, true).unwrap();
    assert!(enabled(&f.state).unwrap());
    set_enabled(&f.state, false).unwrap();
    set_enabled(&f.state, false).unwrap();
    assert!(!enabled(&f.state).unwrap());
    set_enabled(&f.state, true).unwrap();
    fs::write(f.state.join(SETTING), "{\"enabled\":\"yes\"}").unwrap();
    assert!(enabled(&f.state).is_err());
}
