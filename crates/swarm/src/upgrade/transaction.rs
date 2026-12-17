//! Install transactions with durable route switches, cold custody, and live-switch adoption.
pub(super) mod carry;
pub(super) mod first_install;
pub(super) mod live_switch;

use super::{
    ADMISSION_LOCK, archive, ensure_admission_lock, go_cutover, invalid, live_journal, owner_file,
    pins, signers,
};
use crate::supervisor::runtime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::fd::AsRawFd,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

// Keep the original feed available for clients that only accept the root signature.
const CHANNEL_BASE: &str =
    "https://github.com/Nathandela/swarm/releases/download/rust-native-preview-v2";
const CHANNEL_MANIFEST: &str = "rust-native-preview.json";
const ADMIN: [&str; 2] = ["swarm-rust-install.py", "swarm-rust-install.md"];
const GROUPS: [&str; 3] = ["darwin_all", "linux_arm64", "linux_amd64"];
const METADATA_LIMIT: usize = 8 * 1024 * 1024;

pub(super) struct Options<'a> {
    pub step: &'a str,
    pub dist: Option<PathBuf>,
    pub json: bool,
    pub allow_downgrade: bool,
    pub check_media: bool,
    /// Lets `--unattended` carry running sessions; interactive activation always does.
    pub carry: bool,
    pub dry_run: bool,
}

#[derive(Serialize, Deserialize)]
struct Route {
    active: String,
    previous: Option<String>,
    held: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Stage {
    route: Option<PathBuf>,
    from: String,
    to: String,
    downgrade: bool,
}

fn read(path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular release file"));
    }
    archive::read_bounded(file, limit)
}

fn value(path: &Path) -> io::Result<Value> {
    Ok(serde_json::from_slice(&read(path, METADATA_LIMIT)?)?)
}

fn required<'a>(value: &'a Value, key: &str) -> io::Result<&'a str> {
    value[key]
        .as_str()
        .ok_or_else(|| invalid("release metadata field is absent"))
}

fn durable(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()
}

fn dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700).create(path)
}

fn save(path: &Path, record: &impl Serialize) -> io::Result<()> {
    let parent = path.parent().unwrap();
    let tmp = parent.join(format!(".swarm-record-{}", runtime::random_id()?));
    durable(&tmp, &serde_json::to_vec(record)?, 0o600)?;
    fs::rename(tmp, path)?;
    File::open(parent)?.sync_all()
}

fn secure_lock(path: &Path) -> io::Result<File> {
    let lock = owner_file(path, false)?;
    // SAFETY: flock borrows the open descriptor.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (held, disk) = (lock.metadata()?, fs::symlink_metadata(path)?);
    if (held.dev(), held.ino()) != (disk.dev(), disk.ino()) {
        return Err(invalid("upgrade lease was replaced"));
    }
    Ok(lock)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Prefix {
    Number(u64),
    String(String),
}
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Version([u64; 3], bool, Vec<Prefix>);
fn version(src: &str) -> io::Result<Version> {
    let (base, tail) = src
        .split_once('-')
        .map_or((src, None), |(base, tail)| (base, Some(tail)));
    let parts = base
        .split('.')
        .map(|part| {
            if part.is_empty()
                || (part.len() > 1 && part.starts_with('0'))
                || !part.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid("invalid release version"));
            }
            part.parse::<u64>().map_err(io::Error::other)
        })
        .collect::<io::Result<Vec<_>>>()?
        .try_into()
        .map_err(|_| invalid("invalid release version"))?;
    let mut prerelease = Vec::new();
    if let Some(tail) = tail {
        for part in tail.split('.') {
            if part.is_empty()
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
            {
                return Err(invalid("invalid preview prerelease version"));
            }
            prerelease.push(match part.parse() {
                Ok(n) => Prefix::Number(n),
                Err(_) => Prefix::String(part.into()),
            });
        }
    }
    Ok(Version(parts, tail.is_none(), prerelease))
}

fn release_path(root: &Path, slot: &str) -> io::Result<PathBuf> {
    let (ver, source) = slot
        .rsplit_once('-')
        .ok_or_else(|| invalid("invalid release slot"))?;
    version(ver)?;
    if !archive::hex(source, 40) {
        return Err(invalid("invalid release source identity"));
    }
    Ok(root.join("releases").join(slot))
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
                return Err(invalid(
                    "managed directory must belong to this user and be private",
                ));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn validate_optional_live_fields(card: &Value) -> io::Result<()> {
    if !card["live_adoption"].is_null() && card["live_adoption"].as_u64().is_none_or(|ver| ver == 0)
    {
        return Err(invalid("invalid live_adoption capability in release card"));
    }
    if !card["forward_adoption_sources"].is_null() {
        let sources = card["forward_adoption_sources"]
            .as_array()
            .ok_or_else(|| invalid("invalid forward_adoption_sources in release card"))?;
        let mut seen = BTreeSet::new();
        for item in sources {
            let sha = item
                .as_str()
                .filter(|sha| archive::hex(sha, 40))
                .ok_or_else(|| invalid("invalid forward_adoption_sources entry in release card"))?;
            if !seen.insert(sha) {
                return Err(invalid(
                    "duplicate forward_adoption_sources entry in release card",
                ));
            }
        }
    }
    Ok(())
}

fn card_id(card: &Value) -> io::Result<String> {
    if card["format"] != 1
        || card["managed_format"] != 1
        || card["upgrade_runtime"] != 2
        || card["channel"] != "rust-native-preview"
        || card["state_abi"].as_u64().is_none_or(|abi| abi == 0)
    {
        return Err(invalid(
            "release does not support this native managed channel",
        ));
    }
    validate_optional_live_fields(card)?;
    Ok(format!(
        "{}-{}",
        required(card, "version")?,
        required(card, "source")?
    ))
}

fn route(root: &Path) -> io::Result<Route> {
    let target = fs::read_link(root.join("current"))?;
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if target.parent() != Some(Path::new("routes"))
        || !name.starts_with("route-")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(invalid("invalid current release route"));
    }
    let route: Route = serde_json::from_value(value(&root.join(target).join("record.json"))?)?;
    let active = release_path(root, &route.active)?;
    if fs::canonicalize(root.join("swarm"))? != active.join("swarm") {
        return Err(invalid("launcher does not match active release route"));
    }
    if let Some(previous) = &route.previous {
        release_path(root, previous)?;
    }
    Ok(route)
}

fn point(root: &Path, route: Route) -> io::Result<()> {
    let name = format!("route-{}", runtime::random_id()?);
    let relative = Path::new("routes").join(name);
    let destination = root.join(&relative);
    dir(&destination)?;
    durable(
        &destination.join("record.json"),
        &serde_json::to_vec(&route)?,
        0o600,
    )?;
    symlink(
        Path::new("../..")
            .join("releases")
            .join(&route.active)
            .join("swarm"),
        destination.join("swarm"),
    )?;
    File::open(&destination)?.sync_all()?;
    File::open(root.join("routes"))?.sync_all()?;
    let tmp = root.join(format!(".swarm-switch-{}", runtime::random_id()?));
    symlink(relative, &tmp)?;
    fs::rename(tmp, root.join("current"))?;
    File::open(root)?.sync_all()
}

