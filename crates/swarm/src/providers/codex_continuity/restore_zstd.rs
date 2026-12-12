//! Explicit single-thread recovery of a compressed, unarchived native rollout.
use super::{external_files, external_info, owned};
use crate::supervisor::runtime;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LIMIT: u64 = 256 << 20;

fn decompress(input: File) -> io::Result<Vec<u8>> {
    if input.metadata()?.len() > LIMIT {
        return Err(io::Error::other("compressed Codex rollout exceeds 256 MiB"));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let search = std::env::join_paths(std::env::split_paths(&path).filter(|dir| dir.is_absolute()))
        .map_err(io::Error::other)?;
    if search.is_empty() {
        return Err(io::Error::other(
            "zstd recovery requires an absolute executable search path",
        ));
    }
    let mut child = Command::new("zstd")
        .env_clear()
        .env("PATH", search)
        .args(["-qdc", "--memory=128MiB"])
        .stdin(input)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| io::Error::other(format!("cannot start zstd for Codex recovery: {err}")))?;
    let mut bytes = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > LIMIT {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if !status.success() || bytes.len() as u64 > LIMIT {
        return Err(io::Error::other(
            "Codex decompression failed or exceeds 256 MiB",
        ));
    }
    Ok(bytes)
}

fn validate(bytes: &[u8], id: &str, app_server: bool) -> io::Result<PathBuf> {
    std::str::from_utf8(bytes).map_err(io::Error::other)?;
    let mut lines = bytes.split_inclusive(|b| *b == b'\n');
    let source = if app_server { "vscode" } else { "cli" };
    let info = external_info(lines.next().unwrap_or_default(), id, source)?.ok_or_else(|| {
        io::Error::other("Codex source differs; use --app-server only for viewer sessions")
    })?;
    for line in lines {
        if !line.ends_with(b"\n") || !line.starts_with(b"{") {
            return Err(io::Error::other(
                "incomplete or invalid Codex rollout record",
            ));
        }
        serde_json::from_slice::<serde::de::IgnoredAny>(line)?;
    }
    Ok(PathBuf::from(crate::ipc::field(&info, "cwd")))
}

pub(crate) fn restore_compressed(
    home: &Path,
    id: &str,
    app_server: bool,
    dry: bool,
) -> io::Result<PathBuf> {
    if id.is_empty() {
        return Err(io::Error::other(
            "compressed recovery requires one Codex thread",
        ));
    }
    let files = external_files(home, true, id)?;
    let [entry] = files.as_slice() else {
        return Err(io::Error::other(
            "expected one compressed Codex rollout and no other copies",
        ));
    };
    let path = &entry.path;
    if entry.archived || path.extension().is_none_or(|ext| ext != "zst") {
        return Err(io::Error::other(
            "only an unarchived .jsonl.zst rollout can be restored",
        ));
    }
    let input = owned(path)?;
    let before = input.metadata()?;
    if path.parent().unwrap().metadata()?.uid() != before.uid()
        || !runtime::trusted_ancestors(path)?
    {
        return Err(io::Error::other("unsafe Codex recovery directory"));
    }
    let bytes = decompress(input)?;
    let cwd = validate(&bytes, id, app_server)?;
    let after = owned(path)?.metadata()?;
    if before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
    {
        return Err(io::Error::other(
            "compressed Codex rollout changed during recovery",
        ));
    }
    if !dry {
        publish(&path.with_extension(""), &bytes)?;
    }
    Ok(cwd)
}

fn publish(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = target.with_file_name(format!(".restore-{}", runtime::random_id()?));
    let mut file = OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&temp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        renameat_with(CWD, &temp, CWD, target, RenameFlags::NOREPLACE)?;
        File::open(target.parent().unwrap())?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::codex_continuity::discover_external;
    use serde_json::json;

    const ID: &str = "01a21552-fdc6-7e60-94f0-3311a05424eb";

    #[test]
    fn refuses_malformed_or_unrelated_history() -> io::Result<()> {
        let cwd = crate::test_temp::root().canonicalize()?;
        let meta = json!({"type":"session_meta", "payload":{"id":ID,"cwd":cwd,"source":"vscode"}});
        let bytes = format!("{meta}\n");
        assert_eq!(validate(bytes.as_bytes(), ID, true)?, cwd);
        assert!(validate(bytes.as_bytes(), "other", true).is_err());
        assert!(validate(bytes.as_bytes(), ID, false).is_err());
        assert!(validate(format!("{bytes}{{oops}}\n").as_bytes(), ID, true).is_err());
        assert!(validate(format!("{bytes}{{}}").as_bytes(), ID, true).is_err());
        let mut invalid = bytes.into_bytes();
        invalid.extend_from_slice(b"{\"type\":\"bad\xff\"}\n");
        assert!(validate(&invalid, ID, true).is_err());
        Ok(())
    }

    #[test]
    fn restores_only_exact_backups_and_never_overwrites_live_history() -> io::Result<()> {
        let home = crate::test_temp::root()
            .canonicalize()?
            .join(runtime::random_id()?);
        let day = home.join("sessions/2026/11/26");
        runtime::private_dir(&day)?;
        let file = day.join(format!("rollout-2026-11-26T00-48-10-{ID}.jsonl"));
        let zst = file.with_extension("jsonl.zst");
        let meta = json!({"type":"session_meta", "payload":{"id":ID,"cwd":home,"source":"vscode"}});
        let original = format!("{meta}\n{{\"type\":\"event_msg\"}}\n");
        fs::write(&file, &original)?;
        assert!(publish(&file, b"replacement").is_err());
        assert_eq!(fs::read_to_string(&file)?, original);
        let compressed = match Command::new("zstd").arg("-qc").arg(&file).output() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return fs::remove_dir_all(home),
            other => other?,
        };
        assert!(compressed.status.success());
        publish(&zst, &compressed.stdout)?;
        assert!(restore_compressed(&home, ID, true, false).is_err());
        fs::remove_file(&file)?;
        assert!(
            discover_external(&home, false, ID, true)
                .unwrap_err()
                .to_string()
                .contains("--restore-zstd")
        );
        assert!(discover_external(&home, false, "", false)?.is_empty());
        assert!(restore_compressed(&home, "", true, false).is_err());
        assert!(restore_compressed(&home, ID, false, false).is_err());
        assert_eq!(restore_compressed(&home, ID, true, true)?, home);
        assert!(!file.exists());
        assert_eq!(restore_compressed(&home, ID, true, false)?, home);
        assert_eq!(fs::read_to_string(&file)?, original);
        assert_eq!(fs::read(&zst)?, compressed.stdout);
        assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
        assert_eq!(discover_external(&home, false, ID, true)?.len(), 1);
        assert!(discover_external(&home, false, ID, false)?.is_empty());
        fs::remove_dir_all(home)
    }
}
