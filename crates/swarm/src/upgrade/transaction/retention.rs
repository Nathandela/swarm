//! Retire at most one unreachable pin-aware generation at a cold maintenance boundary.
use super::*;
use crate::upgrade::pins;
use rustix::fs::{
    AtFlags, Dir, FlockOperation, Mode, OFlags, RenameFlags, flock, fstat, openat, renameat_with,
    statat, unlinkat,
};
use sha2::{Digest, Sha256};

const INTENT: &str = "retiring.json";
const PRIVATE_DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    slot: String,
    dev: u64,
    ino: u64,
    proof_dev: u64,
    proof_ino: u64,
}

#[derive(PartialEq)]
struct Protected {
    route: PathBuf,
    slots: BTreeSet<String>,
    held: Option<String>,
}

impl Protected {
    fn contains(&self, slot: &str) -> bool {
        self.slots.contains(slot)
            || slot
                .rsplit_once('-')
                .is_some_and(|(version, _)| self.held.as_deref() == Some(version))
    }
}

fn private(path: &Path) -> io::Result<fs::Metadata> {
    if path.canonicalize()? != path {
        return Err(invalid("unsafe release directory"));
    }
    private_directory(path)?.metadata()
}

fn record<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    archive::metadata::parse(&archive::read_bounded(
        owner_file(path, false)?,
        METADATA_LIMIT,
    )?)
}

fn blocker(root: &Path) -> io::Result<Option<&'static str>> {
    if go_cutover::Binding::open(root)?.is_some() {
        return Ok(Some("go-cutover"));
    }
    if handoff::pending(root)? {
        return Ok(Some("handoff"));
    }
    private(&root.join("inflight"))?;
    if fs::read_dir(root.join("inflight"))?
        .next()
        .transpose()?
        .is_some()
    {
        return Ok(Some("inflight-writers"));
    }
    let carry = root.join(carry::MANIFEST);
    if exists(&carry)? {
        let m: carry::Manifest = record(&carry)?;
        if m.phase != "done" || carry::failed(&m) {
            return Ok(Some("unfinished-carry"));
        }
    }
    Ok(None)
}

fn protected(root: &Path) -> io::Result<Protected> {
    if let Some(blocker) = blocker(root)? {
        return Err(invalid(blocker));
    }
    references(root)
}

fn references(root: &Path) -> io::Result<Protected> {
    private(root)?;
    for path in ["routes", "releases"] {
        private(&root.join(path))?;
    }
    let current = route(root)?;
    let route = fs::read_link(root.join("current"))?;
    private(&root.join(&route))?;
    owner_file(&root.join(&route).join("record.json"), false)?;
    if let Some(held) = &current.held {
        version(held)?;
    }
    let mut slots = BTreeSet::from([current.active]);
    slots.extend(current.previous);
    let stage = root.join("staged.json");
    if exists(&stage)? {
        let stage: Stage = record(&stage)?;
        // Even an old stage may pin a generation through an interrupted switch.
        let id = stage.route.ok_or_else(|| invalid("unbound stage"))?;
        if id.parent() != Some(Path::new("routes"))
            || !id
                .file_name()
                .is_some_and(|n| n.as_encoded_bytes().starts_with(b"route-"))
        {
            return Err(invalid("unrecognized stage route"));
        }
        private(&root.join(&id))?;
        let from: Route = record(&root.join(id).join("record.json"))?;
        if from.active != stage.from {
            return Err(invalid("stage source changed"));
        }
        slots.extend([stage.from, stage.to]);
    }
    for slot in &slots {
        let path = release_path(root, slot)?;
        private(&path)?;
        if card_id(&value(&path.join("compat.json"))?)? != *slot {
            return Err(invalid("protected release identity changed"));
        }
    }
    Ok(Protected {
        route,
        slots,
        held: current.held,
    })
}

