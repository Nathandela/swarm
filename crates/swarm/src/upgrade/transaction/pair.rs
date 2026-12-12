//! Reauthenticate each exact generation before allowing shared writer custody.
use super::*;
use crate::release::LIVE_ADOPTION;
use rustix::fs::{AtFlags, unlinkat};
use std::ffi::CString;

pub(super) fn validate_card(card: &Value) -> io::Result<()> {
    if card.get("generation_pins").is_some() && card["generation_pins"] != 1 {
        return Err(invalid("unsupported generation pin capability"));
    }
    if card.get("live_adoption").is_none() && card.get("forward_sources").is_none() {
        return Ok(());
    }
    if card["generation_pins"] != 1
        || card["live_adoption"] != LIVE_ADOPTION
        || ["protocol", "shimwire", "media_protocol", "state_abi"]
            .iter()
            .any(|field| card[*field].as_u64().is_none_or(|v| v == 0))
    {
        return Err(invalid("unsupported live adoption capability"));
    }
    let mut seen = BTreeSet::new();
    let sources = card["forward_sources"]
        .as_array()
        .ok_or_else(|| invalid("missing forward source list"))?;
    for source in sources {
        if source == &card["source"]
            || !source
                .as_str()
                .is_some_and(|s| archive::hex(s, 40) && seen.insert(s))
        {
            return Err(invalid("invalid forward source list"));
        }
    }
    Ok(())
}

fn approved(old: &Value, new: &Value) -> io::Result<bool> {
    validate_card(old)?;
    validate_card(new)?;
    if old["live_adoption"] != LIVE_ADOPTION || new["live_adoption"] != LIVE_ADOPTION {
        return Ok(false);
    }
    compatible(old, new)?;
    Ok(
        version(required(new, "version")?)? > version(required(old, "version")?)?
            && new["forward_sources"]
                .as_array()
                .is_some_and(|sources| sources.contains(&old["source"])),
    )
}

pub(super) fn verify(root: &Path, from: &str, to: &str) -> io::Result<bool> {
    for name in [from, to] {
        release_path(root, name)?;
        if !exists(&root.join("proofs").join(name))? {
            return Ok(false);
        }
    }
    let old = installed(root, from, proof_inventory(root, from)?)?;
    let new = installed(root, to, proof_inventory(root, to)?)?;
    probe_pair(root, old, new)
}

// Only after route and journal prove a previously admitted switch.
pub(super) fn verify_committed(root: &Path, from: &str, to: &str) -> io::Result<bool> {
    probe_pair(
        root,
        verify_installation(root, from)?,
        verify_installation(root, to)?,
    )
}

fn probe_pair(root: &Path, old: Value, new: Value) -> io::Result<bool> {
    if !approved(&old, &new)? {
        return Ok(false);
    }
    for card in [old, new] {
        release_executable(&release_path(root, &card_id(&card)?)?, &card, false)?;
    }
    Ok(true)
}

pub(super) fn verify_installation(root: &Path, name: &str) -> io::Result<Value> {
    installed(root, name, cold_proof_inventory(root, name)?)
}

fn installed(root: &Path, name: &str, evidence: (Value, archive::Files)) -> io::Result<Value> {
    private_directory(&root.join("releases"))?;
    if slot_inventory(&release_path(root, name)?)? != evidence {
        return Err(invalid("installed generation differs from signed evidence"));
    }
    Ok(evidence.0)
}

pub(super) fn proof_inventory(root: &Path, name: &str) -> io::Result<(Value, archive::Files)> {
    inventory(root, name, false)
}

pub(super) fn cold_proof_inventory(root: &Path, name: &str) -> io::Result<(Value, archive::Files)> {
    inventory(root, name, true)
}

