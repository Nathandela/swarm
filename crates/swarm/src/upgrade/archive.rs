//! Read the signed GNU tar format emitted by the release builder.
pub(super) mod metadata;
use super::{invalid, signers};
use crate::supervisor::runtime;
use flate2::bufread::GzDecoder;
use rustix::fs::{AtFlags, Mode, OFlags, mkdirat, openat, unlinkat};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Seek, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
};

pub(super) type Files = BTreeMap<String, String>;
pub(super) type Documents = BTreeMap<String, Vec<u8>>;
pub(super) const METADATA_LIMIT: usize = 8 << 20;
pub(super) const MAX_ARCHIVE: usize = 512 * 1024 * 1024;
const MAX_CONTENT: usize = 700 * 1024 * 1024;
pub(super) const MAX_MEMBERS: usize = 16_384;

pub(super) fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn read_bounded(reader: impl Read, cap: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take((cap + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(invalid("release input exceeds its size limit"));
    }
    Ok(bytes)
}

pub(super) fn checksums(
    pem: &str,
    bytes: &[u8],
    signature: &str,
    accepted_at: Option<u64>,
    authorization: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<(Files, Option<u64>)> {
    let delegated_at =
        signers::verify_checksums(pem, bytes, signature, accepted_at, authorization)?;
    let mut result = BTreeMap::new();
    for line in std::str::from_utf8(bytes)
        .map_err(io::Error::other)?
        .lines()
    {
        let (hash, name) = line
            .split_once("  ")
            .ok_or_else(|| invalid("invalid checksum line"))?;
        if !hex(hash, 64)
            || name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            || result.insert(name.into(), hash.into()).is_some()
        {
            return Err(invalid("invalid or duplicate checksum entry"));
        }
    }
    Ok((result, delegated_at))
}

pub(super) fn hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

pub(super) fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['\\', '\0'])
        && name.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

pub(super) fn file_mode(name: &str) -> u32 {
    if name == "swarm"
        || name.starts_with("media/")
            && name.split('/').count() == 3
            && (name.ends_with("/node") || name.ends_with("/swarm-discord-voice"))
    {
        0o755
    } else {
        0o644
    }
}

fn octal(field: &[u8]) -> io::Result<usize> {
    let text = std::str::from_utf8(field).map_err(io::Error::other)?;
    usize::from_str_radix(text.trim_matches(['\0', ' ']), 8).map_err(io::Error::other)
}

const CREATE: OFlags = OFlags::CREATE
    .union(OFlags::EXCL)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

pub(super) fn spool(stage: &File, reader: &mut dyn Read) -> io::Result<File> {
    let name = runtime::random_id()?;
    let mut file = File::from(openat(
        stage,
        name.as_str(),
        CREATE | OFlags::RDWR,
        Mode::from_raw_mode(0o600),
    )?);
    unlinkat(stage, name.as_str(), AtFlags::empty())?;
    if file.metadata()?.nlink() != 0
        || io::copy(&mut reader.take(MAX_ARCHIVE as u64 + 1), &mut file)? > MAX_ARCHIVE as u64
    {
        return Err(invalid(
            "invalid release spool or archive exceeds size limit",
        ));
    }
    file.rewind()?;
    Ok(file)
}

fn member(stage: &File, name: &str) -> io::Result<File> {
    if !safe_name(name) {
        return Err(invalid("unsafe release member"));
    }
    let mut parent = stage.try_clone()?;
    let mut parts = name.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return Ok(openat(
                &parent,
                part,
                CREATE | OFlags::WRONLY,
                Mode::from_raw_mode(0o600),
            )?
            .into());
        }
        match mkdirat(&parent, part, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        parent = openat(
            &parent,
            part,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?
        .into();
        let meta = parent.metadata()?;
        if meta.uid() != runtime::uid() || meta.mode() & 0o077 != 0 {
            return Err(invalid("release directory is not private"));
        }
    }
    Err(invalid("empty release path"))
}

// A retained archive may change across reads. Authenticate before parsing and again over the bytes consumed.
struct Checked<R>(R, Sha256);
impl<R: Read> Read for Checked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        self.1.update(&buf[..n]);
        Ok(n)
    }
}