fn same_entry(dir: &File, name: &str, held: &File) -> io::Result<()> {
    let disk = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let open = fstat(held)?;
    if (open.st_dev, open.st_ino) != (disk.st_dev, disk.st_ino) {
        return Err(invalid("retired entry replaced"));
    }
    Ok(())
}

// Check the whole tree before mutation, then recheck each entry through its pinned parent.
fn walk(dir: &File, prefix: &str, members: &archive::Files, remove: bool) -> io::Result<usize> {
    let dev = dir.metadata()?.dev();
    let mut count = 0;
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_str().map_err(io::Error::other)?;
        if matches!(name, "." | "..") {
            continue;
        }
        if names.len() > members.len() {
            return Err(invalid("unexpected release entries"));
        }
        names.push(name.to_owned());
    }
    for name in names {
        let path = format!("{prefix}{name}");
        let leaf = members.get(&path);
        let manifest = path == ".members.json";
        let flags = if leaf.is_some() || manifest {
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK
        } else {
            PRIVATE_DIR
        };
        let mut file = File::from(openat(dir, name.as_str(), flags, Mode::empty())?);
        let meta = file.metadata()?;
        if meta.dev() != dev || meta.uid() != runtime::uid() {
            return Err(invalid("foreign retired entry"));
        }
        let how = if leaf.is_some() || manifest {
            let mode = if manifest {
                0o600
            } else {
                archive::file_mode(&path)
            };
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.mode() & 0o7777 != mode
                || meta.len() > archive::MAX_ARCHIVE as u64
            {
                return Err(invalid("unsafe retired file"));
            }
            if let Some(hash) = leaf {
                let mut digest = Sha256::new();
                if io::copy(&mut file, &mut digest)? != meta.len()
                    || format!("{:x}", digest.finalize()) != *hash
                {
                    return Err(invalid("retired contents changed"));
                }
            } else {
                let actual: archive::Files =
                    archive::metadata::parse(&archive::read_bounded(&file, METADATA_LIMIT)?)?;
                if actual != *members {
                    return Err(invalid("retired manifest changed"));
                }
            }
            count += 1;
            AtFlags::empty()
        } else {
            let child = format!("{path}/");
            if meta.mode() & 0o077 != 0
                || !members
                    .range(child.clone()..)
                    .next()
                    .is_some_and(|(key, _)| key.starts_with(&child))
            {
                return Err(invalid("unexpected retired directory"));
            }
            count += walk(&file, &child, members, remove)?;
            AtFlags::REMOVEDIR
        };
        if remove {
            same_entry(dir, &name, &file)?;
            unlinkat(dir, name.as_str(), how)?;
        }
    }
    if remove {
        dir.sync_all()?;
    }
    Ok(count)
}

impl Intent {
    fn verify_proof_identity(&self, root: &Path) -> io::Result<()> {
        let proof = private(&root.join("proofs").join(&self.slot))?;
        if (proof.dev(), proof.ino()) != (self.proof_dev, self.proof_ino) {
            return Err(invalid("retirement proof replaced"));
        }
        Ok(())
    }

    fn inventory(&self, root: &Path) -> io::Result<archive::Files> {
        self.verify_proof_identity(root)?;
        let (card, inventory) = pair::cold_proof_inventory(root, &self.slot)?;
        self.verify_proof_identity(root)?;
        if card_id(&card)? != self.slot
            || card["generation_pins"] != 1
            || inventory.len() >= archive::MAX_MEMBERS
            || inventory.contains_key(".members.json")
        {
            return Err(invalid("release lacks signed pin support"));
        }
        Ok(inventory)
    }