enum Feed {
    Local(PathBuf),
    Online(Box<ureq::Agent>),
}
impl Feed {
    fn open(dist: Option<PathBuf>) -> Self {
        match dist {
            Some(path) => Self::Local(path),
            None => Self::Online(Box::new(
                ureq::Agent::config_builder()
                    .https_only(true)
                    .max_redirects(4)
                    .timeout_global(Some(Duration::from_secs(120)))
                    .build()
                    .into(),
            )),
        }
    }
    fn get(&self, name: &str, limit: usize) -> io::Result<Vec<u8>> {
        match self {
            Self::Local(path) => read(&path.join(name), limit),
            Self::Online(agent) => {
                let mut response =
                    agent
                        .get(format!("{CHANNEL_BASE}/{name}"))
                        .call()
                        .map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::NotConnected,
                                "preview channel unavailable",
                            )
                        })?;
                archive::read_bounded(response.body_mut().as_reader(), limit)
            }
        }
    }
}

fn assets(sums: &BTreeMap<String, String>) -> io::Result<(&str, String, &'static str)> {
    if sums.len() != ADMIN.len() + GROUPS.len() + 1
        || !sums.contains_key(CHANNEL_MANIFEST)
        || ADMIN.iter().any(|name| !sums.contains_key(*name))
    {
        return Err(invalid("incomplete signed Rust artifact set"));
    }
    let group = if cfg!(target_os = "macos") {
        "darwin_all"
    } else if cfg!(target_arch = "aarch64") {
        "linux_arm64"
    } else {
        "linux_amd64"
    };
    for name in sums.keys() {
        if let Some(ver) = name
            .strip_prefix("swarm-rust_")
            .and_then(|s| s.strip_suffix(&format!("_{group}.tar.gz")))
        {
            version(ver)?;
            if GROUPS
                .iter()
                .any(|group| !sums.contains_key(&format!("swarm-rust_{ver}_{group}.tar.gz")))
            {
                return Err(invalid("inconsistent signed release versions"));
            }
            return Ok((ver, name.clone(), group));
        }
    }
    Err(invalid("signed assets omit this architecture"))
}

fn channel_source(input: &[u8], expected: &str, version: &str) -> io::Result<String> {
    if archive::sha(input) != expected {
        return Err(invalid("signed channel manifest digest differs"));
    }
    let manifest: Value = serde_json::from_slice(input)?;
    let source = required(&manifest, "source")?;
    if manifest["channel"] != "rust-native-preview"
        || manifest["version"] != version
        || !archive::hex(source, 40)
    {
        return Err(invalid("signed channel identity differs"));
    }
    Ok(source.to_owned())
}

struct SignedAsset {
    version: String,
    name: String,
    group: &'static str,
    source: String,
    sums: BTreeMap<String, String>,
    proof: BTreeMap<String, Vec<u8>>,
}

impl SignedAsset {
    fn verify(feed: &Feed, metadata: &[u8], key: &[u8]) -> io::Result<Self> {
        let sig_bytes = feed.get("checksums.txt.sig", 4096)?;
        let key = std::str::from_utf8(key).map_err(io::Error::other)?;
        let sig = std::str::from_utf8(&sig_bytes).map_err(io::Error::other)?;
        let mut signers_bytes = None;
        let sums = archive::checksums(key, metadata, sig, || {
            let data = feed.get(signers::FILE, signers::LIMIT)?;
            signers_bytes = Some(data.clone());
            Ok(data)
        })?;
        let (version, name, group) = assets(&sums)?;
        let channel_bytes = feed.get(CHANNEL_MANIFEST, 4096)?;
        let source = channel_source(&channel_bytes, &sums[CHANNEL_MANIFEST], version)?;
        let version = version.to_owned();
        let mut proof = BTreeMap::from([
            ("checksums.txt".to_owned(), metadata.to_vec()),
            ("checksums.txt.sig".to_owned(), sig_bytes),
            (CHANNEL_MANIFEST.to_owned(), channel_bytes),
        ]);
        if let Some(signers) = signers_bytes {
            proof.insert(signers::FILE.to_owned(), signers);
        }
        Ok(Self {
            version,
            name,
            group,
            source,
            sums,
            proof,
        })
    }

    fn contents(&mut self, feed: &Feed) -> io::Result<(archive::Files, Value)> {
        let archive_bytes = feed.get(&self.name, archive::MAX_ARCHIVE)?;
        let files = archive::unpack(&archive_bytes, &self.sums[&self.name])?;
        let card = archive_card(&files, &self.version, self.group)?;
        if card["source"] != self.source {
            return Err(invalid(
                "signed archive source differs from the channel manifest",
            ));
        }
        self.proof.insert(self.name.clone(), archive_bytes);
        Ok((files, card))
    }

    fn add_installer(&mut self, feed: &Feed, files: &mut archive::Files) -> io::Result<()> {
        for name in ADMIN {
            let data = feed.get(name, METADATA_LIMIT)?;
            if archive::sha(&data) != self.sums[name] {
                return Err(invalid("signed installer bytes differ"));
            }
            self.proof.insert(name.into(), data.clone());
            files.insert(name.into(), data);
        }
        Ok(())
    }
}