fn inventory(root: &Path, name: &str, accepted: bool) -> io::Result<(Value, archive::Files)> {
    release_path(root, name)?;
    let parent = root.join("proofs");
    let dir = parent.join(name);
    let proofs = private_directory(&parent)?;
    let held = private_directory(&dir)?;
    let feed = Feed::Local(dir.clone());
    let key = archive::read_bounded(owner_file(&root.join("public.pem"), false)?, 4096)?;
    let bytes = feed.get("checksums.txt", 32 * 1024)?;
    let receipt = dir.join("accepted-at");
    let asset = if accepted && exists(&receipt)? {
        let raw = archive::read_bounded(owner_file(&receipt, false)?, 20)?;
        let when = std::str::from_utf8(&raw)
            .map_err(io::Error::other)?
            .parse::<u64>()
            .map_err(io::Error::other)?;
        SignedAsset::verify_retained(&feed, &bytes, &key, Some(when))?
    } else {
        SignedAsset::verify(&feed, &bytes, &key)?
    };
    let (files, card) = asset.manifest(&feed)?;
    if card_id(&card)? != name || !same_dir(&proofs, &parent) || !same_dir(&held, &dir) {
        return Err(invalid("release evidence identity changed"));
    }
    Ok((card, files))
}

// Keep exactly the authenticated bytes. A second download could mix feed generations.
pub(super) fn retain(
    root: &Path,
    asset: &SignedAsset,
    spool: &File,
    card: &Value,
    admin: &archive::Documents,
    manifest: &archive::Files,
) -> io::Result<()> {
    if card["generation_pins"] != 1 {
        return Ok(());
    }
    let name = card_id(card)?;
    release_path(root, &name)?;
    // A superseded stage may never have started a writer to create its pin.
    let _pin = crate::upgrade::pins::generation(root, &name)?;
    let parent = root.join("proofs");
    if !exists(&parent)? {
        dir(&parent)?;
        File::open(root)?.sync_all()?;
    }
    let proofs = private_directory(&parent)?;
    if exists(&parent.join(&name))? {
        // A crash can leave the signed proof published just before its release slot.
        let (previous, files) = cold_proof_inventory(root, &name)?;
        if &previous != card || &files != manifest {
            return Err(invalid("signed evidence differs from staged generation"));
        }
        return Ok(());
    }
    let staging = format!(".proof-{}", runtime::random_id()?);
    let path = parent.join(&staging);
    dir(&path)?;
    let held = private_directory(&path)?;
    let result = (|| {
        for (file, bytes) in asset.metadata.iter().chain(admin) {
            durable(&path.join(file), bytes, 0o600)?;
        }
        let mut archive = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path.join(&asset.name))?;
        if io::copy(
            &mut spool.take(archive::MAX_ARCHIVE as u64 + 1),
            &mut archive,
        )? != spool.metadata()?.len()
        {
            return Err(invalid("retained release archive changed"));
        }
        archive.sync_all()?;
        held.sync_all()?;
        if !same_dir(&proofs, &parent) || !same_dir(&held, &path) {
            return Err(invalid("release proof directory changed"));
        }
        first_install::publish(&proofs, &CString::new(staging)?, &CString::new(name)?)?;
        proofs.sync_all()
    })();
    if result.is_err() && same_dir(&proofs, &parent) && same_dir(&held, &path) {
        let _ = fs::remove_dir_all(path);
    }
    result
}