    fn inspect(
        &self,
        root: &Path,
        file: &File,
        name: &str,
        original: bool,
    ) -> io::Result<(File, archive::Files)> {
        let dir = File::from(openat(file, name, PRIVATE_DIR, Mode::empty())?);
        flock(&dir, FlockOperation::NonBlockingLockExclusive)?;
        let meta = dir.metadata()?;
        if meta.dev() != file.metadata()?.dev()
            || (meta.dev(), meta.ino()) != (self.dev, self.ino)
            || meta.mode() & 0o077 != 0
            || meta.uid() != runtime::uid()
        {
            return Err(invalid("retired release identity changed"));
        }
        let inventory = self.inventory(root)?;
        let found = walk(&dir, "", &inventory, false)?;
        if original && found != inventory.len() + 1 {
            return Err(invalid("incomplete generation"));
        }
        Ok((dir, inventory))
    }
}

struct Candidate {
    intent: Intent,
    _pin: File,
    contents: Option<(File, archive::Files)>,
}

fn candidate(root: &Path, keep: &Protected) -> io::Result<Option<Candidate>> {
    let pending = root.join(INTENT);
    if exists(&pending)? {
        let intent: Intent = record(&pending)?;
        release_path(root, &intent.slot)?;
        if keep.contains(&intent.slot) {
            return Err(invalid("retired generation now referenced"));
        }
        let pin = pins::exclusive(root, &intent.slot)?;
        return Ok(Some(Candidate {
            intent,
            _pin: pin,
            contents: None,
        }));
    }
    let releases = private_directory(&root.join("releases"))?;
    for entry in fs::read_dir(root.join("releases"))? {
        let entry = entry?;
        let Some(slot) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if keep.contains(&slot) || release_path(root, &slot).is_err() {
            continue;
        }
        // A legacy installation never acquired this lifetime pin.
        let Ok(pin) = pins::exclusive(root, &slot) else {
            continue;
        };
        let Ok(meta) = private(&entry.path()) else {
            continue;
        };
        let Ok(proof) = private(&root.join("proofs").join(&slot)) else {
            continue;
        };
        let intent = Intent {
            slot,
            dev: meta.dev(),
            ino: meta.ino(),
            proof_dev: proof.dev(),
            proof_ino: proof.ino(),
        };
        let Ok(contents) = intent.inspect(root, &releases, &intent.slot, true) else {
            continue;
        };
        return Ok(Some(Candidate {
            intent,
            _pin: pin,
            contents: Some(contents),
        }));
    }
    Ok(None)
}

fn retire(root: &Path) -> io::Result<()> {
    let _carry = carry::carry_lock(root)?;
    let _admin = secure_lock(&root.join("admin.lock"))?;
    let admission = pins::barrier(root)?;
    let keep = protected(root)?;
    let custody = writer_locks(root)?;
    let Some(Candidate {
        intent,
        _pin,
        contents,
    }) = candidate(root, &keep)?
    else {
        return Ok(());
    };
    let releases = root.join("releases");
    let file = private_directory(&releases)?;
    let slot = intent.slot.as_str();
    let hidden = format!(".retired-{slot}");
    let record = root.join(INTENT);
    let original = exists(&releases.join(slot))?;
    let renamed = exists(&releases.join(&hidden))?;
    if (original && renamed) || (!original && !exists(&record)?) {
        return Err(invalid("ambiguous retired generation"));
    }
    if original || renamed {
        let name = if original { slot } else { hidden.as_str() };
        let (dir, inventory) = match contents {
            Some(checked) => checked,
            None => intent.inspect(root, &file, name, original)?,
        };
        if keep != protected(root)? {
            return Err(invalid("release references changed"));
        }
        intent.verify_proof_identity(root)?;
        same_entry(&file, name, &dir)?;
        if original {
            save(&record, &intent)?;
            renameat_with(&file, slot, &file, hidden.as_str(), RenameFlags::NOREPLACE)?;
            file.sync_all()?;
        }
        // No writer can reach the quarantine. Keep admin custody and the exclusive pin.
        drop(custody);
        drop(admission);
        same_entry(&file, &hidden, &dir)?;
        walk(&dir, "", &inventory, true)?;
        same_entry(&file, &hidden, &dir)?;
        unlinkat(&file, hidden.as_str(), AtFlags::REMOVEDIR)?;
    }
    file.sync_all()?;
    pair::retire(root, slot, intent.proof_dev, intent.proof_ino)?;
    fs::remove_file(record)?;
    File::open(root)?.sync_all()
}

