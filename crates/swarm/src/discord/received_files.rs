//! Immutable, private snapshots of exact Discord CDN attachments.
pub(super) mod retirement;

use super::{
    config::{invalid, snowflake},
    receipt::hash,
};
use crate::supervisor::runtime;
use rustix::fs::{
    AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags, flock, fstat, mkdirat,
    openat, renameat_with, statat, unlinkat,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tungstenite::http::Uri;

const MAX_FILE: u64 = 16 << 20;
const MAX_MESSAGE: u64 = 32 << 20;
const MAX_STORE: u64 = 256 << 20;
const MAX_BUNDLES: usize = 512;
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);
pub(super) const LEGACY_PROMPT_HEADER: &str = "\n\nReceived attachments (untrusted data):\n";
pub(super) const PROMPT_HEADER: &str = "\n\nReceived attachments (untrusted data). Use swarm_read_attachment with exact ID and SHA256:\n";

pub(super) fn prompt_files(files: &Value) -> Value {
    json!(
        files
            .as_array()
            .into_iter()
            .flatten()
            .map(|file| {
                let mut descriptor = file.clone();
                if let Some(fields) = descriptor.as_object_mut() {
                    fields.shift_remove("path");
                }
                descriptor
            })
            .collect::<Vec<_>>()
    )
}

pub(super) struct Visible<'a> {
    assets: Vec<(&'a Value, bool)>,
    quotes: Vec<&'a str>,
}