pub(super) fn unpack(
    mut source: impl Read + Seek,
    expected: &str,
    stage: Option<&File>,
) -> io::Result<(Files, Documents)> {
    let mut digest = Sha256::new();
    if io::copy(
        &mut source.by_ref().take(MAX_ARCHIVE as u64 + 1),
        &mut digest,
    )? > MAX_ARCHIVE as u64
        || format!("{:x}", digest.finalize()) != expected
    {
        return Err(invalid("release archive checksum differs"));
    }
    source.rewind()?;
    let input = Checked(source.take(MAX_ARCHIVE as u64 + 1), Sha256::new());
    let mut reader = GzDecoder::new(BufReader::new(input));
    let mut files = Files::new();
    let mut documents = Documents::new();
    let mut total = 0usize;
    let mut names = 0usize;
    let mut long_name = None;
    let mut header = [0u8; 512];
    let mut padding = [0u8; 512];
    let mut buf = [0u8; 32 * 1024];
    loop {
        reader.read_exact(&mut header)?;
        if header.iter().all(|&b| b == 0) {
            if long_name.is_some() {
                return Err(invalid("dangling archive path record"));
            }
            reader.read_exact(&mut header)?;
            if header.iter().any(|&b| b != 0)
                || read_bounded(&mut reader, 10 * 1024)?
                    .iter()
                    .any(|&b| b != 0)
            {
                return Err(invalid("invalid end of release archive"));
            }
            break;
        }
        let checksum = header
            .iter()
            .enumerate()
            .map(|(i, &b)| usize::from(if (148..156).contains(&i) { b' ' } else { b }))
            .sum::<usize>();
        if checksum != octal(&header[148..156])? || &header[257..265] != b"ustar  \0" {
            return Err(invalid("invalid GNU tar header"));
        }
        let size = octal(&header[124..136])?;
        let kind = header[156];
        total = total
            .checked_add(size)
            .filter(|&sum| sum <= MAX_CONTENT)
            .ok_or_else(|| invalid("release members exceed their size limit"))?;
        if files.len() >= MAX_MEMBERS
            || size > MAX_ARCHIVE
            || !matches!(kind, b'0' | b'L')
            || kind == b'L' && (long_name.is_some() || size > 4096)
        {
            return Err(invalid("unsupported archive member"));
        }
        if kind == b'L' {
            let raw = &mut buf[..size];
            reader.read_exact(raw)?;
            let raw = raw
                .strip_suffix(&[0])
                .ok_or_else(|| invalid("unterminated GNU tar path"))?;
            long_name = Some(
                std::str::from_utf8(raw)
                    .map_err(io::Error::other)?
                    .to_owned(),
            );
        } else {
            let name = match long_name.take() {
                Some(name) => name,
                None => std::str::from_utf8(header[..100].split(|&b| b == 0).next().unwrap())
                    .map_err(io::Error::other)?
                    .to_owned(),
            };
            names += name.len();
            let keep = matches!(
                name.as_str(),
                "files.json" | "compat.json" | "media-pins.json" | "notices/cargo.json"
            );
            if !safe_name(&name)
                || name.split('/').count() > 33
                || names > METADATA_LIMIT
                || octal(&header[100..108])? != file_mode(&name) as usize
                || files.contains_key(&name)
                || keep && size > METADATA_LIMIT
            {
                return Err(invalid("invalid or duplicate archive member"));
            }
            let mut file = stage
                .filter(|_| name != "files.json")
                .map(|dir| member(dir, &name))
                .transpose()?;
            let mut data = keep.then(|| Vec::with_capacity(size));
            let mut hash = Sha256::new();
            let mut remaining = size;
            while remaining > 0 {
                let n = remaining.min(buf.len());
                reader.read_exact(&mut buf[..n])?;
                hash.update(&buf[..n]);
                if let Some(file) = &mut file {
                    file.write_all(&buf[..n])?;
                }
                if let Some(data) = &mut data {
                    data.extend_from_slice(&buf[..n]);
                }
                remaining -= n;
            }
            if let Some(file) = file {
                file.set_permissions(fs::Permissions::from_mode(file_mode(&name)))?;
                file.sync_all()?;
            }
            if let Some(data) = data {
                documents.insert(name.clone(), data);
            }
            files.insert(name, format!("{:x}", hash.finalize()));
        }
        let pad = &mut padding[..(512 - size % 512) % 512];
        reader.read_exact(pad)?;
        if pad.iter().any(|&byte| byte != 0) {
            return Err(invalid("invalid tar padding"));
        }
    }
    let mut source = reader.into_inner();
    if !source.fill_buf()?.is_empty()
        || format!("{:x}", source.into_inner().1.finalize()) != expected
    {
        return Err(invalid("trailing or changed release archive data"));
    }
    files.remove("files.json");
    let manifest: Files = metadata::parse(
        &documents
            .remove("files.json")
            .ok_or_else(|| invalid("archive manifest is missing"))?,
    )?;
    if manifest != files
        || files.keys().any(|name| {
            name.match_indices('/')
                .any(|(i, _)| files.contains_key(&name[..i]))
        })
    {
        return Err(invalid(
            "archive member digest differs or conflicts with directory",
        ));
    }
    Ok((files, documents))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn inspect(bytes: &[u8], digest: &str) -> io::Result<Files> {
        unpack(io::Cursor::new(bytes), digest, None).map(|(files, _)| files)
    }

    pub(in crate::upgrade) fn test_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut zip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        for (name, payload) in entries {
            let mut hdr = [0; 512];
            hdr[..name.len()].copy_from_slice(name.as_bytes());
            hdr[100..108].copy_from_slice(format!("{:07o}\0", file_mode(name)).as_bytes());
            hdr[124..136].copy_from_slice(format!("{:011o}\0", payload.len()).as_bytes());
            hdr[148..156].fill(b' ');
            hdr[156] = b'0';
            hdr[257..265].copy_from_slice(b"ustar  \0");
            let sum: usize = hdr.iter().map(|&b| usize::from(b)).sum();
            hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            zip.write_all(&hdr).unwrap();
            zip.write_all(payload).unwrap();
            zip.write_all(&vec![0; (512 - payload.len() % 512) % 512])
                .unwrap();
        }
        zip.write_all(&[0; 1024]).unwrap();
        zip.finish().unwrap()
    }

    #[test]
    fn archive_rejects_tampering_and_unsafe_members() {
        let manifest = serde_json::to_vec(&serde_json::json!({"swarm": sha(b"app")})).unwrap();
        let good = test_tar(&[("swarm", b"app"), ("files.json", &manifest)]);
        assert_eq!(inspect(&good, &sha(&good)).unwrap()["swarm"], sha(b"app"));
        let digest = sha(&good);
        let mut extra = good;
        extra.push(0);
        assert!(inspect(&extra, &digest).is_err());
        assert!(inspect(&extra, &sha(&extra)).is_err());
        for file in [
            "../swarm",
            "/swarm",
            "media//swarm",
            "media/../swarm",
            "media\\swarm",
        ] {
            let bad = test_tar(&[(file, b"app"), ("files.json", &manifest)]);
            assert!(inspect(&bad, &sha(&bad)).is_err(), "{file}");
        }
        let bad = test_tar(&[("swarm", b"changed"), ("files.json", &manifest)]);
        assert!(inspect(&bad, &sha(&bad)).is_err());
    }

    #[test]
    fn extraction_uses_an_unlinked_spool_and_refuses_replacement() -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, symlink};
        let root = crate::test_temp::root().join(runtime::random_id()?);
        fs::DirBuilder::new().mode(0o700).create(&root)?;
        let dir = File::open(&root)?;
        let payload = vec![42; 131_073];
        let manifest = serde_json::to_vec(&serde_json::json!({"media/test/node": sha(&payload)}))?;
        let tar = test_tar(&[("media/test/node", &payload), ("files.json", &manifest)]);
        let mut spooled = spool(&dir, &mut tar.as_slice())?;
        assert_eq!(spooled.metadata()?.nlink(), 0);
        assert!(unpack(&mut spooled, &sha(b"changed"), Some(&dir)).is_err());
        assert_eq!(fs::read_dir(&root)?.count(), 0);
        spooled.rewind()?;
        let (files, documents) = unpack(&mut spooled, &sha(&tar), Some(&dir))?;
        assert_eq!(files["media/test/node"], sha(&payload));
        assert!(documents.is_empty());
        assert_eq!(fs::read(root.join("media/test/node"))?, payload);
        assert!(!root.join("files.json").try_exists()?);
        assert!(member(&dir, "media/test/node").is_err());
        symlink("media", root.join("link"))?;
        assert!(member(&dir, "link/ignored").is_err());
        assert!(!root.join("media/ignored").try_exists()?);
        fs::remove_dir_all(root)
    }

    #[test]
    fn reject_duplicate_or_truncated_members() {
        let digest = sha(b"app");
        let manifest = format!(r#"{{"swarm":"{digest}","swarm":"{digest}"}}"#);
        let duplicate_key = test_tar(&[("swarm", b"app"), ("files.json", manifest.as_bytes())]);
        let entries = [
            ("swarm", b"app".as_slice()),
            ("swarm", b"app"),
            ("files.json", manifest.as_bytes()),
        ];
        let duplicate_file = test_tar(&entries);
        for bytes in [
            &duplicate_key[..],
            &duplicate_file[..],
            &duplicate_key[..duplicate_key.len() - 1],
        ] {
            assert!(inspect(bytes, &sha(bytes)).is_err());
        }
    }

    #[test]
    #[ignore = "requires disposable signed release paths"]
    fn verify_real_release() {
        let dist = std::path::PathBuf::from(std::env::var_os("SWARM_VERIFY_DIST").unwrap());
        let key = std::fs::read_to_string(std::env::var_os("SWARM_VERIFY_KEY").unwrap()).unwrap();
        let (sums, _) = checksums(
            &key,
            &std::fs::read(dist.join("checksums.txt")).unwrap(),
            &std::fs::read_to_string(dist.join("checksums.txt.sig")).unwrap(),
            None,
            || {
                read_bounded(
                    std::fs::File::open(dist.join(signers::FILE))?,
                    signers::LIMIT,
                )
            },
        )
        .unwrap();
        for (name, sum) in sums.iter().filter(|(name, _)| name.ends_with(".tar.gz")) {
            let (files, _) = unpack(File::open(dist.join(name)).unwrap(), sum, None).unwrap();
            assert!(files.contains_key("swarm") && files.contains_key("compat.json"));
            assert!(unpack(File::open(dist.join(name)).unwrap(), &"a".repeat(64), None).is_err());
            eprintln!("verified {name} and {} members", files.len());
        }
    }
}