fn archive_card(files: &archive::Files, ver: &str, group: &str) -> io::Result<Value> {
    let get = |name: &str| {
        files
            .get(name)
            .map(Vec::as_slice)
            .ok_or_else(|| invalid("required release member is missing"))
    };
    let card: Value = serde_json::from_slice(get("compat.json")?)?;
    card_id(&card)?;
    let pins = get("media-pins.json")?;
    if card["version"] != ver || card["media_pins_sha256"] != archive::sha(pins) {
        return Err(invalid("release card does not match signed asset"));
    }
    let pins: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_slice(pins)?;
    let media = match group {
        "darwin_all" => &["darwin-aarch64", "darwin-x86_64"][..],
        "linux_arm64" => &["linux-aarch64"][..],
        _ => &["linux-x86_64"][..],
    };
    if pins.len() != 4
        || [
            "darwin-aarch64",
            "darwin-x86_64",
            "linux-aarch64",
            "linux-x86_64",
        ]
        .iter()
        .any(|key| !pins.contains_key(*key))
    {
        return Err(invalid("release media platform set differs"));
    }
    let mut expected = BTreeSet::from([
        "swarm".to_owned(),
        "compat.json".into(),
        "media-pins.json".into(),
        "LICENSE".into(),
    ]);
    for platform in media {
        let pins = &pins[*platform];
        let native = match *platform {
            "darwin-aarch64" => "darwin-arm64",
            "darwin-x86_64" => "darwin-x64",
            "linux-aarch64" => "linux-arm64-gnu",
            _ => "linux-x64-gnu",
        };
        let addon = format!("node_modules/@snazzah/davey-{native}/package.json");
        let required = [
            "node",
            "NODE-LICENSE",
            "swarm-discord-voice",
            "media.mjs",
            "package.json",
            "package-lock.json",
            &addon,
        ];
        if required.iter().any(|name| !pins.contains_key(*name)) {
            return Err(invalid(
                "signed release is missing a required media component",
            ));
        }
        for (relative, sum) in pins {
            if !archive::safe_name(relative)
                || !required.contains(&relative.as_str()) && !relative.starts_with("node_modules/")
            {
                return Err(invalid("unexpected pinned media member"));
            }
            let path = format!("media/{platform}/{relative}");
            if &archive::sha(get(&path)?) != sum {
                return Err(invalid("signed media member differs from its pin"));
            }
            expected.insert(path);
        }
    }
    let inventory: BTreeMap<String, Value> = serde_json::from_slice(get("notices/cargo.json")?)?;
    expected.extend(
        [
            "notices/cargo.json",
            "notices/toolchain/COPYRIGHT-library.html",
            "notices/davey/LICENSE",
            "notices/davey/Cargo.lock",
            "notices/davey/source.json",
        ]
        .map(str::to_owned),
    );
    for item in inventory.values() {
        for name in item["notice_files"]
            .as_array()
            .ok_or_else(|| invalid("invalid Cargo notice inventory"))?
        {
            let name = name
                .as_str()
                .filter(|name| name.starts_with("notices/crates/"))
                .ok_or_else(|| invalid("invalid Cargo notice location"))?;
            expected.insert(name.to_owned());
        }
    }
    expected.extend(
        files
            .keys()
            .filter(|name| {
                name.strip_prefix("notices/toolchain/")
                    .is_some_and(|name| !name.contains('/') && name.ends_with(".txt"))
            })
            .cloned(),
    );
    if expected.len() != files.len() || expected.iter().any(|name| !files.contains_key(name)) {
        return Err(invalid(
            "signed archive contains unlisted or retired members",
        ));
    }
    Ok(card)
}

fn release_executable(slot: &Path, card: &Value, media: bool) -> io::Result<()> {
    let exe = slot.join("swarm");
    let out = Command::new(&exe)
        .arg("release-info")
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !out.status.success() || serde_json::from_slice::<Value>(&out.stdout)? != *card {
        return Err(invalid(
            "staged application does not match its release card",
        ));
    }
    if media
        && !Command::new(exe)
            .arg("release-check-media")
            .env_clear()
            .stdin(Stdio::null())
            .status()?
            .success()
    {
        return Err(invalid("staged media check failed"));
    }
    Ok(())
}

fn slot_members(
    path: &Path,
    root: &Path,
    depth: usize,
    result: &mut BTreeMap<String, String>,
) -> io::Result<()> {
    use sha2::{Digest, Sha256};
    if depth > 32 {
        return Err(invalid("release slot is nested too deeply"));
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            slot_members(&path, root, depth + 1, result)?;
            continue;
        }
        let name = path
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .ok_or_else(|| invalid("invalid release slot path"))?;
        if !kind.is_file() || !archive::safe_name(name) || result.len() >= 16_384 {
            return Err(invalid("unsafe release slot member"));
        }
        if name != ".members.json" {
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&path)?;
            let meta = file.metadata()?;
            if !meta.is_file()
                || meta.len() > archive::MAX_ARCHIVE as u64
                || meta.nlink() != 1
                || meta.uid() != runtime::uid()
                || meta.mode() & 0o777 != archive::file_mode(name)
            {
                return Err(invalid("unsafe release slot file"));
            }
            let mut hash = Sha256::new();
            let bytes = io::copy(&mut file, &mut hash)?;
            if bytes != meta.len() {
                return Err(invalid("release slot file size changed"));
            }
            result.insert(name.into(), format!("{:x}", hash.finalize()));
        }
    }
    Ok(())
}

fn verify_slot(slot: &Path) -> io::Result<Value> {
    let meta = fs::symlink_metadata(slot)?;
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid("release slot is absent or unsafe"));
    }
    let members: BTreeMap<String, String> = serde_json::from_slice(&archive::read_bounded(
        owner_file(&slot.join(".members.json"), false)?,
        METADATA_LIMIT,
    )?)?;
    let mut actual = BTreeMap::new();
    slot_members(slot, slot, 0, &mut actual)?;
    if members != actual {
        return Err(invalid(
            "release slot contents differ from the staged manifest",
        ));
    }
    let card = value(&slot.join("compat.json"))?;
    if slot.file_name().and_then(|name| name.to_str()) != Some(card_id(&card)?.as_str()) {
        return Err(invalid("release slot identity differs"));
    }
    release_executable(slot, &card, false)?;
    Ok(card)
}

