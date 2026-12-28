//! Cooperating shims lock the same verified history even across local state roots.
//! A standalone provider need not honor advisory locks. Also check its native evidence.
use crate::{ipc::field, supervisor::runtime};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

fn busy(evidence: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::ResourceBusy,
        format!(
            "Another writer may still own this conversation ({evidence}). Check the active native terminal."
        ),
    )
}

fn lock(path: &Path, identity: &Value) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file()
        || stat.uid() != runtime::uid()
        || stat.nlink() != 1
        || stat.mode() & 0o022 != 0
        || json!([stat.dev(), stat.ino()]) != *identity
    {
        return Err(io::Error::other(
            "Native history identity, ownership, link count or permissions are unsafe",
        ));
    }
    // A read-only preview may overlap other previews. Release its shared lock
    // immediately, before walking the process inventory.
    file.try_lock_shared().map_err(|_| busy("history locked"))?;
    file.unlock()?;
    Ok(file)
}

pub(crate) fn hold(file: File) -> io::Result<File> {
    // A concurrent preview can briefly hold a shared lock between our probe and exec.
    for wait in [1, 2, 4, 8, 16] {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(wait))
            }
            Err(_) => return Err(busy("history locked")),
        }
    }
    file.try_lock().map_err(|_| busy("history locked"))?;
    Ok(file)
}

pub(crate) fn claude(home: &Path, id: &str, path: &Path, identity: &Value) -> io::Result<File> {
    let file = lock(path, identity)?;
    let directory = home.join(".claude/sessions");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(file),
        Err(_) => return Err(busy("Claude registration")),
    };
    for entry in entries {
        let path = entry.map_err(|_| busy("Claude registration"))?.path();
        let Some(pid) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(".json"))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        let birth = match runtime::birth(pid) {
            Ok(birth) => birth,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(busy("Claude registration")),
        };
        if runtime::is_zombie(pid).unwrap_or(false) {
            continue;
        }
        let record = match runtime::read_json(&path) {
            Ok(record) => record,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Err(busy("Claude registration")),
        };
        if record["sessionId"] == id
            && (record["pid"] != pid
                || field(&record, "procStart")
                    .parse::<u64>()
                    .ok()
                    .is_none_or(|b| b == birth))
        {
            return Err(busy("Claude registration"));
        }
    }
    Ok(file)
}

pub(crate) fn codex(anchor: &Value) -> io::Result<File> {
    let file = lock(Path::new(field(anchor, "path")), &anchor["identity"])?;
    #[cfg(target_os = "linux")]
    {
        let stat = file.metadata()?;
        for task in fs::read_dir("/proc").map_err(|_| busy("Codex process inventory"))? {
            let task = task.map_err(|_| busy("Codex process inventory"))?;
            let Ok(pid) = task.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if !task.metadata().is_ok_and(|m| m.uid() == runtime::uid()) {
                continue;
            }
            let dir = task.path();
            if !fs::read_link(dir.join("exe"))
                .ok()
                .as_deref()
                .and_then(Path::file_name)
                .is_some_and(|name| name.to_string_lossy().starts_with("codex"))
                && !fs::read_to_string(dir.join("comm")).is_ok_and(|s| s.starts_with("codex"))
            {
                continue;
            }
            let descriptors = match fs::read_dir(dir.join("fd")) {
                Ok(fds) => fds,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                // A zombie has no descriptors, but /proc may deny access to its fd directory.
                Err(_) if runtime::is_zombie(pid).unwrap_or(false) => continue,
                Err(_) => return Err(busy("Codex process inventory")),
            };
            for descriptor in descriptors {
                let fd = descriptor.map_err(|_| busy("Codex process inventory"))?;
                match fs::metadata(fd.path()) {
                    Ok(m) if m.ino() == stat.ino() && m.dev() == stat.dev() => {
                        return Err(busy("open Codex rollout"));
                    }
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                        if runtime::is_zombie(pid).unwrap_or(false) {
                            break;
                        }
                        return Err(busy("unreadable Codex descriptor"));
                    }
                    _ => (),
                }
            }
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_live_codex_writer_blocks_but_a_zombie_has_released_the_rollout() -> io::Result<()> {
        if !runtime::in_isolated_test()? {
            return Ok(());
        }
        let root = crate::test_temp::root().join(runtime::random_id()?);
        fs::create_dir_all(&root)?;
        let binary = root.join("codex-test");
        fs::copy("/bin/sleep", &binary)?;
        let path = root.join("rollout");
        fs::write(&path, b"synthetic")?;
        let m = path.metadata()?;
        let anchor = json!({"path":path,"identity":[m.dev(),m.ino()]});
        let mut child = std::process::Command::new(&binary)
            .arg("30")
            .stdin(File::open(&path)?)
            .spawn()?;
        // Linux can release the spawner before /proc reflects the new executable.
        let executable = format!("/proc/{}/exe", child.id());
        let started = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            fs::read_link(&executable).is_ok_and(|exe| exe == binary)
        });
        let live = codex(&anchor);
        child.kill()?;
        let zombie = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            runtime::is_zombie(child.id()).unwrap_or(false)
        });
        let released = codex(&anchor);
        child.wait()?;
        assert!(started);
        assert_eq!(live.unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        assert!(zombie);
        drop(released?);
        fs::remove_dir_all(root)
    }

    #[test]
    fn another_shim_or_a_registered_live_native_viewer_blocks_resume() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        let sessions = root.join(".claude/sessions");
        fs::create_dir_all(&sessions)?;
        let path = root.join("history");
        fs::write(&path, b"test")?;
        let m = path.metadata()?;
        let identity = json!([m.dev(), m.ino()]);
        let check = || claude(&root, "thread", &path, &identity);
        let probe = check()?;
        let prepared = check()?;
        let preview = check()?;
        preview.try_lock_shared().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(3));
            preview.unlock().unwrap();
        });
        let first = hold(prepared)?;
        release.join().unwrap();
        assert!(hold(probe).is_err());
        assert_eq!(check().unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        drop(first);
        let pid = std::process::id();
        let birth = runtime::birth(pid)?;
        let register = |start: u64| {
            runtime::write_json(
                &sessions.join(format!("{pid}.json")),
                &json!({"pid":pid,"procStart":start.to_string(),"sessionId":"thread"}),
            )
        };
        register(birth)?;
        assert_eq!(check().unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        register(birth + 1)?;
        drop(check()?);
        fs::rename(&path, root.join("retained"))?;
        fs::write(&path, b"replacement")?;
        assert!(check().is_err());
        fs::remove_dir_all(root)
    }
}
