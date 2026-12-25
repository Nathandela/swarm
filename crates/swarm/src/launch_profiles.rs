//! Optional per-provider profiles for interactive launches.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) const CAP: &str = "launch-profile-v1";
pub(crate) const DEFAULT: &str = "default";

fn root() -> io::Result<PathBuf> {
    env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".config/swarm"))
        .ok_or_else(|| io::Error::other("profile requires an absolute home directory"))
}

fn valid(name: &str) -> bool {
    name != DEFAULT
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

fn discover(root: &Path, provider: &str) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(root.join("profiles").join(provider))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let file = entry.file_name();
            let name = file.to_str()?.strip_suffix(".toml")?;
            valid(name).then(|| name.to_owned())
        })
        .collect();
    names.sort();
    if !names.is_empty() {
        names.insert(0, DEFAULT.to_owned());
    }
    names
}

pub(crate) fn choices(provider: &str) -> Vec<String> {
    root()
        .map(|root| discover(&root, provider))
        .unwrap_or_default()
}

fn binding(root: &Path, name: &str) -> io::Result<(Value, PathBuf)> {
    if !valid(name) {
        return Err(io::Error::other("invalid launch profile name"));
    }
    let path = root.join("profiles/claude").join(format!("{name}.toml"));
    let contents = crate::environment::private_text(&path).map_err(|err| {
        io::Error::other(format!("cannot read profile {name} (use chmod 600): {err}"))
    })?;
    let hash = format!("{:x}", Sha256::digest(contents));
    Ok((json!({"name":name,"sha256":hash}), path))
}

pub(crate) fn bind(
    provider: &str,
    environment: &[(String, String)],
    name: &str,
) -> io::Result<Value> {
    if provider != "claude" {
        return Err(io::Error::other("launch profiles require Claude"));
    }
    let root = root()?;
    if environment
        .iter()
        .rev()
        .find(|(key, _)| key == "HOME")
        .is_none_or(|(_, home)| Path::new(home).join(".config/swarm") != root)
    {
        return Err(io::Error::other(
            "profile requires the supervisor's home directory",
        ));
    }
    let launcher = root.join("profile-launcher");
    if !launcher.is_file() {
        return Err(io::Error::other("missing ~/.config/swarm/profile-launcher"));
    }
    Ok(binding(&root, name)?.0)
}

fn checked_path(root: &Path, saved: &Value) -> io::Result<PathBuf> {
    let (current, path) = binding(root, crate::ipc::field(saved, "name"))?;
    if current != *saved {
        return Err(io::Error::other("launch profile changed since selection"));
    }
    Ok(path)
}

pub(crate) fn command(saved: &Value, executable: &Path) -> io::Result<Command> {
    build_command(&root()?, saved, executable)
}

fn build_command(root: &Path, saved: &Value, executable: &Path) -> io::Result<Command> {
    let path = checked_path(root, saved)?;
    let mut child = Command::new(root.join("profile-launcher"));
    child
        .args(["run", "--config"])
        .arg(path)
        .arg("--")
        .arg(executable);
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn profiles_are_local_sorted_and_bound_to_the_selected_file() -> io::Result<()> {
        let root = crate::test_temp::root().join(crate::supervisor::runtime::random_id()?);
        let dir = root.join("profiles/claude");
        assert!(discover(&root, "claude").is_empty());
        fs::create_dir_all(&dir)?;
        for name in [
            "work.toml",
            "default.toml",
            "alpha.toml",
            ".hidden.toml",
            "x.json",
        ] {
            fs::write(dir.join(name), "mode = 1")?;
        }
        symlink("work.toml", dir.join("linked.toml"))?;
        assert_eq!(discover(&root, "claude"), ["default", "alpha", "work"]);
        assert!(discover(&root, "codex").is_empty());
        for name in ["../work", "default", "", "linked", "/tmp/x", "a/b"] {
            assert!(binding(&root, name).is_err());
        }
        let file = dir.join("work.toml");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        let (saved, _) = binding(&root, "work")?;
        assert!(!saved.to_string().contains("mode"));
        let exe = Path::new("/path with space/claude");
        let cmd = build_command(&root, &saved, exe)?;
        assert_eq!(cmd.get_program(), root.join("profile-launcher"));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "run",
                "--config",
                file.to_str().unwrap(),
                "--",
                exe.to_str().unwrap()
            ]
        );
        fs::write(&file, "mode = 2")?;
        assert!(build_command(&root, &saved, exe).is_err());
        fs::remove_file(file)?;
        assert!(build_command(&root, &saved, exe).is_err());
        fs::remove_dir_all(root)
    }
}