fn write_slot(root: &Path, files: archive::Files, card: &Value, media: bool) -> io::Result<String> {
    let name = card_id(card)?;
    let target = release_path(root, &name)?;
    let manifest: BTreeMap<_, _> = files
        .iter()
        .map(|(name, data)| (name, archive::sha(data)))
        .collect();
    match fs::symlink_metadata(&target) {
        Ok(_) => {
            let existing = verify_slot(&target)?;
            let previous: BTreeMap<String, String> =
                serde_json::from_value(value(&target.join(".members.json"))?)?;
            if &existing != card
                || previous
                    .iter()
                    .any(|(name, sum)| manifest.get(name) != Some(sum))
                || previous.len() != manifest.len()
            {
                return Err(invalid("immutable release slot differs from signed bytes"));
            }
            if media {
                release_executable(&target, card, true)?;
            }
            return Ok(name);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let stage = target
        .parent()
        .unwrap()
        .join(format!(".swarm-stage-{}", runtime::random_id()?));
    dir(&stage)?;
    let result = (|| {
        let mut directories = BTreeSet::new();
        for (relative, contents) in &files {
            let path = stage.join(relative);
            let mut parent = stage.clone();
            for name in Path::new(relative).parent().unwrap().components() {
                parent.push(name);
                if directories.insert(parent.clone()) {
                    dir(&parent)?;
                }
            }
            durable(&path, contents, archive::file_mode(relative))?;
        }
        durable(
            &stage.join(".members.json"),
            &serde_json::to_vec(&manifest)?,
            0o600,
        )?;
        release_executable(&stage, card, media)?;
        for path in directories.iter().rev() {
            File::open(path)?.sync_all()?;
        }
        File::open(&stage)?.sync_all()?;
        fs::rename(&stage, &target)?;
        File::open(target.parent().unwrap())?.sync_all()?;
        Ok(name)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

fn proof_path(root: &Path, slot: &str) -> io::Result<PathBuf> {
    release_path(root, slot)?;
    Ok(root.join("proofs").join(slot))
}

fn write_proof(root: &Path, slot_name: &str, proof: &BTreeMap<String, Vec<u8>>) -> io::Result<()> {
    let proofs = root.join("proofs");
    ensure_private_dir(&proofs)?;
    let target = proof_path(root, slot_name)?;
    match fs::symlink_metadata(&target) {
        Ok(meta) => {
            if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
                return Err(invalid("release proof directory is unsafe"));
            }
            let mut existing = BTreeMap::new();
            for entry in fs::read_dir(&target)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !entry.file_type()?.is_file() || name.contains('/') {
                    return Err(invalid("unexpected entry in release proof directory"));
                }
                let data =
                    archive::read_bounded(owner_file(&entry.path(), false)?, archive::MAX_ARCHIVE)?;
                existing.insert(name, archive::sha(&data));
            }
            let expected: BTreeMap<_, _> = proof
                .iter()
                .map(|(name, data)| (name.clone(), archive::sha(data)))
                .collect();
            if existing != expected {
                return Err(invalid("immutable release proof differs from signed bytes"));
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let stage = proofs.join(format!(".swarm-proof-{}", runtime::random_id()?));
    dir(&stage)?;
    let result = (|| {
        for (name, data) in proof {
            if name.is_empty()
                || name.contains('/')
                || name.contains('\\')
                || matches!(name.as_str(), "." | "..")
            {
                return Err(invalid("invalid release proof member"));
            }
            durable(&stage.join(name), data, 0o600)?;
        }
        File::open(&stage)?.sync_all()?;
        fs::rename(&stage, &target)?;
        File::open(&proofs)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// Verifies the offline signed proof bundle for `slot_name` against `public.pem` and
/// compares every archived member digest to the on-disk slot BEFORE invoking any target binary.
fn verify_proof_and_slot(root: &Path, slot_name: &str) -> io::Result<Value> {
    let proof_dir = proof_path(root, slot_name)?;
    let proof_meta = fs::symlink_metadata(&proof_dir)?;
    if !proof_meta.is_dir() || proof_meta.uid() != runtime::uid() || proof_meta.mode() & 0o077 != 0
    {
        return Err(invalid("release proof directory is absent or unsafe"));
    }
    let key = archive::read_bounded(owner_file(&root.join("public.pem"), false)?, 4096)?;
    let feed = Feed::Local(proof_dir);
    let metadata = feed.get("checksums.txt", 32 * 1024)?;
    let mut asset = SignedAsset::verify(&feed, &metadata, &key)?;
    let (mut files, card) = asset.contents(&feed)?;
    asset.add_installer(&feed, &mut files)?;
    if card_id(&card)? != slot_name {
        return Err(invalid("signed proof release identity differs from slot"));
    }
    let expected: BTreeMap<String, String> = files
        .iter()
        .map(|(name, data)| (name.clone(), archive::sha(data)))
        .collect();
    let slot = release_path(root, slot_name)?;
    let meta = fs::symlink_metadata(&slot)?;
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid("release slot is absent or unsafe"));
    }
    let recorded: BTreeMap<String, String> = serde_json::from_slice(&archive::read_bounded(
        owner_file(&slot.join(".members.json"), false)?,
        METADATA_LIMIT,
    )?)?;
    if recorded != expected {
        return Err(invalid(
            "release slot member inventory differs from signed proof",
        ));
    }
    let mut actual = BTreeMap::new();
    slot_members(&slot, &slot, 0, &mut actual)?;
    if actual != expected {
        return Err(invalid(
            "on-disk release slot differs from signed proof inventory",
        ));
    }
    let disk_card = value(&slot.join("compat.json"))?;
    if disk_card != card {
        return Err(invalid("on-disk release card differs from signed proof"));
    }
    release_executable(&slot, &card, false)?;
    Ok(card)
}

fn forward_adoption_eligible(old: &Value, new: &Value) -> io::Result<Result<(), String>> {
    validate_optional_live_fields(old)?;
    validate_optional_live_fields(new)?;
    if compatible(old, new).is_err() {
        return Ok(Err(
            "release compatibility differs; live adoption requires matching ABI and wire versions"
                .into(),
        ));
    }
    if old["live_adoption"].as_u64() != Some(crate::release::LIVE_ADOPTION_VERSION)
        || new["live_adoption"].as_u64() != Some(crate::release::LIVE_ADOPTION_VERSION)
    {
        return Ok(Err(
            "active or target release does not support live adoption version 1".into(),
        ));
    }
    let Some(sources) = new["forward_adoption_sources"].as_array() else {
        return Ok(Err(
            "target release does not advertise forward adoption sources".into(),
        ));
    };
    let old_ver = required(old, "version")?;
    let new_ver = required(new, "version")?;
    if version(new_ver)? <= version(old_ver)? {
        return Ok(Err(
            "live adoption only permits forward version transitions".into(),
        ));
    }
    let old_source = required(old, "source")?;
    if !sources.iter().any(|item| item == old_source) {
        return Ok(Err(format!(
            "target release {new_ver} does not authorize live adoption from source {old_source}"
        )));
    }
    Ok(Ok(()))
}

fn compatible(old: &Value, new: &Value) -> io::Result<()> {
    for field in [
        "channel",
        "managed_format",
        "upgrade_runtime",
        "state_abi",
        "protocol",
        "shimwire",
        "media_protocol",
    ] {
        if old[field].is_null() || old[field] != new[field] {
            return Err(invalid(
                "release compatibility differs; use a qualified offline migration",
            ));
        }
    }
    Ok(())
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn reverse_allowed(root: &Path, name: &str, current: &Value, target: &Value) -> io::Result<()> {
    if !exists(&root.join("effects").join(name))? {
        return Ok(());
    }
    let revoked = || {
        invalid(
            "active release may have written; keep it available for read/export and reconcile state offline",
        )
    };
    let sources = current["rollback_sources"].as_array().ok_or_else(revoked)?;
    let target = required(target, "source")?;
    if sources
        .iter()
        .all(|value| value.as_str().is_some_and(|sha| archive::hex(sha, 40)))
        && sources.iter().any(|value| value == target)
    {
        Ok(())
    } else {
        Err(revoked())
    }
}

fn rendered(as_json: bool, data: Value, plain: String) {
    if as_json {
        println!("{data}");
    } else {
        println!("{plain}");
    }
}

fn report(
    root: &Path,
    opts: &Options<'_>,
    installed: &str,
    outcome: &str,
    detail: &str,
    latest: &str,
) -> io::Result<u8> {
    use time::format_description::well_known::Rfc3339;
    let at = time::OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(io::Error::other)?;
    let mut data = json!({"checked_at":at,"installed":installed,"owner":"self","outcome":outcome,"detail":detail});
    if !latest.is_empty() {
        data["latest"] = latest.into();
        if outcome == "staged" {
            data["staged_version"] = latest.into();
        }
    }
    save(&root.join("upgrade.json"), &data)?;
    rendered(opts.json, data, format!("{outcome}: {detail}"));
    Ok(0)
}

fn check(
    opts: &Options<'_>,
    installed: &str,
    action: &str,
    reason: &str,
    latest: &str,
    refusal: &str,
) -> u8 {
    let display = if latest.is_empty() {
        "(unresolved)"
    } else {
        latest
    };
    rendered(
        opts.json,
        json!({"Action": action,"Reason": reason,"Latest":latest,
        "Owner":"self","RefuseOutcome":refusal}),
        format!("installed {installed}, latest {display}: would {action} ({reason})"),
    );
    0
}

/// Removes inflight markers whose writer is gone or whose PID now names another process.
fn reap_dead_writers(root: &Path) -> io::Result<Vec<String>> {
    let inflight = root.join("inflight");
    let mut reaped = Vec::new();
    for entry in fs::read_dir(&inflight)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let Some((pid, birth)) = name
            .split_once('-')
            .and_then(|(pid, birth)| Some((pid.parse::<u32>().ok()?, birth.parse::<u64>().ok()?)))
        else {
            continue;
        };
        let dead = match runtime::birth(pid) {
            Ok(current) => current != birth,
            Err(error) => {
                error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
            }
        };
        if dead {
            fs::remove_file(inflight.join(&name))?;
            reaped.push(name);
        }
    }
    if !reaped.is_empty() {
        File::open(&inflight)?.sync_all()?;
    }
    Ok(reaped)
}

fn reap_dead_pins(root: &Path) -> io::Result<()> {
    let dir = root.join(pins::DIR);
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !meta.is_dir() || meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
        return Err(invalid("pins directory is unsafe"));
    }
    let mut removed = false;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if !name.ends_with(".json") || name.starts_with('.') {
            return Err(invalid("unexpected or corrupt generation pin entry"));
        }
        let lock = match secure_lock(&path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "a live generation pin holds the installation",
                ));
            }
            Err(error) => return Err(error),
        };
        let bytes = archive::read_bounded(lock.try_clone()?, 16 * 1024)?;
        let record: pins::PinRecord = serde_json::from_slice(&bytes)?;
        if pins::process_liveness(record.pid, record.birth, record.boot_id.as_deref())? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "a live generation pin holds the installation",
            ));
        }
        fs::remove_file(&path)?;
        removed = true;
    }
    if removed {
        File::open(&dir)?.sync_all()?;
    }
    Ok(())
}