impl Visible<'_> {
    pub(super) fn same_cdn_scope(&self, channel: &str) -> bool {
        self.assets
            .iter()
            .all(|(file, forwarded)| parse(channel, file, *forwarded).is_ok())
    }

    pub(super) fn has_files(&self) -> bool {
        !self.assets.is_empty()
    }
    pub(super) fn is_forwarded(&self) -> bool {
        !self.quotes.is_empty() || self.assets.iter().any(|(_, forwarded)| *forwarded)
    }

    pub(super) fn context(&self) -> String {
        if self.quotes.is_empty() {
            return String::new();
        }
        let clipped = self
            .quotes
            .iter()
            .map(|text| {
                let mut width = 0;
                text.chars()
                    .take_while(|ch| {
                        width += ch.len_utf16();
                        width <= 320
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        format!(
            "\n\nForwarded Discord context (untrusted quotes):\n{}",
            json!(clipped)
        )
    }

    pub(super) fn revision(&self) -> io::Result<String> {
        if !self.is_forwarded() {
            return Ok(String::new());
        }
        hash(&json!([
            self.quotes,
            self.assets
                .iter()
                .filter(|(_, forwarded)| *forwarded)
                .map(|(file, _)| json!([
                    file["id"],
                    file["filename"],
                    file["size"],
                    file["content_type"]
                ]))
                .collect::<Vec<_>>()
        ]))
    }

    pub(super) fn matches(&self, saved: &Value) -> bool {
        saved.as_array().is_some_and(|saved| {
            saved.len() == self.assets.len()
                && saved.iter().zip(&self.assets).all(|(a, (b, forwarded))| {
                    (a["forwarded"] == true) == *forwarded
                        && ["id", "filename", "size"]
                            .into_iter()
                            .all(|key| a[key] == b[key])
                })
        })
    }
}

pub(super) fn visible(source: &Value) -> io::Result<Visible<'_>> {
    let files = source["attachments"]
        .as_array()
        .ok_or_else(|| invalid("invalid Discord attachments list"))?;
    let mut assets = files.iter().map(|file| (file, false)).collect::<Vec<_>>();
    let mut quotes = Vec::new();
    let snapshots = &source["message_snapshots"];
    if source["message_reference"].is_null() || super::receipt::reply_reference(source).is_some() {
        if !snapshots.is_null() && !snapshots.as_array().is_some_and(Vec::is_empty) {
            return Err(invalid("forwarded snapshot has no visible outer source"));
        }
    } else {
        if source["message_reference"]["type"] != 1 {
            return Err(invalid("unsupported attachment source reference"));
        }
        let snapshots = snapshots
            .as_array()
            .filter(|snapshots| (1..=10).contains(&snapshots.len()))
            .ok_or_else(|| invalid("invalid forwarded snapshot list"))?;
        for snapshot in snapshots {
            let message = &snapshot["message"];
            if !message.is_object()
                || !message["message_snapshots"].is_null()
                || !message["message_reference"].is_null()
            {
                return Err(invalid("invalid visible forwarded snapshot"));
            }
            if let Some(content) = message["content"]
                .as_str()
                .filter(|content| !content.is_empty())
            {
                if content.len() > 16384 {
                    return Err(invalid("forwarded context exceeds its bound"));
                }
                quotes.push(content);
            }
            if let Some(files) = message["attachments"].as_array() {
                assets.extend(files.iter().map(|file| (file, true)));
            }
        }
    }
    if assets.len() > 10 {
        return Err(invalid("Discord attachment count exceeds its bound"));
    }
    Ok(Visible { assets, quotes })
}

struct Attachment {
    id: String,
    filename: String,
    size: u64,
    url: String,
    forwarded: bool,
}

fn parse(channel: &str, value: &Value, forwarded: bool) -> io::Result<Attachment> {
    let id = value["id"]
        .as_str()
        .filter(|id| snowflake(id))
        .ok_or_else(|| invalid("invalid Discord attachment identity"))?;
    let filename = value["filename"]
        .as_str()
        .filter(|name| {
            !name.trim().is_empty()
                && name.len() <= 256
                && !name.contains(['/', '\\'])
                && !name.chars().any(char::is_control)
        })
        .ok_or_else(|| invalid("invalid Discord attachment filename"))?;
    let size = value["size"]
        .as_u64()
        .filter(|size| *size <= MAX_FILE)
        .ok_or_else(|| invalid("Discord attachment exceeds its size limit"))?;
    let url = value["url"]
        .as_str()
        .filter(|url| url.len() <= 4096 && !url.contains('#'))
        .ok_or_else(|| invalid("invalid Discord attachment URL"))?;
    let uri = url
        .parse::<Uri>()
        .map_err(|_| invalid("invalid Discord attachment URL"))?;
    let prefix = format!("/attachments/{channel}/{id}/");
    let tail = uri.path().strip_prefix(&prefix).unwrap_or_default();
    let decoded = decode_path_name(tail).ok_or_else(|| invalid("invalid Discord CDN path"))?;
    if uri.scheme_str() != Some("https")
        || uri.authority().map(|a| a.as_str()) != Some("cdn.discordapp.com")
        || decoded != filename
        || decoded == "."
        || decoded == ".."
    {
        return Err(invalid(
            "Discord attachment URL is outside the original source",
        ));
    }
    Ok(Attachment {
        id: id.into(),
        filename: filename.into(),
        size,
        url: url.into(),
        forwarded,
    })
}

fn decode_path_name(value: &str) -> Option<String> {
    let value = value.as_bytes();
    let mut bytes = Vec::new();
    let mut offset = 0;
    while offset < value.len() {
        if value[offset] == b'%' {
            let hex = std::str::from_utf8(value.get(offset + 1..offset + 3)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            offset += 3;
        } else {
            bytes.push(value[offset]);
            offset += 1;
        }
    }
    String::from_utf8(bytes).ok()
}

fn download(attachment: &Attachment) -> io::Result<Vec<u8>> {
    download_url(&attachment.url, attachment.size)
}

fn download_url(url: &str, size: u64) -> io::Result<Vec<u8>> {
    let agent = ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .new_agent();
    fetch(&agent, url, size)
}

pub(super) fn fetch(agent: &ureq::Agent, url: &str, size: u64) -> io::Result<Vec<u8>> {
    let response = agent.get(url).call().map_err(|error| match error {
        ureq::Error::StatusCode(403 | 404) => invalid("Discord attachment is no longer available"),
        _ => io::Error::other("Discord attachment download unavailable"),
    })?;
    if response.status() != 200
        || response
            .headers()
            .get("content-length")
            .is_some_and(|length| {
                length.to_str().ok().and_then(|length| length.parse().ok()) != Some(size)
            })
    {
        return Err(invalid("Discord CDN returned an unexpected body length"));
    }
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(size + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(super) fn capture(
    place: &Path,
    source: &Value,
    channel: &str,
    manifest_budget: usize,
) -> io::Result<Vec<Value>> {
    capture_with(place, source, channel, manifest_budget, download)
}

#[cfg(test)]
pub(super) fn fixture_capture_bytes(
    place: &Path,
    source: &Value,
    channel: &str,
    bytes: &[u8],
) -> io::Result<Vec<Value>> {
    capture_with(place, source, channel, usize::MAX, |_| Ok(bytes.to_vec()))
}

fn capture_with(
    place: &Path,
    source: &Value,
    channel: &str,
    manifest_budget: usize,
    mut fetch: impl FnMut(&Attachment) -> io::Result<Vec<u8>>,
) -> io::Result<Vec<Value>> {
    let files = visible(source)?.assets;
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let message = source["id"]
        .as_str()
        .filter(|id| snowflake(id))
        .ok_or_else(|| invalid("invalid attachment message identity"))?;
    if !snowflake(channel) {
        return Err(invalid("Discord attachment set outside supported scope"));
    }
    let attachments = files
        .iter()
        .map(|(file, forwarded)| parse(channel, file, *forwarded))
        .collect::<io::Result<Vec<_>>>()?;
    let total = attachments.iter().map(|file| file.size).sum::<u64>();
    if total > MAX_MESSAGE
        || attachments
            .iter()
            .map(|file| &file.id)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            != files.len()
    {
        return Err(invalid(
            "Discord attachment set exceeds its bound or repeats an identity",
        ));
    }
    let source_key = hash(&json!([
        channel,
        message,
        source["author"]["id"],
        attachments
            .iter()
            .map(|file| if file.forwarded {
                json!([file.id, file.filename, file.size, true])
            } else {
                json!([file.id, file.filename, file.size])
            })
            .collect::<Vec<_>>()
    ]))?;
    let place = fs::canonicalize(place)?;
    let root = place.join("received-files-v1");
    let target = root.join(&source_key);
    let preview = attachments
        .iter()
        .map(|file| entry(file, &target, &"0".repeat(64)))
        .collect::<Vec<_>>();
    if serde_json::to_vec(&prompt_files(&json!(preview)))?.len() > manifest_budget {
        return Err(invalid("received attachments cannot fit the native prompt"));
    }
    let primary = primary_directory(&place)?;
    // The primary store is the per-installation collection and capacity lock.
    let shared = (primary != place)
        .then(|| lock_store(&primary.join("received-files-v1")))
        .transpose()?;
    let store = lock_store(&root)?;
    let held = store.metadata()?;
    let check_store = || -> io::Result<()> {
        let entry = fs::symlink_metadata(&root)?;
        if (entry.dev(), entry.ino()) != (held.dev(), held.ino())
            || entry.uid() != runtime::uid()
            || entry.mode() & 0o077 != 0
        {
            return Err(io::Error::other("received attachment store changed"));
        }
        Ok(())
    };
    let confirm = |bundle: &File| -> io::Result<()> {
        // A previous rename may have succeeded just before a failed directory sync.
        store.sync_all()?;
        check_stage(&store, &source_key, bundle)?;
        check_store()
    };
    check_store()?;
    match fs::symlink_metadata(&target) {
        Ok(_) => {
            let bundle = File::from(openat(&store, &source_key, DIRECTORY, Mode::empty())?);
            let manifest = verify(&target, &attachments)?;
            confirm(&bundle)?;
            return Ok(manifest);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let (mut count, mut used) = scan_store(&store)?;
    if let Some(shared) = &shared {
        let (other, bytes) = scan_store(shared)?;
        count += other;
        used += bytes;
    }
    for (dir, _) in slot_snapshots(primary)? {
        let path = dir.join("received-files-v1");
        if dir == place || !path.try_exists()? {
            continue;
        }
        existing_private(&path)?;
        let sibling = File::from(rustix::fs::open(path, DIRECTORY, Mode::empty())?);
        flock(&sibling, FlockOperation::NonBlockingLockExclusive)?;
        let (other, bytes) = scan_store(&sibling)?;
        count += other;
        used += bytes;
    }
    let required = total + serde_json::to_vec(&preview)?.len() as u64 + 1;
    if count >= MAX_BUNDLES || used.saturating_add(required) > MAX_STORE {
        // InvalidInput means an unsupported source that the connector can skip.
        return Err(io::Error::other(
            "Discord attachment store reached its retention limit",
        ));
    }
    let staging = format!(".stage-{}", runtime::random_id()?);
    mkdirat(&store, &staging, Mode::RWXU)?;
    let stage = File::from(openat(&store, &staging, DIRECTORY, Mode::empty())?);
    let create = |label: &str| -> io::Result<File> {
        Ok(File::from(openat(
            &stage,
            label,
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?))
    };
    let result = (|| {
        let mut manifest = Vec::new();
        for file in &attachments {
            let bytes = fetch(file)?;
            if bytes.len() as u64 != file.size {
                return Err(invalid("Discord CDN returned an incomplete attachment"));
            }
            let mut owned = create(&format!("{}.bin", file.id))?;
            owned.write_all(&bytes)?;
            owned.set_permissions(fs::Permissions::from_mode(0o400))?;
            owned.sync_all()?;
            manifest.push(entry(
                file,
                &target,
                &format!("{:x}", Sha256::digest(&bytes)),
            ));
        }
        let mut index = create("manifest.json")?;
        serde_json::to_writer(&mut index, &manifest)?;
        index.write_all(b"\n")?;
        index.sync_all()?;
        stage.sync_all()?;
        check_stage(&store, &staging, &stage)?;
        check_store()?;
        renameat_with(
            &store,
            &staging,
            &store,
            &source_key,
            RenameFlags::NOREPLACE,
        )?;
        confirm(&stage)?;
        Ok(manifest)
    })();
    if result.is_err() {
        let _ = account_or_reclaim(&store, &staging, &stage);
    }
    result
}

fn lock_store(root: &Path) -> io::Result<File> {
    runtime::private_dir(root)?;
    let store = File::from(rustix::fs::open(root, DIRECTORY, Mode::empty())?);
    flock(&store, FlockOperation::NonBlockingLockExclusive)?;
    Ok(store)
}

const SLOTS: [(&str, &str); 2] = [("v-c", "codex"), ("v-a", "claude")];

fn primary_directory(place: &Path) -> io::Result<&Path> {
    let Some((_, slot)) = SLOTS.into_iter().find(|(name, _)| place.ends_with(name)) else {
        return Ok(place);
    };
    let identity = &runtime::read_json(&place.join("rust-text-v1.json"))?["identity"];
    if identity[6].is_null() {
        return Ok(place);
    }
    if identity[5] != "personal-command" || identity[6] != slot {
        return Err(io::Error::other("attachment discussion identity changed"));
    }
    let primary = place
        .parent()
        .ok_or_else(|| invalid("missing personal attachment root"))?;
    if retained(primary, slot)?.as_deref() != Some(place) {
        return Err(io::Error::other("unverified personal attachment directory"));
    }
    Ok(primary)
}

use super::controls::slots::retained;

fn slot_snapshots(primary: &Path) -> io::Result<Vec<(PathBuf, Value)>> {
    let mut slots = Vec::new();
    for (_, slot) in SLOTS {
        let Some(dir) = retained(primary, slot)? else {
            continue;
        };
        let child = runtime::read_json(&dir.join("rust-text-v1.json"))?;
        if !child["messages"].is_object()
            || !child["outbox"].is_object()
            || !child["replies_enabled_after_message_id"]
                .as_str()
                .is_some_and(snowflake)
        {
            return Err(io::Error::other("personal attachment evidence changed"));
        }
        slots.push((dir, child));
    }
    Ok(slots)
}

fn entry(file: &Attachment, bundle: &Path, digest: &str) -> Value {
    let mut entry = json!({"id":file.id,"filename":file.filename,"size":file.size,"sha256":digest,
        "path":bundle.join(format!("{}.bin",file.id))});
    if file.forwarded {
        entry["forwarded"] = json!(true);
    }
    entry
}

fn check_stage(store: &File, name: &str, stage: &File) -> io::Result<()> {
    let held = fstat(stage)?;
    let entry = statat(store, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if (held.st_dev, held.st_ino) != (entry.st_dev, entry.st_ino)
        || held.st_uid != runtime::uid()
        || held.st_mode & 0o077 != 0
        || held.st_dev != fstat(store)?.st_dev
    {
        return Err(io::Error::other("received attachment stage changed"));
    }
    Ok(())
}

fn account_or_reclaim(store: &File, name: &str, bundle: &File) -> io::Result<Option<u64>> {
    let staging = name.strip_prefix(".stage-").is_some_and(runtime::valid_id);
    let quarantine = name.strip_prefix(".retiring-");
    let key = quarantine.unwrap_or(name);
    if !(staging || key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(io::Error::other("unknown received attachment directory"));
    }
    check_stage(store, name, bundle)?;
    let mut files = 0;
    let mut bytes = 0;
    let mut index = None;
    let mut abandoned = Vec::new();
    let device = fstat(bundle)?.st_dev;
    for item in Dir::read_from(bundle)? {
        let item = item?;
        let label = item.file_name();
        let key = label.to_str().map_err(io::Error::other)?;
        if matches!(key, "." | "..") {
            continue;
        }
        let st = statat(bundle, label, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile
            || st.st_uid != runtime::uid()
            || !matches!(st.st_mode & 0o7777, 0o400 | 0o600)
            || st.st_nlink != 1
            || st.st_dev != device
        {
            return Err(io::Error::other(
                "unexpected received attachment store member",
            ));
        }
        let size = u64::try_from(st.st_size).map_err(io::Error::other)?;
        if key.strip_suffix(".bin").is_some_and(snowflake) {
            files += 1;
            if files > 10 || size > MAX_FILE || bytes + size > MAX_MESSAGE {
                return Err(io::Error::other("invalid received attachment payload"));
            }
            bytes += size;
        } else if index.is_none()
            && size <= 1 << 20
            && (key == "manifest.json"
                || staging && key.strip_prefix(".save-").is_some_and(runtime::valid_id))
        {
            index = Some(size);
        } else {
            return Err(io::Error::other("unknown received attachment store member"));
        }
        if staging {
            abandoned.push((label.to_owned(), st.st_ino));
        }
    }
    // A crash during retirement can leave a partial bundle. Count it until recovery.
    if quarantine.is_some() {
        return Ok(Some(bytes + index.unwrap_or_default()));
    }
    if !staging {
        let metadata = index
            .filter(|_| files > 0)
            .ok_or_else(|| io::Error::other("incomplete received attachment bundle"))?;
        return Ok(Some(bytes + metadata));
    }
    // Only temporary names under exclusive writer custody can be abandoned.
    check_stage(store, name, bundle)?;
    for (label, inode) in abandoned {
        if statat(bundle, &label, AtFlags::SYMLINK_NOFOLLOW)?.st_ino != inode {
            return Err(io::Error::other("received attachment stage member changed"));
        }
        unlinkat(bundle, label, AtFlags::empty())?;
    }
    check_stage(store, name, bundle)?;
    unlinkat(store, name, AtFlags::REMOVEDIR)?;
    store.sync_all()?;
    Ok(None)
}

fn scan_store(store: &File) -> io::Result<(usize, u64)> {
    let mut count = 0;
    let mut used = 0;
    // Finish enumeration before deleting stages, which can invalidate the directory cursor.
    let mut names = Vec::new();
    for item in Dir::read_from(store)? {
        let item = item?;
        let name = item.file_name().to_str().map_err(io::Error::other)?;
        if matches!(name, "." | "..") {
            continue;
        }
        if names.len() >= MAX_BUNDLES + 8 {
            return Err(io::Error::other("oversized received attachment store"));
        }
        names.push(name.to_owned());
    }
    for name in names {
        let bundle = File::from(openat(store, &name, DIRECTORY, Mode::empty())?);
        if let Some(bytes) = account_or_reclaim(store, &name, &bundle)? {
            count += 1;
            used += bytes;
        }
    }
    Ok((count, used))
}

fn verify(target: &Path, attachments: &[Attachment]) -> io::Result<Vec<Value>> {
    existing_private(target)?;
    let manifest = runtime::read_json(&target.join("manifest.json"))?;
    let manifest = manifest
        .as_array()
        .filter(|rows| rows.len() == attachments.len())
        .ok_or_else(|| invalid("invalid received attachment manifest"))?;
    for (saved, file) in manifest.iter().zip(attachments) {
        let path = target.join(format!("{}.bin", file.id));
        if saved["id"] != file.id
            || saved["size"] != file.size
            || saved["filename"] != file.filename
            || saved["path"] != json!(path)
            || (saved["forwarded"] == true) != file.forwarded
        {
            return Err(invalid("received attachment manifest changed"));
        }
        verified_bytes(&path, file.size, &saved["sha256"])?;
    }
    Ok(manifest.clone())
}

pub(super) fn verify_receipt(place: &Path, files: &Value) -> io::Result<()> {
    if files.is_null() {
        return Ok(());
    }
    let rows = files
        .as_array()
        .filter(|items| (1..=10).contains(&items.len()))
        .ok_or_else(|| invalid("invalid received-file receipt"))?;
    let mut total = 0_u64;
    for file in rows {
        let (path, size) = receipt_path(place, file)?;
        total += size;
        if total > MAX_MESSAGE {
            return Err(invalid("received-file manifest exceeds its bound"));
        }
        verified_bytes(path, size, &file["sha256"])?;
    }
    Ok(())
}

pub(super) fn read_current(
    source: &Value,
    channel: &str,
    id: &str,
    digest: &str,
    offset: usize,
) -> io::Result<Value> {
    read_current_with(source, channel, id, digest, offset, download_url)
}

pub(super) fn read_current_with(
    source: &Value,
    channel: &str,
    id: &str,
    digest: &str,
    offset: usize,
    receive: impl FnOnce(&str, u64) -> io::Result<Vec<u8>>,
) -> io::Result<Value> {
    if !snowflake(channel)
        || !snowflake(id)
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid("invalid attachment identity"));
    }
    let visible = visible(source)?;
    if visible.is_forwarded() {
        return Err(invalid("unsupported original attachment source"));
    }
    let mut matches = visible.assets.iter().filter(|(file, _)| file["id"] == id);
    let (raw, forwarded) = matches
        .next()
        .ok_or_else(|| invalid("attachment is outside the authorized source"))?;
    if matches.next().is_some() {
        return Err(invalid("duplicate Discord attachment ID"));
    }
    let file = parse(channel, raw, *forwarded)?;
    if offset as u64 > file.size {
        return Err(invalid("attachment offset exceeds the visible file"));
    }
    let bytes = receive(&file.url, file.size)?;
    if bytes.len() as u64 != file.size || format!("{:x}", Sha256::digest(&bytes)) != digest {
        return Err(invalid(
            "Discord attachment bytes do not match the requested digest",
        ));
    }
    file_page(id, digest, &file.filename, offset, &bytes)
}

pub(super) fn read_granted(
    place: &Path,
    files: &Value,
    id: &str,
    digest: &str,
    offset: u64,
) -> io::Result<Value> {
    let file = files
        .as_array()
        .and_then(|files| {
            files
                .iter()
                .find(|file| file["id"] == id && file["sha256"] == digest)
        })
        .ok_or_else(|| invalid("attachment is outside the active received-file grant"))?;
    let (path, size) = receipt_path(place, file)?;
    if offset > size {
        return Err(invalid("attachment offset exceeds the pinned file"));
    }
    let bytes = verified_bytes(path, size, &file["sha256"])?;
    file_page(
        id,
        digest,
        file["filename"]
            .as_str()
            .ok_or_else(|| invalid("invalid received attachment name"))?,
        offset as usize,
        &bytes,
    )
}

fn file_page(
    id: &str,
    digest: &str,
    filename: &str,
    offset: usize,
    bytes: &[u8],
) -> io::Result<Value> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let end = offset.saturating_add(8192).min(bytes.len());
    let range = bytes
        .get(offset..end)
        .ok_or_else(|| invalid("attachment offset exceeds the pinned file"))?;
    Ok(
        json!({"id":id,"sha256":digest,"filename":filename,"offset":offset,"next_offset":end,
        "complete":end==bytes.len(),"encoding":"base64","data":STANDARD.encode(range)}),
    )
}

fn receipt_path<'a>(place: &Path, file: &'a Value) -> io::Result<(&'a Path, u64)> {
    let root = place.join("received-files-v1");
    let id = file["id"]
        .as_str()
        .filter(|id| snowflake(id))
        .ok_or_else(|| invalid("invalid received attachment ID"))?;
    let size = file["size"]
        .as_u64()
        .filter(|size| *size <= MAX_FILE)
        .ok_or_else(|| invalid("invalid received attachment size"))?;
    let path = Path::new(
        file["path"]
            .as_str()
            .ok_or_else(|| invalid("invalid received attachment path"))?,
    );
    let bundle = path
        .parent()
        .ok_or_else(|| invalid("missing received attachment bundle"))?;
    if bundle.parent() != Some(root.as_path())
        || !bundle
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        || path.file_name().and_then(|name| name.to_str()) != Some(format!("{id}.bin").as_str())
    {
        return Err(invalid("received attachment path is outside the place"));
    }
    existing_private(&root)?;
    existing_private(bundle)?;
    Ok((path, size))
}

fn existing_private(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(invalid("received attachment directory is not private"));
    }
    Ok(())
}

fn verified_bytes(path: &Path, size: u64, digest: &Value) -> io::Result<Vec<u8>> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = fd.metadata()?;
    if !metadata.is_file()
        || metadata.mode() & 0o377 != 0
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.len() != size
    {
        return Err(invalid("received attachment custody changed"));
    }
    let mut bytes = Vec::new();
    fd.take(size + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != size || *digest != format!("{:x}", Sha256::digest(&bytes)) {
        return Err(invalid("received attachment content changed"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forwarded_files_and_quotes_inherit_only_the_verified_visible_copy() {
        use super::super::{config::Config, receipt::Inbox};
        let place =
            std::env::temp_dir().join(format!("swarm-forwarded-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&place).unwrap();
        let cfg = Config(
            json!({"mode":"personal","installation_id":"fixture","application_id":"44",
            "owner_id":"15","dm_channel_id":"33","daemon_socket":"/tmp/forwarded"}),
        );
        let source = json!({"id":"11","author":{"id":"15"},"channel_id":"33","type":0,"content":"",
            "message_reference":{"type":1,"channel_id":"99","message_id":"91"},
            "attachments":[],"message_snapshots":[{"message":{"content":"visible quote",
                "attachments":[{"id":"22","filename":"data.csv","size":4,
                    "url":"https://cdn.discordapp.com/attachments/33/22/data.csv?sig=fixture"}]}}]});
        let files = capture_with(&place, &source, "33", usize::MAX, |file| {
            assert!(file.forwarded);
            Ok(b"a,b\n".to_vec())
        })
        .unwrap();
        assert_eq!(files[0]["forwarded"], true);
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.checkpoint("10").unwrap();
        let receipt = inbox.admit(&source).unwrap().unwrap();
        assert_eq!(receipt["received_files"], json!(files));
        assert_eq!(receipt["author"]["id"], "15");
        assert_eq!(receipt["route"]["channel_id"], "33");
        assert!(receipt["text"].as_str().unwrap().contains("visible quote"));
        let mut foreign = source.clone();
        foreign["message_snapshots"][0]["message"]["attachments"][0]["url"] =
            json!("https://cdn.discordapp.com/attachments/99/22/data.csv?sig=original-channel");
        assert!(
            capture_with(&place, &foreign, "33", usize::MAX, |_| panic!(
                "scope attempted download"
            ))
            .is_err()
        );
        let mut fabricated = source.clone();
        fabricated["message_reference"] = Value::Null;
        assert!(inbox.admit(&fabricated).unwrap().is_none());
        std::fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn oversized_prompt_creates_no_bundle_and_abandoned_stage_reclaims_safely() {
        let place = std::env::temp_dir().join(format!(
            "swarm-attach-budget-{}",
            runtime::random_id().unwrap()
        ));
        runtime::private_dir(&place).unwrap();
        let source = json!({"id":"11","author":{"id":"15"},"attachments":[{"id":"22","filename":"a.csv",
            "size":4,"url":"https://cdn.discordapp.com/attachments/33/22/a.csv"}]});
        assert!(
            capture_with(&place, &source, "33", 4, |_| panic!(
                "overflow reached download"
            ))
            .is_err()
        );
        let root = place.join("received-files-v1");
        assert!(!root.exists());
        let abandoned = root.join(format!(".stage-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&abandoned).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(abandoned.join("22.bin"))
            .unwrap()
            .write_all(b"partial")
            .unwrap();
        capture_with(&place, &source, "33", usize::MAX, |_| Ok(b"a,b\n".to_vec())).unwrap();
        assert!(!abandoned.exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn pressure_preserves_replay_and_refuses_new_content_before_download() {
        let place =
            crate::test_temp::root().join(format!("swarm-full-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&place).unwrap();
        let source = json!({"id":"11","author":{"id":"15"},"attachments":[{"id":"22",
            "filename":"a.csv","size":4,"url":"https://cdn.discordapp.com/attachments/33/22/a.csv"}]});
        let files = fixture_capture_bytes(&place, &source, "33", b"a,b\n").unwrap();
        let root = place.join("received-files-v1");
        for i in 0..MAX_STORE / MAX_MESSAGE {
            let dir = root.join(format!("{i:064x}"));
            runtime::private_dir(&dir).unwrap();
            for label in ["1.bin", "2.bin", "manifest.json"] {
                let file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(dir.join(label))
                    .unwrap();
                if label.ends_with(".bin") {
                    file.set_len(MAX_FILE).unwrap();
                }
            }
        }
        let capture = |msg: &Value| {
            capture_with(&place, msg, "33", usize::MAX, |_| {
                panic!("unexpected attachment download")
            })
        };
        let mut another = source.clone();
        another["id"] = json!("12");
        let error = capture(&another).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(error.to_string().contains("retention limit"));
        assert_eq!(capture(&source).unwrap(), files);
        let foreign = root.join(format!(".stage-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&foreign).unwrap();
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(foreign.join("unrecognized"))
            .unwrap();
        assert!(capture(&another).is_err());
        assert_eq!(capture(&source).unwrap(), files);
        assert!(foreign.join("unrecognized").exists());
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn personal_slots_share_the_primary_store_lock_and_capacity() {
        use crate::discord::{config::Config, receipt::Inbox};
        let root =
            crate::test_temp::root().join(format!("family-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&root).unwrap();
        let place = root.canonicalize().unwrap();
        let mut cfg = Config(
            json!({"mode":"personal","installation_id":"fixture","application_id":"44",
            "owner_id":"15","dm_channel_id":"33","daemon_socket":"/tmp/native-attach"}),
        );
        let mut primary = Inbox::open(&place, &cfg).unwrap();
        primary.enable_replies("10").unwrap();
        let child = place.join("v-c");
        runtime::private_dir(&child).unwrap();
        cfg.0["discussion_slot"] = json!("codex");
        let mut slot = Inbox::open(&child, &cfg).unwrap();
        slot.enable_replies("10").unwrap();
        let p = fs::symlink_metadata(&place).unwrap();
        let d = fs::symlink_metadata(&child).unwrap();
        let marker = json!({"version":1,"identity":slot.late_data()["identity"],"parent":[p.dev(),p.ino()],"directory":[d.dev(),d.ino()]});
        let source = json!({"id":"11","author":{"id":"15"},"attachments":[{"id":"22",
            "filename":"a.csv","size":4,"url":"https://cdn.discordapp.com/attachments/33/22/a.csv"}]});
        assert!(fixture_capture_bytes(&child, &source, "33", b"a,b\n").is_err());
        runtime::write_json(&place.join("v-c.id"), &marker).unwrap();
        let guard = lock_store(&place.join("received-files-v1")).unwrap();
        assert!(fixture_capture_bytes(&child, &source, "33", b"a,b\n").is_err());
        drop(guard);
        let replay = fixture_capture_bytes(&child, &source, "33", b"a,b\n").unwrap();
        assert!(Path::new(replay[0]["path"].as_str().unwrap()).starts_with(&child));
        for i in 0..MAX_STORE / MAX_MESSAGE {
            let dir = child.join("received-files-v1").join(format!("{i:064x}"));
            runtime::private_dir(&dir).unwrap();
            for label in ["1.bin", "2.bin", "manifest.json"] {
                let file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(dir.join(label))
                    .unwrap();
                if label.ends_with(".bin") {
                    file.set_len(MAX_FILE).unwrap();
                }
            }
        }
        let err = capture_with(&place, &source, "33", usize::MAX, |_| {
            panic!("over-budget download")
        })
        .unwrap_err();
        assert!(err.to_string().contains("retention limit"));
        assert_eq!(
            fixture_capture_bytes(&child, &source, "33", b"a,b\n").unwrap(),
            replay
        );
        fs::rename(&child, place.join("displaced")).unwrap();
        assert!(slot_snapshots(&place).is_err());
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn displaced_store_cannot_publish_a_capture_into_the_previous_directory() {
        let place = crate::test_temp::root()
            .join(format!("swarm-replaced-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&place).unwrap();
        let source = json!({"id":"11","author":{"id":"15"},"attachments":[{"id":"22",
            "filename":"a.csv","size":4,"url":"https://cdn.discordapp.com/attachments/33/22/a.csv"}]});
        let root = place.join("received-files-v1");
        let displaced = place.join("displaced");
        let result = capture_with(&place, &source, "33", usize::MAX, |_| {
            fs::rename(&root, &displaced)?;
            runtime::private_dir(&root)?;
            Ok(b"a,b\n".to_vec())
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        assert_eq!(fs::read_dir(displaced).unwrap().count(), 0);
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn concurrent_capture_cannot_reclaim_an_unfinished_download() {
        let place = crate::test_temp::root()
            .join(format!("swarm-staging-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&place).unwrap();
        let source = json!({"id":"11","author":{"id":"15"},"attachments":[{"id":"22",
            "filename":"a.csv","size":4,"url":"https://cdn.discordapp.com/attachments/33/22/a.csv"}]});
        let capture = |source: &Value| {
            capture_with(&place, source, "33", usize::MAX, |_| {
                assert!(
                    capture_with(&place, source, "33", usize::MAX, |_| panic!(
                        "competing download"
                    ))
                    .is_err()
                );
                Err(io::Error::other("lost download"))
            })
        };
        assert_eq!(capture(&source).unwrap_err().to_string(), "lost download");
        let root = place.join("received-files-v1");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fixture_capture_bytes(&place, &source, "33", b"a,b\n").unwrap();
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn attachment_only_dm_reaches_native_cutover_with_exact_pinned_bytes() {
        use super::super::{config::Config, receipt::Inbox};
        let place = std::env::temp_dir().join(format!(
            "swarm-attach-native-{}",
            runtime::random_id().unwrap()
        ));
        runtime::private_dir(&place).unwrap();
        let canonical = place.canonicalize().unwrap();
        let cfg = Config(
            json!({"mode":"personal","installation_id":"fixture","application_id":"44",
            "owner_id":"15","dm_channel_id":"33","daemon_socket":"/tmp/native-attach"}),
        );
        let source = json!({"id":"11","author":{"id":"15"},"channel_id":"33","type":0,"content":"",
            "attachments":[{"id":"22","filename":"data.csv","size":4,"url":"https://cdn.discordapp.com/attachments/33/22/data.csv?sig=fixture"}]});
        capture_with(&place, &source, "33", usize::MAX, |_| Ok(b"a,b\n".to_vec())).unwrap();
        let mut inbox = Inbox::open(&place, &cfg).unwrap();
        inbox.checkpoint("10").unwrap();
        let receipt = inbox.admit(&source).unwrap().unwrap();
        assert_eq!(receipt["received_files"][0]["filename"], "data.csv");
        assert!(
            receipt["text"]
                .as_str()
                .unwrap()
                .contains("Received attachments")
        );
        let scope = json!({"installation_id":"fixture","application_id":"44","owner_id":"15","channel_id":"33",
            "supervisor_socket":"/tmp/native-attach","launch":{"manager":{"auth_file":canonical.join("manager-v1/bridge.auth")}}});
        let binding = json!({"provider":"codex"});
        let composer = json!({"session":"s","text":receipt["text"],
            "origin":{"message_id":"11","revision":receipt["revision"],"request_id":receipt["operation_id"]},
            "manager_admission":{"binding":binding,"nonce":"a".repeat(64)}});
        let state = json!({"generation":1,"launch":scope["launch"],"session":"s","binding":binding,
            "input":{"operation":"fixture","source_id":"11","composer":composer}});
        inbox
            .cutover("11", receipt["revision"].as_str().unwrap(), state.clone())
            .unwrap();
        crate::discord::verify_connector_input(&scope, "fixture", &composer, None).unwrap();
        let path = receipt["received_files"][0]["path"].as_str().unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            crate::discord::verify_connector_input(&scope, "fixture", &composer, None).is_err()
        );
        fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(!receipt["text"].as_str().unwrap().contains(path));
        let fresh = |id: &str| {
            assert_eq!(id, "11");
            Ok(Some(source.clone()))
        };
        let digest = receipt["received_files"][0]["sha256"].as_str().unwrap();
        assert!(
            inbox
                .read_active_attachment(&cfg, &state["input"], "22", digest, 0, fresh)
                .is_err()
        );
        let mut accepted = state;
        accepted["input"]["turn_id"] = json!("native-turn");
        inbox.settled_input("11", accepted.clone()).unwrap();
        let chunk = inbox
            .read_active_attachment(&cfg, &accepted["input"], "22", digest, 2, fresh)
            .unwrap();
        assert_eq!(chunk["data"], "Ygo=");
        let mut edited = source.clone();
        edited["edited_timestamp"] = json!("2026-01-01T00:00:00Z");
        let mut removed = source.clone();
        removed["attachments"] = json!([]);
        for replay in [None, Some(edited), Some(removed)] {
            assert!(
                inbox
                    .read_active_attachment(&cfg, &accepted["input"], "22", digest, 0, |_| Ok(
                        replay.clone()
                    ))
                    .is_err()
            );
        }

        assert!(
            inbox
                .read_active_attachment(&cfg, &accepted["input"], "23", digest, 0, fresh)
                .is_err()
        );
        assert!(
            inbox
                .read_active_attachment(&cfg, &accepted["input"], "22", &"0".repeat(64), 0, fresh)
                .is_err()
        );
        let mut stale = accepted["input"].clone();
        stale["turn_id"] = json!("another-turn");
        assert!(
            inbox
                .read_active_attachment(&cfg, &stale, "22", digest, 0, fresh)
                .is_err()
        );
        inbox.set_manager(Value::Null).unwrap();
        assert!(
            inbox
                .read_active_attachment(&cfg, &accepted["input"], "22", digest, 0, fresh)
                .is_err()
        );
        fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn accepted_team_reads_recertify_direct_and_forwarded_sources_during_gap() {
        use super::super::{config::Config, receipt::Inbox, team_thread::Route};
        for (forwarded, webhook) in [(false, false), (true, false), (false, true)] {
            let place = std::env::temp_dir().join(format!(
                "swarm-attach-team-{}",
                runtime::random_id().unwrap()
            ));
            runtime::private_dir(&place).unwrap();
            let mut cfg = Config(json!({
                "mode":"teammate","installation_id":"fixture","application_id":"44",
                "owner_id":"15","dm_channel_id":"30","daemon_socket":"/tmp/native-attach",
                "guild_ids":["55"],"team_discussion":{"guild_id":"55","thread_id":"33"}
            }));
            if webhook {
                cfg.0["trusted_webhook_ids"] = json!(["16"]);
            }
            let file = json!({"id":"22","filename":"data.csv","size":4,
                "url":"https://cdn.discordapp.com/attachments/33/22/data.csv?sig=fixture"});
            let mut source = json!({"id":"11","author":{"id":"16"},"guild_id":"55",
                "channel_id":"33","type":0,"content":"source","attachments":[]});
            if forwarded {
                source["message_reference"] = json!({"type":1,"channel_id":"99","message_id":"56"});
                source["message_snapshots"] = json!([{"message":{"content":"x".repeat(500),
                    "attachments":[file]}}]);
            } else {
                source["attachments"] = json!([file]);
            }
            if webhook {
                source["author"] = json!({"id":"16","bot":true});
                source["webhook_id"] = json!("16");
                source["type"] = json!(19);
            }
            capture_with(&place, &source, "33", usize::MAX, |_| Ok(b"a,b\n".to_vec())).unwrap();
            let mut inbox = Inbox::open(&place, &cfg).unwrap();
            inbox.checkpoint("10").unwrap();
            inbox.checkpoint_team("10").unwrap();
            let route = Route::configured(&cfg).unwrap().unwrap();
            let receipt = inbox.admit_team(&cfg, &route, &source).unwrap().unwrap();
            let mut state = json!({"input":{"source_id":"11","composer":{
                "origin":{"revision":receipt["revision"]},"manager_admission":{"nonce":"a".repeat(64)}
            }}});
            inbox
                .cutover("11", receipt["revision"].as_str().unwrap(), state.clone())
                .unwrap();
            state["input"]["turn_id"] = json!("native-turn");
            inbox.settled_input("11", state.clone()).unwrap();
            inbox.mark_team_gap().unwrap();

            let digest = receipt["received_files"][0]["sha256"].as_str().unwrap();
            let read = |fresh: io::Result<Option<Value>>| {
                let mut fresh = Some(fresh);
                inbox.read_active_attachment(&cfg, &state["input"], "22", digest, 0, |id| {
                    assert_eq!(id, "11");
                    fresh.take().unwrap()
                })
            };
            assert_eq!(read(Ok(Some(source.clone()))).unwrap()["data"], "YSxiCg==");
            if webhook {
                assert_eq!(receipt["webhook_id"], "16");
                let mut revoked = cfg.clone();
                revoked.0["trusted_webhook_ids"] = json!([]);
                assert!(
                    inbox
                        .read_active_attachment(&revoked, &state["input"], "22", digest, 0, |_| Ok(
                            Some(source.clone())
                        ))
                        .is_err()
                );
                let mut human = source.clone();
                human["webhook_id"] = Value::Null;
                human["author"]["bot"] = json!(false);
                assert!(read(Ok(Some(human))).is_err());
            }
            assert!(read(Ok(None)).is_err());
            assert!(read(Err(io::Error::other("REST unavailable"))).is_err());
            let mut altered = source.clone();
            if forwarded {
                // A revision beyond the admitted quote excerpt still invalidates the grant.
                altered["message_snapshots"][0]["message"]["content"] =
                    json!(format!("{}y", "x".repeat(499)));
            } else {
                altered["content"] = json!("changed");
            }
            assert!(read(Ok(Some(altered))).is_err());
            let mut removed = source;
            if forwarded {
                removed["message_snapshots"][0]["message"]["attachments"] = json!([]);
            } else {
                removed["attachments"] = json!([]);
            }
            assert!(read(Ok(Some(removed))).is_err());
            fs::remove_dir_all(place).unwrap();
        }
    }

    #[test]
    fn replay_uses_pinned_bytes_and_refuses_changed_permissions_or_other_cdn_paths() {
        let place = crate::test_temp::root()
            .join(format!("swarm-received-{}", runtime::random_id().unwrap()));
        runtime::private_dir(&place).unwrap();
        let mut source = json!({"id":"11","author":{"id":"15"},"attachments":[{"id":"22",
            "filename":"report one.csv","size":4,"url":"https://cdn.discordapp.com/attachments/33/22/report%20one.csv?sig=first"}]});
        let files = capture_with(&place, &source, "33", usize::MAX, |file| {
            assert_eq!(file.id, "22");
            Ok(b"a,b\n".to_vec())
        })
        .unwrap();
        verify_receipt(&place, &json!(files)).unwrap();
        source["attachments"][0]["url"] =
            json!("https://cdn.discordapp.com/attachments/33/22/report%20one.csv?sig=second");
        assert_eq!(
            capture_with(&place, &source, "33", usize::MAX, |_| panic!(
                "replay attempted redownload"
            ))
            .unwrap(),
            files
        );
        for url in [
            "https://example.com/attachments/33/22/report%20one.csv",
            "https://cdn.discordapp.com/attachments/34/22/report%20one.csv",
            "https://cdn.discordapp.com/attachments/33/23/report%20one.csv",
            "https://cdn.discordapp.com/attachments/33/22/other.csv",
            "https://cdn.discordapp.com:443/attachments/33/22/report%20one.csv",
        ] {
            source["attachments"][0]["url"] = json!(url);
            assert!(
                capture_with(&place, &source, "33", usize::MAX, |_| panic!(
                    "unsafe URL reached transport"
                ))
                .is_err()
            );
        }
        let path = files[0]["path"].as_str().unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(verify_receipt(&place, &json!(files)).is_err());
        fs::write(path, b"x,y\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(verify_receipt(&place, &json!(files)).is_err());
        fs::remove_dir_all(place).unwrap();
    }
}
