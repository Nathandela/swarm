//! macOS may assign a different st_dev to the same volume after reboot.
use serde_json::{Value, json};
use std::{fs::Metadata, os::unix::fs::MetadataExt, path::Path};

#[cfg(target_os = "macos")]
pub(crate) fn volume(path: &Path, expected: &Metadata) -> Value {
    use std::{
        fs::OpenOptions,
        os::unix::{fs::OpenOptionsExt, io::AsRawFd},
    };
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    else {
        return Value::Null;
    };
    if !file
        .metadata()
        .is_ok_and(|m| (m.dev(), m.ino()) == (expected.dev(), expected.ino()))
    {
        return Value::Null;
    }
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        reserved: 0,
        commonattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut out = [0u8; 20];
    // SAFETY: the descriptor pins the object. The only returned field after
    // the four-byte buffer length is a 16-byte volume UUID.
    let rc = unsafe {
        libc::fgetattrlist(
            file.as_raw_fd(),
            (&raw mut attrs).cast(),
            out.as_mut_ptr().cast(),
            out.len(),
            0,
        )
    };
    if rc != 0 || out[..4] != 20u32.to_ne_bytes() || out[4..] == [0u8; 16] {
        return Value::Null;
    }
    json!(out[4..])
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn volume(_: &Path, _: &Metadata) -> Value {
    Value::Null
}

pub(crate) fn matches(saved: &Value, uuid: &Value, current: &Value, current_uuid: &Value) -> bool {
    if uuid.is_null() {
        return saved == current;
    }
    cfg!(target_os = "macos")
        && uuid == current_uuid
        && saved
            .as_array()
            .is_some_and(|pair| pair.len() == 2 && pair.iter().all(Value::is_u64))
        && saved[1] == current[1]
}

pub(crate) fn matches_path(saved: &Value, uuid: &Value, path: &Path, meta: &Metadata) -> bool {
    matches(
        saved,
        uuid,
        &json!([meta.dev(), meta.ino()]),
        &volume(path, meta),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_requires_same_file_and_does_not_relax_legacy_records() {
        let path = crate::test_temp::root().canonicalize().unwrap();
        let meta = path.metadata().unwrap();
        let saved = json!([meta.dev(), meta.ino()]);
        let changed = json!([meta.dev() ^ 1, meta.ino()]);
        let uuid = volume(&path, &meta);
        assert!(matches_path(&saved, &Value::Null, &path, &meta));
        assert!(!matches_path(&changed, &Value::Null, &path, &meta));
        assert_eq!(
            matches_path(&changed, &uuid, &path, &meta),
            cfg!(target_os = "macos")
        );
        assert!(!matches_path(
            &json!([meta.dev(), meta.ino() ^ 1]),
            &uuid,
            &path,
            &meta
        ));
        assert!(!matches_path(&saved, &json!(vec![0u8; 16]), &path, &meta));
        assert!(!matches_path(
            &json!([meta.dev(), meta.ino(), 0]),
            &uuid,
            &path,
            &meta
        ));
    }
}