fn writer_locks(root: &Path) -> io::Result<Vec<File>> {
    ensure_admission_lock(root)?;
    let mut custody = vec![
        secure_lock(&root.join(ADMISSION_LOCK))?,
        secure_lock(&root.join("writers.lock"))?,
    ];
    let scope = crate::ipc::state_path()?;
    let daemon = scope.join("daemon.lock");
    let paths = BTreeSet::from([
        daemon.clone(),
        scope.join(".rust-state-writer.lock"),
        crate::ipc::env_path("SWARM_DAEMON_LOCK").unwrap_or(daemon),
    ]);
    let mut known = BTreeSet::new();
    for path in paths {
        if exists(&path)? {
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_file() {
                return Err(invalid("unsafe configured state writer lock"));
            }
            if known.insert((meta.dev(), meta.ino())) {
                custody.push(secure_lock(&path)?);
            }
        }
    }
    // With the exclusive lease held, a marker whose process is gone can no longer write.
    for name in reap_dead_writers(root)? {
        eprintln!("upgrade: reaped dead writer marker {name}");
    }
    reap_dead_pins(root)?;
    if fs::read_dir(root.join("inflight"))?
        .next()
        .transpose()?
        .is_some()
    {
        return Err(invalid(
            "unfinished managed writers require offline ownership and effect reconciliation",
        ));
    }
    Ok(custody)
}

/// Whether the route already left `from`, so a rerun does not switch twice.
fn already_switched(root: &Path, from: &str) -> io::Result<bool> {
    Ok(!from.is_empty() && route(root)?.active != from)
}

fn field_of(path: &Path, key: &str) -> io::Result<String> {
    Ok(value(path)?[key].as_str().unwrap_or_default().to_owned())
}

/// Refuses an activation or rollback that cannot switch, before any session is stopped.
fn precheck(root: &Path, step: &str) -> io::Result<()> {
    if go_cutover::Binding::open(root)?.is_some() {
        return Err(invalid(
            "managed generation changes require finalizing the Go cutover",
        ));
    }
    let current = route(root)?;
    if step == "rollback" {
        return current
            .previous
            .map(drop)
            .ok_or_else(|| invalid("no previous release slot"));
    }
    let pending = root.join("staged.json");
    let route_id = fs::read_link(root.join("current"))?;
    if exists(&pending)?
        && matches_route(
            &serde_json::from_value(value(&pending)?)?,
            &current,
            &route_id,
        )
    {
        Ok(())
    } else {
        Err(invalid("no stage for the active release"))
    }
}

/// Validates both slots and compatibility before any session is stopped by `--carry`.
fn precheck_carry(
    root: &Path,
    step: &str,
    expected_target: Option<&str>,
    expected_route: Option<&Path>,
) -> io::Result<String> {
    if go_cutover::Binding::open(root)?.is_some() {
        return Err(invalid(
            "managed generation changes require finalizing the Go cutover",
        ));
    }
    if step != "activate" {
        return Err(invalid("--carry is only supported for activation"));
    }
    let current = route(root)?;
    let route_id = fs::read_link(root.join("current"))?;
    if let Some(expected) = expected_route
        && expected != route_id
    {
        return Err(invalid(
            "active release route changed after unattended stage",
        ));
    }
    let pending = root.join("staged.json");
    if !exists(&pending)? {
        return Err(invalid("no stage for the active release"));
    }
    let staged: Stage = serde_json::from_value(value(&pending)?)?;
    if !matches_route(&staged, &current, &route_id) {
        return Err(invalid("no stage for the active release"));
    }
    if let Some(expected) = expected_target
        && expected != staged.to
    {
        return Err(invalid("staged release changed after unattended stage"));
    }
    let old = verify_slot(&release_path(root, &current.active)?)?;
    let target = verify_slot(&release_path(root, &staged.to)?)?;
    compatible(&old, &target)?;
    let installed = required(&old, "version")?;
    let latest = required(&target, "version")?;
    if current.held.as_deref() == Some(latest) {
        return Err(invalid("this version was rolled back"));
    }
    match version(latest)?.cmp(&version(installed)?) {
        Ordering::Less => {
            if !staged.downgrade {
                return Err(invalid("staged downgrade was not selected explicitly"));
            }
            reverse_allowed(root, &current.active, &old, &target)?;
        }
        Ordering::Equal => return Err(invalid("staged release is already current")),
        Ordering::Greater => (),
    }
    Ok(staged.to)
}

fn map_would_block(opts: &Options<'_>, result: io::Result<u8>) -> io::Result<u8> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            let defer = matches!(opts.step, "activate" | "rollback" | "unattended");
            let outcome = if defer { "deferred-wirebump" } else { "busy" };
            let detail = "a managed writer or upgrader holds the installation lease";
            rendered(
                opts.json,
                json!({"outcome":outcome,"detail":detail}),
                format!("{outcome}: {detail}"),
            );
            Ok(if defer || opts.step == "seal-go-rollback" {
                2
            } else {
                0
            })
        }
        result => result,
    }
}

