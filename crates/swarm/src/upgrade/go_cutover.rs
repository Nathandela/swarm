//! Bind a managed preview to the Go bridge's active launcher and stopped state.
use super::{archive, identify, invalid, managed_candidate, owner_file};
use crate::{ipc, supervisor::runtime};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const BINDING: &str = ".swarm-go-cutover.json";
pub(super) const ROLLBACK_SEAL: &str = ".swarm-go-rollback-seal";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    schema: u8,
    launcher: PathBuf,
    state: PathBuf,
    state_dev: u64,
    state_ino: u64,
}

impl Binding {
    pub(super) fn open(prefix: &Path) -> io::Result<Option<Self>> {
        let path = prefix.join(BINDING);
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => {
                result?;
            }
        }
        let binding: Self =
            serde_json::from_slice(&archive::read_bounded(owner_file(&path, false)?, 8192)?)?;
        if binding.schema != 1
            || !binding.launcher.is_absolute()
            || binding
                .launcher
                .file_name()
                .is_none_or(|name| name != "swarm")
            || !binding.state.is_absolute()
        {
            return Err(invalid("invalid Go cutover binding"));
        }
        Ok(Some(binding))
    }

    fn private_directory(path: &Path) -> io::Result<fs::Metadata> {
        let info = fs::symlink_metadata(path)?;
        if !info.is_dir()
            || info.uid() != runtime::uid()
            || info.mode() & 0o077 != 0
            || fs::canonicalize(path)? != path
            || !runtime::trusted_ancestors(path)?
        {
            return Err(invalid(
                "Go cutover directory is no longer private and canonical",
            ));
        }
        Ok(info)
    }

    pub(super) fn state(&self) -> io::Result<&Path> {
        let info = Self::private_directory(&self.state)?;
        if (info.dev(), info.ino()) != (self.state_dev, self.state_ino) {
            return Err(invalid("Go cutover state directory was replaced"));
        }
        for (key, path) in [
            ("SWARM_DAEMON_STATE", self.state.clone()),
            ("SWARM_DAEMON_SOCK", self.state.join("daemon.sock")),
            ("SWARM_DAEMON_LOCK", self.state.join("daemon.lock")),
        ] {
            if ipc::env_path(key).is_some_and(|value| value != path) {
                return Err(io::Error::other(format!(
                    "{key} conflicts with the Go cutover binding"
                )));
            }
        }
        if std::env::var("SWARM_DAEMON_LIVE_GO_COMPAT").as_deref() == Ok("1") {
            return Err(invalid("managed Go cutover requires stopped Go sessions"));
        }
        Ok(&self.state)
    }

    pub(super) fn active(&self, prefix: &Path) -> io::Result<()> {
        Self::private_directory(self.launcher.parent().expect("absolute launcher"))?;
        if fs::read_link(&self.launcher).ok().as_deref() != Some(prefix.join("swarm").as_path()) {
            return Err(invalid(
                "Go cutover launcher does not select this Rust prefix",
            ));
        }
        self.state()?;
        Ok(())
    }
}

pub(super) fn admit(prefix: &Path, args: &[std::ffi::OsString]) -> io::Result<()> {
    let Some(binding) = Binding::open(prefix)? else {
        return Ok(());
    };
    binding.active(prefix)?;
    let arg = |index: usize| args.get(index).and_then(|value| value.to_str());
    match (arg(0), arg(1)) {
        (None, _)
        | (Some("daemon" | "shim" | "hook" | "ls" | "peek" | "watch" | "send" | "kill"), _)
        | (Some("schedule"), Some("list" | "show" | "history")) => {}
        _ => {
            return Err(invalid(
                "command needs independent qualification after Go cutover",
            ));
        }
    }
    clear_seal(prefix)
}

pub(super) fn clear_seal(prefix: &Path) -> io::Result<()> {
    let seal = prefix.join(ROLLBACK_SEAL);
    match owner_file(&seal, false) {
        Ok(file) => {
            if file.metadata()?.mode() & 0o777 != 0o600 || archive::read_bounded(file, 2)? != b"1\n"
            {
                return Err(invalid("invalid Go rollback seal"));
            }
            fs::remove_file(seal)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    File::open(prefix)?.sync_all()
}

pub(crate) fn bound_state() -> io::Result<Option<PathBuf>> {
    let Some((prefix, _)) = managed_candidate()? else {
        return Ok(None);
    };
    // Unbound installations can still inventory state with a damaged managed marker.
    let Some(binding) = Binding::open(&prefix)? else {
        return Ok(None);
    };
    if identify()?.is_none() {
        return Err(invalid(
            "Go cutover binding requires a managed installation",
        ));
    }
    binding.state().map(|state| Some(state.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn bound_writers_follow_the_active_launcher_and_invalidate_rollback() {
        let scratch = crate::test_temp::root()
            .canonicalize()
            .unwrap()
            .join(format!(
                "go-cutover-binding-{}",
                runtime::random_id().unwrap()
            ));
        let bin = scratch.join("bin");
        let prefix = scratch.join("rust");
        let state = scratch.join("state");
        for dir in [&bin, &prefix, &state] {
            runtime::private_dir(dir).unwrap();
        }
        let launcher = bin.join("swarm");
        let meta = fs::symlink_metadata(&state).unwrap();
        runtime::write_json(
            &prefix.join(BINDING),
            &serde_json::json!({
                "schema": 1, "state": state, "launcher": launcher,
                "state_dev": meta.dev(), "state_ino": meta.ino()
            }),
        )
        .unwrap();
        let seal = prefix.join(ROLLBACK_SEAL);
        fs::write(&seal, "1\n").unwrap();
        fs::set_permissions(&seal, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(admit(&prefix, &["daemon".into()]).is_err());
        assert!(seal.is_file());
        symlink(prefix.join("swarm"), &launcher).unwrap();
        assert!(admit(&prefix, &["schedule".into(), "tick".into()]).is_err());
        assert!(seal.is_file());
        fs::write(&seal, "unexpected").unwrap();
        assert!(admit(&prefix, &["daemon".into()]).is_err());
        assert_eq!(fs::read(&seal).unwrap(), b"unexpected");
        fs::write(&seal, "1\n").unwrap();
        admit(&prefix, &["daemon".into()]).unwrap();
        assert!(!seal.exists());
        fs::rename(&state, scratch.join("old-state")).unwrap();
        runtime::private_dir(&state).unwrap();
        assert!(admit(&prefix, &["daemon".into()]).is_err());
        fs::remove_dir_all(scratch).unwrap();
    }
}
