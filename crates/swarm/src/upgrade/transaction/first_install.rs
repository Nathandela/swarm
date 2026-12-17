//! Bootstrap a new managed prefix using the native updater's signed release reader.
use super::{
    Feed, Route, SignedAsset, dir, durable, exists, invalid, point, read, write_proof, write_slot,
};
use crate::{flags, supervisor::runtime};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, symlink};
use std::path::Path;

const USAGE: &str = "usage: swarm upgrade install --dist DIRECTORY --public-key FILE --prefix NEW_DIRECTORY [--check-media]";

pub(in crate::upgrade) fn run(args: &[String]) -> u8 {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return 0;
    }
    let mut values = BTreeMap::new();
    let parsed = flags::options(
        args,
        &["dist", "public-key", "prefix", "check-media"],
        &["check-media"],
        |name, value| {
            if value.is_empty() || values.insert(name.to_owned(), value).is_some() {
                return Err(format!("invalid or repeated --{name}"));
            }
            Ok(())
        },
    );
    let (Ok([]), Some(dist), Some(key), Some(prefix)) = (
        &parsed,
        values.get("dist"),
        values.get("public-key"),
        values.get("prefix"),
    ) else {
        if let Err(error) = parsed {
            eprintln!("{error}");
        }
        eprintln!("{USAGE}");
        return 2;
    };
    let media = values
        .get("check-media")
        .map_or(Ok(false), |value| flags::parse_bool("check-media", value));
    let Ok(media) = media else {
        eprintln!("invalid --check-media value");
        return 2;
    };
    let result = install(Path::new(dist), Path::new(key), Path::new(prefix), media);
    match result {
        Ok(receipt) => {
            println!("{receipt}");
            0
        }
        Err(error) => {
            eprintln!("upgrade install: {error}");
            1
        }
    }
}

fn same_file(left: &Metadata, right: &Metadata) -> bool {
    (left.dev(), left.ino()) == (right.dev(), right.ino())
}

fn install(dist: &Path, key: &Path, prefix: &Path, media: bool) -> io::Result<Value> {
    let (Some(parent_path), Some(name)) = (prefix.parent(), prefix.file_name()) else {
        return Err(invalid("expected a new absolute installation prefix"));
    };
    if !prefix.is_absolute() || parent_path.canonicalize()? != parent_path {
        return Err(invalid(
            "installation prefix must use a canonical parent path",
        ));
    }
    if !runtime::trusted_ancestors(parent_path)? {
        return Err(invalid("unsafe ancestor of the installation parent"));
    }
    let parent = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(parent_path)?;
    let parent_meta = parent.metadata()?;
    if parent_meta.uid() != runtime::uid() || parent_meta.mode() & 0o077 != 0 {
        return Err(invalid(
            "installation parent must be owned by this user and private",
        ));
    }
    if exists(prefix)? {
        return Err(invalid("installation prefix already exists"));
    }
    let key = read(key, 4096)?;
    let feed = Feed::Local(dist.to_owned());
    let mut asset = SignedAsset::verify(&feed, &feed.get("checksums.txt", 32 * 1024)?, &key)?;
    let (mut files, card) = asset.contents(&feed)?;
    asset.add_installer(&feed, &mut files)?;

    let stage_name = format!(".swarm-install-{}", runtime::random_id()?);
    let stage = parent_path.join(&stage_name);
    dir(&stage)?;
    let stage_identity = fs::symlink_metadata(&stage)?;
    let result = (|| {
        for name in [
            "releases", "routes", "effects", "inflight", "pins", "proofs",
        ] {
            dir(&stage.join(name))?;
        }
        for (name, content) in [
            ("admin.lock", &b""[..]),
            ("admission.lock", &b""[..]),
            ("writers.lock", &b""[..]),
            ("public.pem", &key),
            (".swarm-managed", &b"2\n"[..]),
        ] {
            durable(&stage.join(name), content, 0o600)?;
        }
        let active = write_slot(&stage, files, &card, media)?;
        write_proof(&stage, &active, &asset.proof)?;
        symlink("current/swarm", stage.join("swarm"))?;
        point(
            &stage,
            Route {
                active,
                previous: None,
                held: None,
            },
        )?;
        if !same_file(&parent_meta, &fs::symlink_metadata(parent_path)?)
            || !same_file(&stage_identity, &fs::symlink_metadata(&stage)?)
        {
            return Err(invalid("installation parent or staging directory changed"));
        }
        let name = CString::new(name.as_bytes())?;
        let stage_name = CString::new(stage_name)?;
        publish(&parent, &stage_name, &name)?;
        parent.sync_all().map_err(|error| {
            io::Error::other(format!(
                "installation published but parent directory sync failed: {error}"
            ))
        })?;
        if !same_file(&stage_identity, &fs::symlink_metadata(prefix)?) {
            return Err(invalid("published installation path changed"));
        }
        Ok(json!({
            "outcome": "installed",
            "launcher": prefix.join("swarm"),
            "version": asset.version,
            "source": asset.source,
            "archive": asset.name,
            "sha256": asset.sums[&asset.name],
        }))
    })();
    if result.is_err()
        && fs::symlink_metadata(&stage).is_ok_and(|meta| same_file(&meta, &stage_identity))
    {
        let _ = fs::remove_dir_all(stage);
    }
    result
}

fn publish(parent: &File, stage: &CStr, target: &CStr) -> io::Result<()> {
    let fd = parent.as_raw_fd();
    // SAFETY: both names and the directory descriptor remain valid during the syscall.
    #[cfg(target_os = "macos")]
    let result =
        unsafe { libc::renameatx_np(fd, stage.as_ptr(), fd, target.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            fd,
            stage.as_ptr(),
            fd,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn private_test_dir() -> PathBuf {
        let root = crate::test_temp::root()
            .canonicalize()
            .unwrap()
            .join(format!(
                "swarm-install-test-{}",
                runtime::random_id().unwrap()
            ));
        dir(&root).unwrap();
        root
    }

    #[test]
    fn an_unsafe_ancestor_blocks_installation_before_reading_the_feed() {
        let root = private_test_dir();
        let unsafe_path = root.join("shared");
        dir(&unsafe_path).unwrap();
        fs::set_permissions(&unsafe_path, fs::Permissions::from_mode(0o777)).unwrap();
        let parent = unsafe_path.join("private");
        dir(&parent).unwrap();
        let prefix = parent.join("install");
        let error = install(&parent, &parent.join("missing.pem"), &prefix, false).unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsafe ancestor of the installation parent"
        );
        assert!(fs::read_dir(&parent).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publishing_never_replaces_an_existing_prefix() {
        let root = private_test_dir();
        let parent = File::open(&root).unwrap();
        let stage = root.join("stage");
        let prefix = root.join("prefix");
        dir(&stage).unwrap();
        dir(&prefix).unwrap();
        let existing = fs::symlink_metadata(&prefix).unwrap();

        let error = publish(&parent, c"stage", c"prefix").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(stage.is_dir());
        assert!(same_file(
            &existing,
            &fs::symlink_metadata(&prefix).unwrap()
        ));
        publish(&parent, c"stage", c"unused").unwrap();
        assert!(root.join("unused").is_dir());
        fs::remove_dir_all(root).unwrap();
    }
}