pub(super) fn run(root: &Path, exe: &Path, opts: Options<'_>) -> io::Result<u8> {
    if matches!(opts.step, "carry" | "carry-restore") {
        return carry::work(root, exe, opts.step == "carry-restore");
    }
    if opts.step == "restore" {
        return carry::restore(root, exe, &opts);
    }
    if opts.step == "unattended" && opts.carry {
        // Stage first, then bind carry to that exact staged route and destination.
        let stage = Options {
            step: "stage",
            dist: opts.dist.clone(),
            ..opts
        };
        let stage_code = map_would_block(&stage, transaction_cold(root, exe, &stage))?;
        if stage_code != 0 || field_of(&root.join("upgrade.json"), "outcome")? != "staged" {
            return Ok(stage_code);
        }
        let staged: Stage = serde_json::from_value(value(&root.join("staged.json"))?)?;
        let activate = Options {
            step: "activate",
            carry: true,
            ..stage
        };
        if let Some(code) = carry::begin(
            root,
            exe,
            &activate,
            Some(&staged.to),
            staged.route.as_deref(),
        )? {
            return Ok(code);
        }
        return map_would_block(&activate, transaction_cold(root, exe, &activate));
    }
    if opts.step == "activate" && opts.carry {
        if let Some(code) = carry::begin(root, exe, &opts, None, None)? {
            return Ok(code);
        }
        return map_would_block(&opts, transaction_cold(root, exe, &opts));
    }
    if opts.step == "activate" {
        return live_switch::activate(root, exe, &opts);
    }
    // `rollback`, `unattended` (cold), `stage`, `check`, `status`, `seal-go-rollback`.
    map_would_block(&opts, transaction_cold(root, exe, &opts))
}