// Called under the retirement intent only after the last slot file was removed.
pub(super) fn retire(root: &Path, name: &str, proof_dev: u64, proof_ino: u64) -> io::Result<()> {
    if exists(&release_path(root, name)?)? {
        return Err(invalid("release still installed"));
    }
    let parent = root.join("proofs");
    let proofs = private_directory(&parent)?;
    let quarantine = format!(".retired-{name}");
    let destination = parent.join(&quarantine);
    let original = parent.join(name);
    let live = exists(&original)?;
    if !live && !exists(&destination)? {
        return proofs.sync_all();
    }
    let held = private_directory(if live { &original } else { &destination })?;
    let meta = held.metadata()?;
    if (meta.dev(), meta.ino()) != (proof_dev, proof_ino) || meta.dev() != proofs.metadata()?.dev()
    {
        return Err(invalid("retired release proof identity changed"));
    }
    if live {
        cold_proof_inventory(root, name)?;
        if !same_dir(&proofs, &parent) || !same_dir(&held, &original) || exists(&destination)? {
            return Err(invalid("ambiguous proof retirement"));
        }
        first_install::publish(
            &proofs,
            &CString::new(name)?,
            &CString::new(quarantine.as_str())?,
        )?;
        proofs.sync_all()?;
    }
    if !same_dir(&held, &destination) {
        return Err(invalid("retired release proof directory replaced"));
    }
    let (version, _) = name.rsplit_once('-').unwrap();
    let mut entries = Vec::new();
    for item in fs::read_dir(&destination)? {
        let item = item?;
        let file = item
            .file_name()
            .into_string()
            .map_err(|_| invalid("invalid proof name"))?;
        if ![
            "checksums.txt",
            "checksums.txt.sig",
            "accepted-at",
            CHANNEL_MANIFEST,
            signers::FILE,
        ]
        .contains(&file.as_str())
            && !ADMIN.contains(&file.as_str())
            && !GROUPS
                .iter()
                .any(|group| file == format!("swarm-rust_{version}_{group}.tar.gz"))
        {
            return Err(invalid("unrecognized release proof"));
        }
        entries.push((file, owner_file(&item.path(), false)?));
    }
    for (file, handle) in entries {
        if !same_dir(&held, &destination) || !same_dir(&handle, &destination.join(&file)) {
            return Err(invalid("retired release proof replaced"));
        }
        unlinkat(&held, file.as_str(), AtFlags::empty())?;
    }
    held.sync_all()?;
    if !same_dir(&held, &destination) {
        return Err(invalid("retired release proof directory replaced"));
    }
    unlinkat(&proofs, quarantine.as_str(), AtFlags::REMOVEDIR)?;
    proofs.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn card(version: &str, source: &str) -> Value {
        let mut card = crate::release::info();
        card["version"] = version.into();
        card["source"] = source.repeat(40).into();
        card
    }

    #[test]
    fn approved_pair_is_exact_and_strictly_forward() -> io::Result<()> {
        let old = card("1.0.16", "a");
        let mut new = card("1.0.17", "b");
        assert!(!approved(&old, &new)?);
        new["forward_sources"] = json!([old["source"]]);
        assert!(approved(&old, &new)?);
        assert!(!approved(&card("1.0.16", "c"), &new)?);
        assert!(!approved(&card("1.0.18", "a"), &new)?);
        let mut legacy = old.clone();
        for field in ["generation_pins", "live_adoption", "forward_sources"] {
            legacy.as_object_mut().unwrap().remove(field);
        }
        assert!(!approved(&legacy, &new)?);
        for (field, value) in [
            ("forward_sources", json!(["bad"])),
            ("forward_sources", json!([new["source"]])),
            ("forward_sources", json!([old["source"], old["source"]])),
            ("generation_pins", json!(true)),
            ("live_adoption", json!(2)),
            ("shimwire", json!(0)),
            ("protocol", json!(9999)),
        ] {
            let mut changed = new.clone();
            changed[field] = value;
            assert!(approved(&old, &changed).is_err(), "{field}");
        }
        Ok(())
    }

    #[test]
    fn interrupted_publish_reuses_only_a_matching_signed_proof() -> io::Result<()> {
        let root = crate::test_temp::root().join(runtime::random_id()?);
        dir(&root)?;
        let signing = Ed25519KeyPair::from_seed_unchecked(&[0x42; 32]).unwrap();
        let der = [
            b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00".as_slice(),
            signing.public_key().as_ref(),
        ]
        .concat();
        let key = format!(
            "-----BEGIN PUBLIC KEY-----\n{}\n-----END PUBLIC KEY-----",
            STANDARD.encode(der)
        );
        durable(&root.join("public.pem"), key.as_bytes(), 0o600)?;
        let mut files = archive::Documents::new();
        let mut pins = json!({});
        for (platform, native) in [
            ("darwin-aarch64", "darwin-arm64"),
            ("darwin-x86_64", "darwin-x64"),
            ("linux-aarch64", "linux-arm64-gnu"),
            ("linux-x86_64", "linux-x64-gnu"),
        ] {
            pins[platform] = json!({});
            if !(cfg!(target_os = "macos") && platform.starts_with("darwin-")
                || cfg!(target_os = "linux")
                    && platform.strip_prefix("linux-") == Some(std::env::consts::ARCH))
            {
                continue;
            }
            for member in [
                "node",
                "NODE-LICENSE",
                "swarm-discord-voice",
                "media.mjs",
                "package.json",
                "package-lock.json",
                &format!("node_modules/@snazzah/davey-{native}/package.json"),
            ] {
                files.insert(format!("media/{platform}/{member}"), vec![]);
                pins[platform][member] = archive::sha(&[]).into();
            }
        }
        for member in [
            "swarm",
            "LICENSE",
            "notices/toolchain/COPYRIGHT-library.html",
            "notices/davey/LICENSE",
            "notices/davey/Cargo.lock",
            "notices/davey/source.json",
        ] {
            files.insert(member.into(), vec![]);
        }
        let mut card = card("1.0.16", "a");
        let slot = card_id(&card)?;
        let media = serde_json::to_vec(&pins)?;
        card["media_pins_sha256"] = archive::sha(&media).into();
        files.insert("media-pins.json".into(), media);
        files.insert("compat.json".into(), serde_json::to_vec(&card)?);
        files.insert("notices/cargo.json".into(), b"{}".to_vec());
        let mut inventory: archive::Files = files
            .iter()
            .map(|(k, v)| (k.clone(), archive::sha(v)))
            .collect();
        files.insert("files.json".into(), serde_json::to_vec(&inventory)?);
        let tar = archive::tests::test_tar(
            &files
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_slice()))
                .collect::<Vec<_>>(),
        );
        durable(&root.join("archive"), &tar, 0o600)?;
        let mut checksums = String::new();
        for group in GROUPS {
            checksums += &format!("{}  swarm-rust_1.0.16_{group}.tar.gz\n", archive::sha(&tar));
        }
        for name in ADMIN.into_iter().chain([CHANNEL_MANIFEST]) {
            let data = if name == CHANNEL_MANIFEST {
                serde_json::to_vec(&card)?
            } else {
                vec![]
            };
            checksums += &format!("{}  {name}\n", archive::sha(&data));
            durable(&root.join(name), &data, 0o600)?;
        }
        durable(
            &root.join("checksums.txt.sig"),
            STANDARD
                .encode(signing.sign(checksums.as_bytes()))
                .as_bytes(),
            0o600,
        )?;
        let feed = Feed::Local(root.clone());
        let asset = SignedAsset::verify(&feed, checksums.as_bytes(), key.as_bytes())?;
        dir(&root.join("releases"))?;
        fs::copy(root.join("archive"), root.join(&asset.name))?;
        assert!(write_slot(&root, &asset, &feed, None, true).is_err());
        assert!(fs::read_dir(root.join("releases"))?.next().is_none());
        assert!(!root.join("proofs").join(&slot).exists());
        let admin = asset.installer(&feed)?;
        for name in ADMIN {
            inventory.insert(name.into(), asset.sums[name].clone());
        }
        let save = |manifest: &archive::Files| {
            retain(
                &root,
                &asset,
                &File::open(root.join("archive"))?,
                &card,
                &admin,
                manifest,
            )
        };
        save(&inventory)?;
        assert!(!root.join("releases").join(&slot).exists());
        save(&inventory)?;
        inventory.remove("swarm");
        assert!(save(&inventory).is_err());
        let original = private_directory(&root.join("proofs").join(&slot))?;
        let identity = original.metadata()?;
        let retire = || retire(&root, &slot, identity.dev(), identity.ino());
        retire()?;
        retire()?;
        let substitute = root.join("proofs").join(format!(".retired-{slot}"));
        dir(&substitute)?;
        let extra = substitute.join("checksums.txt");
        durable(&extra, b"foreign", 0o600)?;
        assert!(retire().is_err());
        assert_eq!(fs::read(extra)?, b"foreign");
        fs::remove_dir_all(root)
    }
}
