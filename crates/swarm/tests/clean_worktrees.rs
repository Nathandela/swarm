mod support;

use std::{fs, path::Path, process::Command};

fn clean(home: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(support::executable())
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("SWARM_DAEMON_STATE", home.join("state"))
        .arg("clean")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8(out.stdout).unwrap(),
        String::from_utf8(out.stderr).unwrap(),
    )
}

#[test]
fn automatic_worktree_cleanup_is_an_explicit_saved_choice() {
    let home = std::env::temp_dir().join(format!("sw-clean-auto-{}", std::process::id()));
    fs::create_dir(&home).unwrap();
    let setting = home.join("state/worktree-cleanup.json");

    let (code, _, stderr) = clean(&home, &["--auto", "maybe"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("--auto takes on or off"), "{stderr}");
    let (code, _, stderr) = clean(&home, &["--auto", "on", "--apply"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("--auto"), "{stderr}");
    assert!(!home.join("state").exists());

    let (code, stdout, _) = clean(&home, &["--auto", "on"]);
    assert_eq!(code, Some(0));
    assert_eq!(stdout, "automatic worktree cleanup: on\n");
    assert!(setting.exists());
    let (code, stdout, _) = clean(&home, &["--auto", "off"]);
    assert_eq!(code, Some(0));
    assert_eq!(stdout, "automatic worktree cleanup: off\n");
    assert!(!setting.exists());

    // Without a schedule catalog the existing report is unchanged.
    let (code, stdout, _) = clean(&home, &["--json"]);
    assert_eq!(code, Some(0));
    assert!(!stdout.contains("worktrees"), "{stdout}");
    fs::remove_dir_all(home).unwrap();
}