fn transaction_cold(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<u8> {
    if matches!(opts.step, "status" | "check") {
        return transaction(root, exe, opts);
    }
    let carry_path = root.join("carry.lock");
    owner_file(&carry_path, true)?;
    let _carry = secure_lock(&carry_path)?;
    if matches!(opts.step, "activate" | "rollback" | "unattended")
        && live_journal::is_pending(root)?
    {
        return Err(invalid(
            "interrupted live switch is pending; run `swarm upgrade --activate` to recover",
        ));
    }
    transaction(root, exe, opts)
}

fn matches_route(stage: &Stage, current: &Route, route_id: &Path) -> bool {
    stage.from == current.active && stage.route.as_deref() == Some(route_id)
}

fn transaction(root: &Path, exe: &Path, opts: &Options<'_>) -> io::Result<u8> {
    let _admin = if opts.step == "status" {
        None
    } else {
        Some(secure_lock(&root.join("admin.lock"))?)
    };
    let current = route(root)?;
    let route_id = fs::read_link(root.join("current"))?;
    let active = release_path(root, &current.active)?;
    if exe != active.join("swarm") {
        return Err(invalid("use the current managed launcher"));
    }
    let binding = go_cutover::Binding::open(root)?;
    if opts.step == "seal-go-rollback" {
        let binding = binding.ok_or_else(|| invalid("installation has no Go cutover binding"))?;
        let _writers = secure_lock(&root.join("writers.lock"))?;
        binding.active(root)?;
        if fs::read_dir(root.join("inflight"))?
            .next()
            .transpose()?
            .is_some()
        {
            return Err(invalid(
                "unfinished Rust writers require reconciliation before Go rollback",
            ));
        }
        go_cutover::clear_seal(root)?;
        crate::supervisor::export_stopped_go()?;
        durable(&root.join(go_cutover::ROLLBACK_SEAL), b"1\n", 0o600)?;
        File::open(root)?.sync_all()?;
        println!("Go rollback sealed");
        return Ok(0);
    }
    if binding.is_some() && !matches!(opts.step, "check" | "status") {
        return Err(invalid(
            "managed generation changes require finalizing the Go cutover",
        ));
    }
    let card = value(&active.join("compat.json"))?;
    let installed = required(&card, "version")?;
    let pending = root.join("staged.json");
    let mut staged: Option<Stage> = if exists(&pending)? {
        Some(serde_json::from_value(value(&pending)?)?)
    } else {
        None
    };
    staged = staged.filter(|stage| matches_route(stage, &current, &route_id));
    if opts.step == "status" {
        let unfinished = fs::read_dir(root.join("inflight"))?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<BTreeSet<_>>>()?;
        println!(
            "{}",
            json!({"owner":"self","active":current.active,"previous":current.previous,"held":current.held,
            "staged":staged,"unfinished_writers":unfinished,"active_may_have_written":exists(&root.join("effects").join(&current.active))?,
            "pins":pins::summary_readonly(root),
            "live_switch":live_journal::summary_readonly(root),
            "carry":carry::load(&root.join(carry::MANIFEST)).ok().map(|m| carry::shown(&m))})
        );
        return Ok(0);
    }
    if matches!(opts.step, "check" | "stage" | "unattended") {
        let feed = Feed::open(opts.dist.clone());
        let metadata = feed.get("checksums.txt", 32 * 1024);
        let bytes = match metadata {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotConnected => {
                let detail = "signed Rust preview channel unavailable";
                return if opts.step == "check" {
                    Ok(check(opts, installed, "refuse", detail, "", "offline"))
                } else {
                    report(root, opts, installed, "offline", detail, "")
                };
            }
            Err(error) => return Err(error),
        };
        let key = archive::read_bounded(owner_file(&root.join("public.pem"), false)?, 4096)?;
        let mut asset = SignedAsset::verify(&feed, &bytes, &key)?;
        let latest = asset.version.clone();
        let cmp = version(&latest)?.cmp(&version(installed)?);
        let allow = opts.allow_downgrade && opts.step != "unattended";
        let (action, outcome, reason) = if current.held.as_deref() == Some(latest.as_str()) {
            ("refuse", "held", "this version was rolled back".to_owned())
        } else if cmp == Ordering::Equal {
            ("current", "current", format!("{installed} is current"))
        } else if cmp == Ordering::Less && !allow {
            (
                "refuse",
                "refused-downgrade",
                "use --allow-downgrade for a qualified older release".into(),
            )
        } else {
            ("stage", "", format!("{installed} -> {latest}"))
        };
        if opts.step == "check" {
            return Ok(check(
                opts,
                installed,
                action,
                &reason,
                &latest,
                if action == "refuse" { outcome } else { "" },
            ));
        }
        if action != "stage" {
            return report(root, opts, installed, outcome, &reason, &latest);
        }
        let (mut files, target) = asset.contents(&feed)?;
        compatible(&verify_slot(&active)?, &target)?;
        asset.add_installer(&feed, &mut files)?;
        let slot_name = write_slot(root, files, &target, opts.check_media)?;
        write_proof(root, &slot_name, &asset.proof)?;
        let next = Stage {
            route: Some(route_id),
            from: current.active.clone(),
            to: slot_name,
            downgrade: cmp == Ordering::Less,
        };
        save(&pending, &next)?;
        if opts.step == "stage" {
            return report(root, opts, installed, "staged", &next.to, &latest);
        }
        staged = Some(next);
    }

    let _custody = writer_locks(root)?;
    let old = verify_slot(&active)?;
    if opts.step == "rollback" {
        let target = current
            .previous
            .as_deref()
            .ok_or_else(|| invalid("no previous release slot"))?;
        let previous = verify_slot(&release_path(root, target)?)?;
        compatible(&old, &previous)?;
        reverse_allowed(root, &current.active, &old, &previous)?;
        point(
            root,
            Route {
                active: target.into(),
                previous: None,
                held: Some(installed.into()),
            },
        )?;
        return report(
            root,
            opts,
            installed,
            "rolled-back",
            target,
            required(&previous, "version")?,
        );
    }
    let staged = staged.ok_or_else(|| invalid("no stage for the active release"))?;
    let target = verify_slot(&release_path(root, &staged.to)?)?;
    compatible(&old, &target)?;
    let latest = required(&target, "version")?;
    if current.held.as_deref() == Some(latest) {
        return report(
            root,
            opts,
            installed,
            "held",
            "this version was rolled back",
            latest,
        );
    }
    match version(latest)?.cmp(&version(installed)?) {
        Ordering::Less => {
            if !staged.downgrade {
                return Err(invalid("staged downgrade was not selected explicitly"));
            }
            reverse_allowed(root, &current.active, &old, &target)?;
        }
        Ordering::Equal => return Err(invalid("staged release is already current")),
        Ordering::Greater => (),
    }
    point(
        root,
        Route {
            active: staged.to.clone(),
            previous: Some(current.active),
            held: current.held,
        },
    )?;
    report(root, opts, installed, "activated", &staged.to, latest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_rollback_seal_fails_when_another_upgrade_holds_the_lease() {
        let root = crate::test_temp::root()
            .join(format!("swarm-go-seal-{}", runtime::random_id().unwrap()));
        dir(&root).unwrap();
        let lock = root.join("admin.lock");
        durable(&lock, b"", 0o600).unwrap();
        let holder = secure_lock(&lock).unwrap();
        assert_eq!(
            run(
                &root,
                &root.join("swarm"),
                Options {
                    step: "seal-go-rollback",
                    dist: None,
                    json: false,
                    allow_downgrade: false,
                    check_media: false,
                    carry: false,
                    dry_run: false,
                }
            )
            .unwrap(),
            2
        );
        assert!(!root.join(go_cutover::ROLLBACK_SEAL).exists());
        drop(holder);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn carry_precheck_refuses_before_any_session_stops() {
        let root = crate::test_temp::root()
            .join(format!("swarm-precheck-{}", runtime::random_id().unwrap()));
        dir(&root).unwrap();
        for name in ["releases", "routes"] {
            dir(&root.join(name)).unwrap();
        }
        let old = format!("0.1.0-{}", "a".repeat(40));
        dir(&root.join("releases").join(&old)).unwrap();
        durable(&root.join("releases").join(&old).join("swarm"), b"", 0o755).unwrap();
        symlink("current/swarm", root.join("swarm")).unwrap();
        let first = Route {
            active: old.clone(),
            previous: None,
            held: None,
        };
        point(&root, first).unwrap();
        assert!(precheck(&root, "activate").is_err());
        assert!(precheck(&root, "rollback").is_err());
        let stage = Stage {
            route: Some(fs::read_link(root.join("current")).unwrap()),
            from: old,
            to: format!("0.2.0-{}", "b".repeat(40)),
            downgrade: false,
        };
        save(&root.join("staged.json"), &stage).unwrap();
        assert!(precheck(&root, "activate").is_ok());
        assert!(!already_switched(&root, &stage.from).unwrap());
        assert!(!already_switched(&root, "").unwrap());
        dir(&root.join("releases").join(&stage.to)).unwrap();
        durable(
            &root.join("releases").join(&stage.to).join("swarm"),
            b"",
            0o755,
        )
        .unwrap();
        let next = Route {
            active: stage.to.clone(),
            previous: Some(stage.from.clone()),
            held: None,
        };
        point(&root, next).unwrap();
        assert!(already_switched(&root, &stage.from).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_provably_dead_inflight_markers_are_reaped() {
        let root =
            crate::test_temp::root().join(format!("swarm-reap-{}", runtime::random_id().unwrap()));
        dir(&root).unwrap();
        dir(&root.join("inflight")).unwrap();
        let pid = std::process::id();
        let birth = runtime::birth(pid).unwrap();
        let live = format!("{pid}-{birth}");
        let recycled = format!("{pid}-{}", birth + 1);
        let gone = format!("{}-1", i32::MAX);
        for name in [&live, &recycled, &gone] {
            durable(&root.join("inflight").join(name), b"gen", 0o600).unwrap();
        }
        let mut reaped = reap_dead_writers(&root).unwrap();
        reaped.sort();
        let mut expected = vec![gone.clone(), recycled.clone()];
        expected.sort();
        assert_eq!(reaped, expected);
        assert!(root.join("inflight").join(&live).exists());
        assert!(!root.join("inflight").join(&gone).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn artifact_identity_does_not_guess_channel_or_arch() {
        let mut sums = ADMIN
            .iter()
            .map(|name| (name.to_string(), "a".repeat(64)))
            .collect::<BTreeMap<_, _>>();
        assert!(assets(&sums).is_err());
        sums.insert(CHANNEL_MANIFEST.into(), "d".repeat(64));
        for group in GROUPS {
            sums.insert(format!("swarm-rust_0.2.0_{group}.tar.gz"), "b".repeat(64));
        }
        assert_eq!(assets(&sums).unwrap().0, "0.2.0");
        sums.remove("swarm-rust_0.2.0_linux_arm64.tar.gz");
        sums.insert("swarm_0.2.0_linux_arm64.tar.gz".into(), "c".repeat(64));
        assert!(assets(&sums).is_err());
        assert!(version("0.2.0-rc.2").unwrap() < version("0.2.0-rc.10").unwrap());
        assert!(version("0.2.0-rc.10").unwrap() < version("0.2.0").unwrap());
    }

    #[test]
    fn channel_identity_must_match_the_signed_source_and_version() {
        let input = serde_json::to_vec(&json!({
            "channel":"rust-native-preview","version":"0.2.0","source":"e".repeat(40)
        }))
        .unwrap();
        let digest = archive::sha(&input);
        assert_eq!(
            channel_source(&input, &digest, "0.2.0").unwrap(),
            "e".repeat(40)
        );
        assert!(channel_source(&input, &digest, "0.1.0").is_err());
        assert!(channel_source(&input, &"f".repeat(64), "0.2.0").is_err());
        let legacy = serde_json::to_vec(&json!({
            "channel":"rust-preview","version":"0.2.0","source":"e".repeat(40)
        }))
        .unwrap();
        assert!(channel_source(&legacy, &archive::sha(&legacy), "0.2.0").is_err());
    }

    #[test]
    fn reverse_after_effects_requires_the_exact_prior_source() {
        let root = std::env::temp_dir().join(format!(
            "swarm-native-reverse-{}",
            runtime::random_id().unwrap()
        ));
        dir(&root).unwrap();
        dir(&root.join("effects")).unwrap();
        let previous = json!({"source":"a".repeat(40)});
        let read_compatible = json!({"rollback_sources":[previous["source"]]});
        let unproven = json!({"rollback_sources":["b".repeat(40)]});
        assert!(reverse_allowed(&root, "active", &unproven, &previous).is_ok());
        durable(&root.join("effects/active"), b"", 0o600).unwrap();
        durable(&root.join("recent-work"), b"new work", 0o600).unwrap();
        assert!(reverse_allowed(&root, "active", &unproven, &previous).is_err());
        assert!(reverse_allowed(&root, "active", &read_compatible, &previous).is_ok());
        assert_eq!(fs::read(root.join("recent-work")).unwrap(), b"new work");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn route_switch_records_previous_generation_and_excludes_another_holder() {
        let root = crate::test_temp::root().join(format!(
            "swarm-native-upgrade-{}",
            runtime::random_id().unwrap()
        ));
        dir(&root).unwrap();
        for name in ["releases", "routes", "inflight"] {
            dir(&root.join(name)).unwrap();
        }
        let old = format!("0.1.0-{}", "a".repeat(40));
        let new = format!("0.2.0-{}", "b".repeat(40));
        for name in [&old, &new] {
            let slot = root.join("releases").join(name);
            dir(&slot).unwrap();
            durable(&slot.join("swarm"), b"test", 0o755).unwrap();
        }
        durable(&root.join("writers.lock"), b"", 0o600).unwrap();
        symlink("current/swarm", root.join("swarm")).unwrap();
        point(
            &root,
            Route {
                active: old.clone(),
                previous: None,
                held: None,
            },
        )
        .unwrap();
        assert_eq!(route(&root).unwrap().active, old);
        let stage = Stage {
            route: Some(fs::read_link(root.join("current")).unwrap()),
            from: old.clone(),
            to: new.clone(),
            downgrade: false,
        };
        assert!(matches_route(
            &stage,
            &route(&root).unwrap(),
            &fs::read_link(root.join("current")).unwrap()
        ));
        let held = secure_lock(&root.join("writers.lock")).unwrap();
        assert!(secure_lock(&root.join("writers.lock")).is_err());
        drop(held);
        point(
            &root,
            Route {
                active: new.clone(),
                previous: Some(old.clone()),
                held: None,
            },
        )
        .unwrap();
        let record = route(&root).unwrap();
        assert_eq!(record.active, new);
        assert_eq!(record.previous, Some(old.clone()));
        point(
            &root,
            Route {
                active: old,
                previous: None,
                held: Some("0.2.0".into()),
            },
        )
        .unwrap();
        let restored = route(&root).unwrap();
        assert_eq!(restored.active, stage.from);
        assert!(!matches_route(
            &stage,
            &restored,
            &fs::read_link(root.join("current")).unwrap()
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn forward_adoption_requires_matching_abi_capability_direction_and_source() {
        let base = |ver: &str, src: &str| {
            json!({
                "format": 1,
                "managed_format": 1,
                "upgrade_runtime": 2,
                "state_abi": 1,
                "protocol": 1,
                "shimwire": 1,
                "media_protocol": 1,
                "channel": "rust-native-preview",
                "version": ver,
                "source": src,
                "live_adoption": 1,
                "forward_adoption_sources": [],
            })
        };
        let old_sha = "a".repeat(40);
        let new_sha = "b".repeat(40);
        let old = base("1.0.20", &old_sha);
        let mut target = base("1.0.21", &new_sha);

        // Empty forward list defers cleanly (not corrupt).
        assert!(forward_adoption_eligible(&old, &target).unwrap().is_err());

        // Authorized exact source succeeds.
        target["forward_adoption_sources"] = json!([old_sha]);
        assert!(forward_adoption_eligible(&old, &target).unwrap().is_ok());

        // Reverse direction or equal version is refused even if listed.
        let mut reverse = base("1.0.19", &new_sha);
        reverse["forward_adoption_sources"] = json!([old_sha]);
        assert!(forward_adoption_eligible(&old, &reverse).unwrap().is_err());
        let mut equal = base("1.0.20", &new_sha);
        equal["forward_adoption_sources"] = json!([old_sha]);
        assert!(forward_adoption_eligible(&old, &equal).unwrap().is_err());

        // ABI mismatch is refused.
        let mut bump = target.clone();
        bump["shimwire"] = json!(2);
        assert!(forward_adoption_eligible(&old, &bump).unwrap().is_err());

        // Missing or unknown live_adoption version is refused.
        let mut legacy = old.clone();
        legacy.as_object_mut().unwrap().remove("live_adoption");
        assert!(
            forward_adoption_eligible(&legacy, &target)
                .unwrap()
                .is_err()
        );
        let mut future = target.clone();
        future["live_adoption"] = json!(2);
        assert!(forward_adoption_eligible(&old, &future).unwrap().is_err());

        // Malformed forward_adoption_sources (non-hex, duplicate, non-array) returns error.
        for malformed in [
            json!(["not-hex"]),
            json!([old_sha, old_sha]),
            json!("string"),
        ] {
            let mut bad = target.clone();
            bad["forward_adoption_sources"] = malformed;
            assert!(forward_adoption_eligible(&old, &bad).is_err());
        }
    }

    #[test]
    fn write_proof_is_immutable_and_reap_dead_pins_respects_live_holders() {
        let root = crate::test_temp::root()
            .join(format!("swarm-proof-pin-{}", runtime::random_id().unwrap()));
        dir(&root).unwrap();
        let slot = format!("1.0.21-{}", "b".repeat(40));
        let proof = BTreeMap::from([
            ("checksums.txt".to_owned(), b"sums".to_vec()),
            ("checksums.txt.sig".to_owned(), b"sig".to_vec()),
        ]);
        write_proof(&root, &slot, &proof).unwrap();
        // Writing identical proof is idempotent.
        write_proof(&root, &slot, &proof).unwrap();
        // Altered proof is rejected.
        let altered = BTreeMap::from([
            ("checksums.txt".to_owned(), b"tampered".to_vec()),
            ("checksums.txt.sig".to_owned(), b"sig".to_vec()),
        ]);
        assert!(write_proof(&root, &slot, &altered).is_err());

        // Cold reap_dead_pins refuses when a live pin holds LOCK_SH, and reaps a dead one.
        let live_pin = pins::publish(
            &root,
            &slot,
            pins::PinSpec::Board {
                state_root: root.clone(),
                state_identity: [1, 2],
                endpoint: "ep-12345678".into(),
            },
        )
        .unwrap();
        let err = reap_dead_pins(&root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        live_pin.remove();

        // Place a provably dead pin and verify cold reap removes it.
        let dead_path = root
            .join(pins::DIR)
            .join(format!("board-{}-1.json", i32::MAX));
        let dead = pins::PinRecord {
            schema: 1,
            role: "board".into(),
            slot,
            state_root: root.to_str().unwrap().into(),
            state_identity: [1, 2],
            endpoint: "ep-12345678".into(),
            boot_id: crate::supervisor::session::boot_id(),
            pid: i32::MAX as u32,
            birth: 1,
            lock_identity: None,
            socket_identity: None,
            session_id: None,
            inflight: None,
            owner_identity: None,
            token_sha256: None,
        };
        durable(&dead_path, &serde_json::to_vec(&dead).unwrap(), 0o600).unwrap();
        reap_dead_pins(&root).unwrap();
        assert!(!dead_path.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