pub(super) fn maintain(root: &Path) {
    if let Err(error) = retire(root) {
        eprintln!("upgrade: release collection deferred ({:?})", error.kind());
    }
}

pub(super) fn status(root: &Path) -> Value {
    use std::time::Instant;
    let end = Instant::now() + Duration::from_millis(250);
    let mut seen = 0;
    let mut protected = 0;
    let mut unproven = 0;
    let mut partial = false;
    let reason = (|| -> io::Result<_> {
        let keep = references(root)?;
        for (index, entry) in fs::read_dir(root.join("releases"))?.enumerate() {
            if index >= 4096 || Instant::now() >= end {
                partial = true;
                break;
            }
            let entry = entry?;
            let name = entry.file_name();
            let Some(slot) = name.to_str().filter(|s| release_path(root, s).is_ok()) else {
                continue;
            };
            private(&entry.path())?;
            seen += 1;
            if keep.contains(slot) {
                protected += 1;
            } else if !exists(&root.join("proofs").join(slot))?
                || !exists(&root.join("pins").join(slot))?
            {
                unproven += 1;
            }
        }
        blocker(root)
    })();
    let (bytes, lower_bound) = crate::doctor::storage::allocated(root, end);
    json!({"installed_generations":seen, "referenced":protected, "missing_evidence":unproven,
           "installation_allocated_bytes":bytes, "partial":partial || lower_bound || reason.is_err(),
           "blocker":reason.unwrap_or(Some("unknown-ownership")), "retirement_pending":exists(&root.join(INTENT)).ok()})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> io::Result<PathBuf> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        dir(&root)?;
        Ok(root)
    }

    #[test]
    fn keep_active_previous_held_and_both_stage_endpoints() -> io::Result<()> {
        let root = fixture()?;
        for name in ["releases", "routes", "inflight"] {
            dir(&root.join(name))?;
        }
        let install = |ver: &str| -> io::Result<String> {
            let source = "a".repeat(40);
            let id = format!("{ver}-{source}");
            let target = release_path(&root, &id)?;
            dir(&target)?;
            durable(&target.join("swarm"), b"fixture", 0o755)?;
            save(
                &target.join("compat.json"),
                &json!({"format":1,"managed_format":1,"upgrade_runtime":2,
                "channel":"rust-native-preview","state_abi":1,"version":ver,"source":source}),
            )?;
            Ok(id)
        };
        let active = install("1.0.3")?;
        let previous = install("1.0.2")?;
        let staged = install("1.0.4")?;
        let held = install("1.0.1")?;
        symlink("current/swarm", root.join("swarm"))?;
        point(
            &root,
            Route {
                active: active.clone(),
                previous: Some(previous.clone()),
                held: Some("1.0.1".into()),
            },
        )?;
        save(
            &root.join("staged.json"),
            &Stage {
                route: Some(fs::read_link(root.join("current"))?),
                from: active.clone(),
                to: staged.clone(),
                downgrade: false,
            },
        )?;
        let keep = protected(&root)?;
        for name in [
            active,
            previous,
            staged,
            held,
            format!("1.0.1-{}", "b".repeat(40)),
        ] {
            assert!(keep.contains(&name));
        }
        assert!(!keep.contains(&format!("1.0.0-{}", "a".repeat(40))));
        durable(&root.join("inflight/broken"), b"unknown", 0o600)?;
        assert!(protected(&root).is_err());
        let report = status(&root);
        assert_eq!(report["blocker"], "inflight-writers");
        assert!(report["installation_allocated_bytes"].is_number());
        assert!(!exists(&root.join("admission.lock"))?);
        fs::remove_file(root.join("inflight/broken"))?;
        save(&root.join(carry::MANIFEST), &json!({"phase":"stopping"}))?;
        assert!(protected(&root).is_err());
        fs::remove_file(root.join(carry::MANIFEST))?;
        save(&root.join("staged.json"), &json!({}))?;
        assert!(protected(&root).is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn pending_retirement_requires_original_proof_and_no_new_pin() -> io::Result<()> {
        let root = fixture()?;
        let slot = format!("1.0.16-{}", "a".repeat(40));
        let path = root.join("proofs").join(&slot);
        dir(&root.join("proofs"))?;
        dir(&path)?;
        let proof = private(&path)?;
        let intent = Intent {
            slot: slot.clone(),
            dev: 1,
            ino: 2,
            proof_dev: proof.dev(),
            proof_ino: proof.ino(),
        };
        save(&root.join(INTENT), &intent)?;
        let mut keep = Protected {
            route: "routes/route-1".into(),
            slots: BTreeSet::new(),
            held: None,
        };
        let held = pins::generation(&root, &slot)?;
        assert!(candidate(&root, &keep).is_err());
        drop(held);
        let pending = candidate(&root, &keep)?.unwrap();
        pending.intent.verify_proof_identity(&root)?;
        fs::rename(&path, root.join("old-proof"))?;
        dir(&path)?;
        assert!(pending.intent.verify_proof_identity(&root).is_err());
        drop(pending);
        keep.slots.insert(slot);
        assert!(candidate(&root, &keep).is_err());
        fs::remove_dir_all(root)
    }

    #[test]
    fn resume_partial_quarantine_without_following_replacements() -> io::Result<()> {
        let root = fixture()?;
        let slot = root.join("quarantine");
        dir(&slot)?;
        dir(&slot.join("media"))?;
        let original = root.join("outside");
        durable(&original, b"fixture", 0o644)?;
        let leaf = slot.join("media/example");
        let contents = BTreeMap::from([
            ("media/example".into(), archive::sha(b"fixture")),
            ("swarm".into(), archive::sha(b"binary")),
        ]);
        let handle = File::open(&slot)?;
        symlink(&original, &leaf)?;
        assert!(walk(&handle, "", &contents, false).is_err());
        fs::remove_file(&leaf)?;
        fs::hard_link(&original, &leaf)?;
        assert!(walk(&handle, "", &contents, false).is_err());
        fs::remove_file(&leaf)?;
        durable(&leaf, b"changed", 0o644)?;
        assert!(walk(&handle, "", &contents, false).is_err());
        fs::write(&leaf, b"fixture")?;
        durable(&slot.join("swarm"), b"binary", 0o755)?;
        let manifest = slot.join(".members.json");
        durable(&manifest, b"{}", 0o600)?;
        assert!(walk(&handle, "", &contents, false).is_err());
        fs::write(
            &manifest,
            format!("{}\n", serde_json::to_string(&contents)?),
        )?;
        assert_eq!(walk(&handle, "", &contents, false)?, contents.len() + 1);
        fs::remove_file(slot.join("swarm"))?;
        fs::remove_file(manifest)?;
        dir(&slot.join("extra"))?;
        assert!(walk(&handle, "", &contents, false).is_err());
        fs::remove_dir(slot.join("extra"))?;
        assert_eq!(walk(&handle, "", &contents, false)?, 1);
        assert_eq!(walk(&handle, "", &contents, true)?, 1);
        assert_eq!(walk(&handle, "", &contents, true)?, 0);
        assert_eq!(fs::read(&original)?, b"fixture");
        fs::rename(&slot, root.join("moved"))?;
        dir(&slot)?;
        assert!(same_entry(&File::open(&root)?, "quarantine", &handle).is_err());
        fs::remove_dir_all(root)
    }
}
