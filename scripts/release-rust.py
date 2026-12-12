#!/usr/bin/env python3
"""Local-only Swarm preview release workflow. Build with Python 3.11+, verify with 3.10+."""
import argparse
import base64
from datetime import datetime, timezone
import gzip
import hashlib
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import tarfile
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
TOOLCHAIN = "stable"
RUSTC = "rustc 1.99.1 (58cf8f9c3 2026-10-13)"
NODE_VERSION = "24.17.0"
DAVE_SOURCE = "72d1c6d081f4993d618806990f1d3a1f6f53ed67"
DAVE_SHA256 = "f5722792638152c75125245acbc7952a33e1330c0bd813ca344788da330d5c91"
DAVE_NOTICE_NAMES = {"notices/davey/LICENSE", "notices/davey/Cargo.lock", "notices/davey/source.json"}
NODE_ARCHIVES = {
    "darwin-aarch64": ("darwin-arm64", "cf7e9152d7bd86c140f6eccf3577abfbaf8960be1ca49d9d900e8484984dcb9a"),
    "darwin-x86_64": ("darwin-x64", "fe50e386f6a5e0b29ce44b989e543da9fb9a80aed0b91a2f0cb19c55106921fc"),
    "linux-aarch64": ("linux-arm64", "67324b9e515e7d13da72571a5dd522bb23145a820f7dde15497897e466759ab3"),
    "linux-x86_64": ("linux-x64", "ab343a1b747c7cbf3630dfd7dbf818c5423fab2eb4f5ad1afc896f6bd121a917"),
}
GROUPS = {
    "darwin_all": ("darwin-aarch64", "darwin-x86_64"),
    "linux_arm64": ("linux-aarch64",),
    "linux_amd64": ("linux-x86_64",),
}
TARGETS = {
    "darwin-aarch64": "aarch64-apple-darwin",
    "darwin-x86_64": "x86_64-apple-darwin",
    "linux-aarch64": "aarch64-unknown-linux-musl",
    "linux-x86_64": "x86_64-unknown-linux-musl",
}
MEDIA = ("swarm-discord-voice", "media.mjs", "package.json", "package-lock.json")
VERSION = r"\d+\.\d+\.\d+(?:-[a-z0-9.]+)?"
ASSET = re.compile(rf"swarm-rust_({VERSION})_({'|'.join(GROUPS)})\.tar\.gz")
MAX_ARCHIVE = 512 * 1024 * 1024
MAX_CONTENT = 700 * 1024 * 1024
MAX_METADATA = 8 * 1024 * 1024
NATIVE_CHANNEL = "rust-native-preview.json"
RELEASE_SIGNERS = "release-signers.json"
SIGNERS_CONTEXT = b"swarm-release-signers-v1\n"
MAX_AUTHORIZATION = 8192
MAX_SIGNERS = 8
ED25519_SPKI = bytes.fromhex("302a300506032b6570032100")


def require(ok, msg):
    if not ok:
        raise ValueError(msg)


def run(*cmd, **kwargs):
    return subprocess.run(cmd, check=True, **kwargs)


def output(*cmd):
    return run(*cmd, cwd=ROOT, stdout=subprocess.PIPE, text=True).stdout.strip()


def json_bytes(obj):
    return (json.dumps(obj, sort_keys=True, separators=(",", ":")) + "\n").encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def file_hash(path):
    hash = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            hash.update(chunk)
    return hash.hexdigest()


def host_platform():
    host = os.uname()
    arch = "aarch64" if host.machine == "arm64" else host.machine
    return f"{host.sysname.lower()}-{arch}"


def node_components(node_archives, platform, includes_npm=False):
    suffix, expected = NODE_ARCHIVES[platform]
    name = f"node-v{NODE_VERSION}-{suffix}"
    archive = node_archives / f"{name}.tar.xz"
    require(file_hash(archive) == expected, f"wrong upstream Node digest for {name}")
    with tarfile.open(archive, "r:xz") as node:
        files = {}
        for entry in node:
            relative = entry.name.removeprefix(name + "/")
            if relative in {"bin/node", "LICENSE"} or (
                includes_npm and relative.startswith("lib/node_modules/npm/") and entry.isfile()
            ):
                require(entry.isfile(), f"unexpected Node member: {relative}")
                files[relative] = node.extractfile(entry).read()
    require({"bin/node", "LICENSE"} <= files.keys(), f"incomplete Node archive {name}")
    return files


def stage_media(scratch, node_archives):
    host_node = scratch / "npm-tool"
    for relative, data in node_components(node_archives, host_platform(), True).items():
        path = host_node / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
    node = host_node / "bin/node"
    node.chmod(0o755)
    npm = host_node / "lib/node_modules/npm/bin/npm-cli.js"
    pins = {}
    for platform, (suffix, _) in NODE_ARCHIVES.items():
        bundle = scratch / "media" / platform
        bundle.mkdir(parents=True)
        for name in MEDIA:
            shutil.copyfile(ROOT / "services/discord-voice" / name, bundle / name)
        os_name, arch = suffix.split("-")
        run(node, npm, "ci", "--omit=dev", "--ignore-scripts", "--no-bin-links", "--no-audit",
            "--no-fund", f"--userconfig={scratch / 'npm-user-config'}",
            f"--globalconfig={scratch / 'npm-global-config'}", f"--os={os_name}",
            f"--cpu={arch}", "--libc=glibc", "--registry=https://registry.npmjs.org",
            f"--cache={scratch / 'npm-cache'}", cwd=bundle, env={"PATH": "/usr/bin:/bin"})
        modules = bundle / "node_modules"
        (modules / ".package-lock.json").unlink()
        target_dep = f"@snazzah/davey-{suffix}" + ("-gnu" if os_name == "linux" else "")
        if os_name == "linux":
            # The addon publishes glibc/musl packages without npm libc metadata.
            shutil.rmtree(modules / f"@snazzah/davey-{suffix}-musl", ignore_errors=True)
        installed = {p.relative_to(modules).as_posix() for p in (modules / "@snazzah").glob("davey-*")}
        require(installed == {target_dep}, f"wrong DAVE native module tree for {platform}: {installed}")
        upstream = node_components(node_archives, platform)
        (bundle / "node").write_bytes(upstream["bin/node"])
        (bundle / "NODE-LICENSE").write_bytes(upstream["LICENSE"])
        pins[platform] = {}
        for path in sorted(bundle.rglob("*")):
            require(not path.is_symlink(), f"symlink in media dependency tree: {path}")
            if path.is_file():
                pins[platform][path.relative_to(bundle).as_posix()] = file_hash(path)
    return pins


def member_mode(name):
    return 0o755 if name == "swarm" or re.fullmatch(
        r"media/[^/]+/(node|swarm-discord-voice)", name
    ) else 0o644


def archive(path, files):
    with path.open("xb") as handle, gzip.GzipFile(filename="", mode="wb", fileobj=handle, mtime=0) as gz:
        with tarfile.open(mode="w|", fileobj=gz, format=tarfile.GNU_FORMAT) as tar:
            for name, data in sorted(files.items()):
                member = tarfile.TarInfo(name)
                member.size = len(data)
                member.mode = member_mode(name)
                tar.addfile(member, io.BytesIO(data))


def check_source(source):
    require(output("git", "status", "--porcelain", "--untracked-files=all") == "", "dirty release source")
    require(output("git", "rev-parse", "HEAD") == source, "source commit differs from the requested freeze")


def locked_packages(manifest, targets, selected):
    packages = {}
    for target in targets:
        graph = json.loads(output("rustup", "run", TOOLCHAIN, "cargo", "metadata", "--frozen",
                                  "--format-version", "1", "--manifest-path", manifest,
                                  "--filter-platform", target))
        by_id = {p["id"]: p for p in graph["packages"]}
        nodes = {node["id"]: node for node in graph["resolve"]["nodes"]}
        pending = [p["id"] for p in graph["packages"] if p["name"] == selected and p["source"] is None]
        require(len(pending) == 1, f"missing application package {selected}")
        seen = set()
        while pending:
            current = pending.pop()
            if current in seen:
                continue
            seen.add(current)
            if by_id[current]["source"]:
                packages[current] = by_id[current]
            pending.extend(dep["pkg"] for dep in nodes[current]["deps"]
                           if any(kind["kind"] != "dev" for kind in dep["dep_kinds"]))
    return packages


def dave_source(archive, scratch):
    require(file_hash(archive) == DAVE_SHA256, "wrong DAVE source archive digest")
    directory = scratch / "dave-source"
    directory.mkdir()
    prefix = "davey-" + DAVE_SOURCE
    with tarfile.open(archive, mode="r:gz") as tar:
        for member in tar:
            if member.isdir():
                continue
            relative = PurePosixPath(member.name)
            require(relative.parts[0] == prefix and ".." not in relative.parts and member.isfile(),
                    "invalid DAVE source archive")
            path = directory.joinpath(*relative.parts[1:])
            path.parent.mkdir(parents=True, exist_ok=True)
            with path.open("xb") as out:
                shutil.copyfileobj(tar.extractfile(member), out)
    return directory


def rust_notices(dave):
    """Collect notices from the installed compiler and the locked target graphs."""
    sysroot = Path(output("rustup", "run", TOOLCHAIN, "rustc", "--print", "sysroot"))
    toolchain = sysroot / "share/doc/rust"
    files = {}
    for path in sorted([toolchain / "COPYRIGHT-library.html", *(toolchain / "licenses").glob("*.txt")]):
        files[f"notices/toolchain/{path.name}"] = path.read_bytes()
    packages = locked_packages(ROOT / "Cargo.toml", TARGETS.values(), "swarm")
    dave_targets = [target.replace("-musl", "-gnu") for target in TARGETS.values()]
    packages.update(locked_packages(dave / "davey-node/Cargo.toml", dave_targets, "snazzah_davey"))
    files["notices/davey/LICENSE"] = (dave / "LICENSE").read_bytes()
    files["notices/davey/Cargo.lock"] = (dave / "Cargo.lock").read_bytes()
    files["notices/davey/source.json"] = json_bytes({
        "source": DAVE_SOURCE, "archive_sha256": DAVE_SHA256,
        "npm_package": "@snazzah/davey", "npm_version": "0.2.0",
    })
    fallback_dir = ROOT / "packaging/notices"
    fallback = json.loads((fallback_dir / "sources.json").read_bytes())
    inventory = {}
    for p in sorted(packages.values(), key=lambda item: item["id"]):
        key = f'{p["name"]}-{p["version"]}'
        package = Path(p["manifest_path"]).parent
        sources = {path for path in package.rglob("*") if path.is_file() and re.fullmatch(
            r"(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE|UNLICENSE)([-_.].*)?",
            path.name, re.IGNORECASE)}
        if p["license_file"]:
            sources.add(package / p["license_file"])
        require(p["license"] or p["license_file"], f"missing declared Cargo license for {key}")
        inventory[key] = {
            "license": p["license"], "source": p["source"], "notice_files": [],
            "source_archive": f'https://static.crates.io/crates/{p["name"]}/{key}.crate',
        }
        if not sources:
            revision = json.loads((package / ".cargo_vcs_info.json").read_bytes())["git"]["sha1"]
            repo = "/".join(p["repository"].removeprefix("https://github.com/").split("/")[:2])
            upstream = fallback.get(f"{repo}@{revision}")
            require(upstream, f"no upstream notice collected for {key} at {revision}")
            inventory[key]["upstream_source"] = f"https://github.com/{repo}/tree/{revision}"
            inventory[key]["upstream_notices"] = upstream
            for filename, properties in upstream.items():
                data = (fallback_dir / (properties["sha256"] + ".txt")).read_bytes()
                require(digest(data) == properties["sha256"], f"wrong upstream notice digest for {key}")
                name = f"notices/crates/{key}/{filename}"
                files[name] = data
                inventory[key]["notice_files"].append(name)
        for path in sorted(sources):
            relative = path.resolve().relative_to(package.resolve()).as_posix()
            name = f"notices/crates/{key}/{relative}"
            files[name] = path.read_bytes()
            inventory[key]["notice_files"].append(name)
    files["notices/cargo.json"] = json_bytes(inventory)
    return files


def build(args):
    import tomllib

    source = args.source
    check_source(source)
    manifest = tomllib.loads((ROOT / "crates/swarm/Cargo.toml").read_text())
    version = manifest["package"]["version"]
    require(args.version == version and re.fullmatch(VERSION, version), "crate version differs from release version")
    require(output("rustup", "run", TOOLCHAIN, "rustc", "--version") == RUSTC, "wrong Rust toolchain")
    require(host_platform().startswith("darwin-"), "Darwin SDK and lipo required for complete release build")
    require(ROOT not in args.output.parents and args.output != ROOT, "release output must be outside checkout")
    with tempfile.TemporaryDirectory(prefix="swarm-release-") as tmp:
        scratch = Path(tmp)
        notices = rust_notices(dave_source(args.davey_source, scratch))
        pins = stage_media(scratch, args.node_archives)
        pins_file = scratch / "release-media.json"
        pins_file.write_bytes(json_bytes(pins))
        env = {
            **os.environ, "CARGO_TARGET_DIR": str(args.target_dir), "SWARM_BUILD_VERSION": version,
            "SWARM_BUILD_COMMIT": source, "SWARM_BUILD_MEDIA_PINS": str(pins_file),
            "SOURCE_DATE_EPOCH": output("git", "show", "-s", "--format=%ct", source),
            "MACOSX_DEPLOYMENT_TARGET": "12.0",
        }
        require(not any(key in env for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_RUSTFLAGS")),
                "unset externally supplied Rust flags for release builds")
        env["RUSTFLAGS"] = f"--remap-path-prefix={ROOT}=/swarm-source"
        for target in TARGETS.values():
            run("rustup", "run", TOOLCHAIN, "cargo", "build", "--frozen", "--release", "--bin", "swarm",
                "--target", target, cwd=ROOT, env=env)
        bins = {group: args.target_dir / TARGETS[platforms[0]] / "release/swarm"
                for group, platforms in GROUPS.items()}
        bins["darwin_all"] = scratch / "swarm"
        run("lipo", "-create", *(args.target_dir / TARGETS[p] / "release/swarm"
                                for p in GROUPS["darwin_all"]), "-output", bins["darwin_all"])
        slices = output("lipo", "-archs", bins["darwin_all"]).split()
        require(sorted(slices) == ["arm64", "x86_64"], f"wrong Darwin executable slices: {slices}")
        # The resulting universal CLI must have a valid ad hoc Mach-O signature.
        run("codesign", "--force", "--timestamp=none", "--sign", "-", bins["darwin_all"])
        check_source(source)
        compat = json.loads(output(bins["darwin_all"], "release-info"))
        validate_adoption(compat)
        require(compat["source"] == source and compat["version"] == version
                and compat["media_pins_sha256"] == file_hash(pins_file), "built CLI freeze differs")
        args.output.mkdir()
        checksums = {}
        for group, platforms in GROUPS.items():
            files = {
                "swarm": bins[group].read_bytes(),
                "compat.json": json_bytes(compat),
                "media-pins.json": pins_file.read_bytes(),
                "LICENSE": (ROOT / "LICENSE").read_bytes(),
                **notices,
            }
            for platform in platforms:
                for relative in pins[platform]:
                    name = f"media/{platform}/{relative}"
                    files[name] = (scratch / name).read_bytes()
            files["files.json"] = json_bytes({name: digest(data) for name, data in files.items()})
            path = args.output / f"swarm-rust_{version}_{group}.tar.gz"
            archive(path, files)
            checksums[path.name] = file_hash(path)
        for name, source_file in (
            ("swarm-rust-install.py", Path(__file__)),
            ("swarm-rust-install.md", ROOT / "docs/operations/rust-preview-release.md"),
        ):
            path = args.output / name
            shutil.copyfile(source_file, path)
            checksums[name] = file_hash(path)
        native_channel = json_bytes({key: compat[key] for key in ("channel", "version", "source")})
        (args.output / NATIVE_CHANNEL).write_bytes(native_channel)
        checksums[NATIVE_CHANNEL] = digest(native_channel)
        (args.output / "checksums.txt").write_bytes(
            "".join(f"{value}  {name}\n" for name, value in sorted(checksums.items())).encode()
        )


def openssl(*cmd, **kwargs):
    return run(os.environ.get("SWARM_OPENSSL", "openssl"), *cmd, **kwargs)


def read_bounded(path, limit):
    with path.open("rb") as handle:
        data = handle.read(limit + 1)
    require(len(data) <= limit, f"{path.name} exceeds the {limit}-byte limit")
    return data


def artifact_set(dist):
    checksums = read_bounded(dist / "checksums.txt", 32 * 1024)
    entries = {}
    for line in checksums.decode("ascii").splitlines():
        match = re.fullmatch(r"([0-9a-f]{64})  ([a-zA-Z0-9._-]+)", line)
        require(match is not None, "invalid checksum line")
        value, name = match.groups()
        require(name not in entries, f"duplicate checksum name {name}")
        entries[name] = value
    assets = [ASSET.fullmatch(name) for name in entries]
    archives = [match.groups() for match in assets if match]
    expected = 6 if NATIVE_CHANNEL in entries else 5
    require(len(entries) == expected and {"swarm-rust-install.py", "swarm-rust-install.md"} <= entries.keys()
            and {g for _, g in archives} == GROUPS.keys() and len({v for v, _ in archives}) == 1,
            "checksums do not cover exactly one complete preview release")
    return checksums, entries


def sign_ed25519(private_key, message):
    with tempfile.TemporaryDirectory(prefix="swarm-sign-") as tmp:
        data = Path(tmp) / "message"
        data.write_bytes(message)
        signature = openssl("pkeyutl", "-sign", "-rawin", "-inkey", private_key,
                            "-in", data, stdout=subprocess.PIPE).stdout
    require(len(signature) == 64, "an Ed25519 signing key is required")
    return signature


def sign(args):
    checksums, entries = artifact_set(args.dist)
    for name, expected in entries.items():
        require(file_hash(args.dist / name) == expected, f"wrong digest for {name}")
    signature = sign_ed25519(args.private_key, checksums)
    with (args.dist / "checksums.txt.sig").open("xb") as handle:
        handle.write(base64.b64encode(signature) + b"\n")


def ed25519_public_der(pem):
    begin, end = b"-----BEGIN PUBLIC KEY-----", b"-----END PUBLIC KEY-----"
    message = "expected an Ed25519 public key in PEM SPKI format"
    pem = pem.strip()
    require(pem.startswith(begin) and pem.endswith(end), message)
    body = b"".join(pem[len(begin):-len(end)].split())
    try:
        der = base64.b64decode(body, validate=True)
    except ValueError as exc:
        raise ValueError(message) from exc
    require(base64.b64encode(der) == body and der.startswith(ED25519_SPKI)
            and len(der) == len(ED25519_SPKI) + 32, message)
    return der


def authorize_signers(args):
    require(re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", args.expires), "expiry must use YYYY-MM-DD")
    expiry = datetime.fromisoformat(args.expires).replace(tzinfo=timezone.utc)
    expires = int(expiry.timestamp())
    require(expires > time.time(), "authorization expiry must be in the future")
    require(1 <= len(args.public_key) <= MAX_SIGNERS, "authorization must contain 1 to 8 Ed25519 keys")
    keys = []
    for key in args.public_key:
        der = ed25519_public_der(read_bounded(key, 4096))
        keys.append(base64.b64encode(der[len(ED25519_SPKI):]).decode("ascii"))
    require(len(set(keys)) == len(keys), "duplicate authorized release signer")
    authorization = json_bytes({"format": 1, "expires": expires, "keys": keys})
    signature = sign_ed25519(args.private_key, SIGNERS_CONTEXT + authorization)
    with args.output.open("xb") as handle:
        handle.write(json_bytes({"authorization": base64.b64encode(authorization).decode("ascii"),
                                 "signature": base64.b64encode(signature).decode("ascii")}))


def check_metadata(data):
    require(len(data) <= MAX_METADATA and sum(data.count(c) for c in b":,[{") <= 16384 * 8,
            "release metadata exceeds native limits")


def strict_json(data):
    check_metadata(data)
    def object_pairs(pairs):
        result = {}
        for name, value in pairs:
            require(name not in result, "duplicate JSON member in release metadata")
            result[name] = value
        return result

    try:
        return json.loads(data.decode("utf-8"), object_pairs_hook=object_pairs)
    except RecursionError as exc:
        raise ValueError("release metadata JSON is too deeply nested") from exc


def authorization_base64(value):
    require(isinstance(value, str) and value.isascii(), "invalid base64 in release signer authorization")
    encoded = value.encode("ascii")
    decoded = base64.b64decode(encoded, validate=True)
    require(base64.b64encode(decoded) == encoded, "noncanonical base64 in release signer authorization")
    return decoded


def openssl_verifies(public_key, data, signature):
    try:
        openssl("pkeyutl", "-verify", "-rawin", "-pubin", "-keyform", "DER", "-inkey", public_key,
                "-in", data, "-sigfile", signature, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    except subprocess.CalledProcessError as exc:
        if exc.returncode != 1:
            raise
        return False
    return True


def authorized_signers(dist, public_key, scratch):
    try:
        raw = read_bounded(dist / RELEASE_SIGNERS, MAX_AUTHORIZATION)
        envelope = strict_json(raw)
    except FileNotFoundError as exc:
        raise ValueError("unrecognized release signer: no release-signers.json authorization") from exc
    require(isinstance(envelope, dict) and envelope.keys() == {"authorization", "signature"},
            "invalid release signer authorization envelope")
    authorization = authorization_base64(envelope["authorization"])
    raw_signature = authorization_base64(envelope["signature"])
    require(len(raw_signature) == 64, "invalid release signer authorization signature length")
    data, signature = scratch / "authorization", scratch / "authorization.sig"
    data.write_bytes(SIGNERS_CONTEXT + authorization)
    signature.write_bytes(raw_signature)
    require(openssl_verifies(public_key, data, signature), "release signer authorization signature mismatch")

    fields = strict_json(authorization)
    require(isinstance(fields, dict) and fields.keys() == {"format", "expires", "keys"}
            and type(fields["format"]) is int and fields["format"] == 1,
            "invalid release signer authorization format")
    expires, keys = fields["expires"], fields["keys"]
    require(type(expires) is int and 0 < expires <= (1 << 63) - 1, "invalid release signer authorization expiry")
    require(time.time() < expires, "release signer authorization expired")
    require(isinstance(keys, list) and 1 <= len(keys) <= MAX_SIGNERS,
            "authorization must contain 1 to 8 Ed25519 keys")
    decoded = [authorization_base64(key) for key in keys]
    require(all(len(key) == 32 for key in decoded), "invalid authorized Ed25519 public key length")
    require(len(set(decoded)) == len(decoded), "duplicate authorized release signer")
    return decoded, raw


def verify_release_signature(dist, checksums, public_pem):
    root_der = ed25519_public_der(public_pem)
    encoded = read_bounded(dist / "checksums.txt.sig", 4096)
    sig = base64.b64decode(encoded.strip(), validate=True)
    proof = {"checksums.txt": checksums, "checksums.txt.sig": encoded}
    require(len(sig) == 64, "invalid Ed25519 signature length")
    with tempfile.TemporaryDirectory(prefix="swarm-verify-") as tmp:
        scratch = Path(tmp)
        data, signature = scratch / "checksums", scratch / "sig"
        public_key = scratch / "root.der"
        public_key.write_bytes(root_der)
        data.write_bytes(checksums)
        signature.write_bytes(sig)
        if openssl_verifies(public_key, data, signature):
            return proof

        delegate = scratch / "delegate.der"
        accepted = int(time.time())
        keys, authorization = authorized_signers(dist, public_key, scratch)
        for key in keys:
            delegate.write_bytes(ED25519_SPKI + key)
            if openssl_verifies(delegate, data, signature):
                return proof | {RELEASE_SIGNERS: authorization, "accepted-at": str(accepted).encode()}
        raise ValueError("unrecognized release signer: checksums signature does not match an authorized key")


def validate_adoption(card):
    if not {"generation_pins", "live_adoption", "forward_sources"}.intersection(card):
        return
    require(card.get("channel") == "rust-native-preview"
            and type(card.get("managed_format")) is int and card["managed_format"] == 1
            and type(card.get("upgrade_runtime")) is int and card["upgrade_runtime"] == 2
            and type(card.get("state_abi")) is int and card["state_abi"] > 0
            and type(card.get("generation_pins")) is int and card["generation_pins"] == 1,
            "unsupported generation pin capability")
    if "live_adoption" not in card and "forward_sources" not in card:
        return
    require(type(card.get("live_adoption")) is int and card["live_adoption"] == 1
            and all(type(card.get(key)) is int and card[key] > 0 for key in (
                "protocol", "shimwire", "media_protocol", "state_abi")), "unsupported live adoption capability")
    sources = card.get("forward_sources")
    require(isinstance(sources, list)
            and all(isinstance(source, str) and re.fullmatch(r"[0-9a-f]{40}", source)
                    and source != card["source"] for source in sources)
            and len(sources) == len(set(sources)), "invalid forward source list")


def inspect_archive(data, match):
    version, group = match.groups()
    files = {}
    total = 0
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tar:
        for member in tar:
            name = member.name
            parts = PurePosixPath(name).parts
            require(parts and all(part not in ("..", "/") for part in parts)
                    and "/".join(parts) == name and "\\" not in name and name not in files,
                    f"invalid archive member {name}")
            total += member.size
            require(member.isfile() and member.mode == member_mode(name)
                    and 0 <= member.size and total <= MAX_CONTENT and len(files) < 16384,
                    f"invalid archive member metadata for {name}")
            files[name] = tar.extractfile(member).read()
    manifest_bytes = files.pop("files.json")
    manifest = strict_json(manifest_bytes)
    require(manifest == {name: digest(content) for name, content in files.items()}, "archive member digest mismatch")
    compat = strict_json(files["compat.json"])
    require(compat["format"] == 1 and (
                    compat["channel"] == "rust-preview" and "upgrade_runtime" not in compat
                    or compat["channel"] == "rust-native-preview" and compat.get("upgrade_runtime") == 2
                ) and compat["version"] == version
            and re.fullmatch(r"[0-9a-f]{40}", compat["source"])
            and compat["media_pins_sha256"] == digest(files["media-pins.json"]), "invalid compatibility card")
    validate_adoption(compat)
    if "generation_pins" in compat:
        require(len(files) + 3 <= 16384
                and sum(len(name.encode()) for name in files) + len("files.json") <= MAX_METADATA
                and all(len(name.encode()) < 4096 and len(name.split("/")) <= 33 and len(data) <= MAX_ARCHIVE
                        and not any(str(parent) in files for parent in PurePosixPath(name).parents)
                        for name, data in files.items()), "installed release exceeds native limits")
        require(DAVE_NOTICE_NAMES <= files.keys(), "missing pinned DAVE notices")
    pins = strict_json(files["media-pins.json"])
    require(pins.keys() == TARGETS.keys(), "media target set differs")
    expected = {"swarm", "compat.json", "media-pins.json", "LICENSE"}
    for platform in GROUPS[group]:
        media = pins[platform]
        suffix = NODE_ARCHIVES[platform][0]
        native = suffix + ("-gnu" if platform.startswith("linux-") else "")
        required = {*MEDIA, "node", "NODE-LICENSE", f"node_modules/@snazzah/davey-{native}/package.json"}
        require(required <= media.keys(), f"missing helper dependencies for {platform}")
        for relative, sha in media.items():
            require(relative in required or relative.startswith("node_modules/"), "unexpected media member")
            name = f"media/{platform}/{relative}"
            require(name in files and sha == digest(files[name]), f"media pin differs for {name}")
            expected.add(name)
    notices = {name for name in files if name.startswith("notices/")}
    if notices:
        require({"notices/cargo.json", "notices/toolchain/COPYRIGHT-library.html"} <= notices,
                "incomplete third-party notices")
        inventory = strict_json(files["notices/cargo.json"])
        listed = {name for package in inventory.values() for name in package["notice_files"]}
        toolchain = {name for name in notices if re.fullmatch(
            r"notices/toolchain/(COPYRIGHT-library\.html|[a-zA-Z0-9_.-]+\.txt)", name)}
        dave = notices & DAVE_NOTICE_NAMES
        require(not dave or dave == DAVE_NOTICE_NAMES, "incomplete DAVE notices")
        require(listed | toolchain | dave | {"notices/cargo.json"} == notices, "unlisted third-party notice")
        require(all(name.startswith("notices/crates/") for name in listed), "invalid Cargo notice path")
        expected |= notices
    require(files.keys() == expected, "archive contains unlisted or retired members")
    return files, compat


def install_members(prefix, files):
    for name, content in files.items():
        parent = prefix
        for component in PurePosixPath(name).parts[:-1]:
            parent = parent / component
            parent.mkdir(mode=0o700, exist_ok=True)
        path = prefix / name
        with path.open("xb") as handle:
            handle.write(content)
        path.chmod(member_mode(name))


def verified_archive(dist, archive_name, public_pem):
    checksums, entries = artifact_set(dist)
    proof = verify_release_signature(dist, checksums, public_pem)
    match = ASSET.fullmatch(archive_name)
    require(match and archive_name in entries, "archive is not signed for this preview")
    with (dist / archive_name).open("rb") as handle:
        data = handle.read(MAX_ARCHIVE + 1)
    require(len(data) <= MAX_ARCHIVE and digest(data) == entries[archive_name], "archive checksum differs")
    admin = {}
    for name in ("swarm-rust-install.py", "swarm-rust-install.md"):
        admin[name] = read_bounded(dist / name, MAX_METADATA)
        require(digest(admin[name]) == entries[name], f"installer content differs for {name}")
    files, compat = inspect_archive(data, match)
    if compat["channel"] == "rust-native-preview":
        with (dist / NATIVE_CHANNEL).open("rb") as handle:
            channel = handle.read(4097)
        require(len(channel) <= 4096 and digest(channel) == entries[NATIVE_CHANNEL]
                and strict_json(channel) == {key: compat[key] for key in ("channel", "version", "source")},
                "native channel metadata differs from the signed archive")
        if "generation_pins" in compat:
            proof.update({archive_name: data, NATIVE_CHANNEL: channel, **admin})
    else:
        require(NATIVE_CHANNEL not in entries, "legacy preview cannot advertise the native channel")
    return files, compat, admin, entries[archive_name], proof


def verify(args):
    public = read_bounded(args.public_key, 4096)
    files, compat, admin, expected, proof = verified_archive(args.dist, args.archive, public)
    if args.prefix:
        require(host_platform() in GROUPS[ASSET.fullmatch(args.archive)[2]], "archive architecture does not match this host")
        require(args.prefix.parent.is_dir(), "create the install destination's parent first")
        args.prefix.mkdir(mode=0o700)
        try:
            if args.managed:
                managed_install(args.prefix, public, files | admin, compat, args.check_media, proof)
            else:
                install_members(args.prefix, files)
                check_executable(args.prefix, compat, args.check_media)
        except BaseException:
            shutil.rmtree(args.prefix)
            raise
    print(f"verified {args.archive} {expected}")


def check_executable(directory, compat, media):
    exe = directory / "swarm"
    require(json.loads(output(exe, "release-info")) == compat, "installed CLI differs from its compatibility card")
    if media:
        run(exe, "release-check-media")


def fsync_path(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def private_write(path, content):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "wb") as handle:
        handle.write(content)
        handle.flush()
        os.fsync(handle.fileno())


def release_id(compat):
    version, source = compat["version"], compat["source"]
    require(re.fullmatch(VERSION, version) and re.fullmatch(r"[0-9a-f]{40}", source), "invalid release identity")
    require(compat.get("managed_format") == 1 and type(compat.get("state_abi")) is int
            and compat["state_abi"] > 0, "archive does not support managed upgrades")
    return f"{version}-{source}"


def release_path(root, name):
    require(isinstance(name, str) and re.fullmatch(rf"{VERSION}-[0-9a-f]{{40}}", name),
            "invalid release slot")
    return root / "releases" / name


def populate(root, files, compat, media):
    target = release_path(root, release_id(compat))
    with tempfile.TemporaryDirectory(dir=target.parent, prefix=".swarm-stage-") as tmp:
        slot = Path(tmp)
        install_members(slot, files)
        members = json_bytes({name: digest(data) for name, data in files.items()})
        check_metadata(members)
        private_write(slot / ".members.json", members)
        check_executable(slot, compat, media)
        for name in files:
            fsync_path(slot / name)
        for path, _, _ in os.walk(slot, topdown=False):
            fsync_path(path)
        os.rename(slot, target)
        fsync_path(target.parent)
    return target.name


def point(root, active, previous, held=None):
    route_path = Path(tempfile.mkdtemp(dir=root / "routes", prefix="route-"))
    private_write(route_path / "record.json", json_bytes({"active": active, "previous": previous, "held": held}))
    (route_path / "swarm").symlink_to(Path("../..") / "releases" / active / "swarm")
    fsync_path(route_path)
    fsync_path(route_path.parent)
    with tempfile.TemporaryDirectory(dir=root, prefix=".swarm-switch-") as tmp:
        link = Path(tmp) / "current"
        link.symlink_to(route_path.relative_to(root))
        os.replace(link, root / "current")
        fsync_path(root)


def managed_install(root, public, files, compat, media, proof=None):
    for name in ("releases", "routes", "effects", "inflight"):
        (root / name).mkdir(mode=0o700)
    for name, data in (("admin.lock", b""), ("writers.lock", b""), ("public.pem", public)):
        private_write(root / name, data)
    active = populate(root, files, compat, media)
    if "generation_pins" in compat:
        require(proof and NATIVE_CHANNEL in proof, "missing signed generation proof")
        pins = root / "pins"
        pins.mkdir(mode=0o700)
        private_write(pins / active, b"")
        fsync_path(pins)
        slot_proof = root / "proofs" / active
        slot_proof.parent.mkdir(mode=0o700)
        slot_proof.mkdir(mode=0o700)
        for name, data in proof.items():
            private_write(slot_proof / name, data)
        fsync_path(slot_proof)
        fsync_path(slot_proof.parent)
    private_write(root / ".swarm-managed", b"2\n" if compat.get("upgrade_runtime") == 2 else b"1\n")
    fsync_path(root)
    (root / "swarm").symlink_to(Path("current") / "swarm")
    point(root, active, None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    p = commands.add_parser("build")
    p.add_argument("--source", required=True)
    p.add_argument("--version", required=True)
    p.add_argument("--target-dir", type=Path, required=True)
    p.add_argument("--node-archives", type=Path, required=True)
    p.add_argument("--davey-source", type=Path, required=True)
    p.add_argument("--output", type=Path, required=True)
    p = commands.add_parser("sign")
    p.add_argument("dist", type=Path)
    p.add_argument("--private-key", type=Path, required=True)
    p = commands.add_parser("authorize-signers")
    p.add_argument("--private-key", type=Path, required=True)
    p.add_argument("--public-key", type=Path, action="append", required=True)
    p.add_argument("--expires", required=True, help="exclusive expiry at midnight UTC, as YYYY-MM-DD")
    p.add_argument("--output", type=Path, required=True)
    p = commands.add_parser("verify")
    p.add_argument("dist", type=Path)
    p.add_argument("archive")
    p.add_argument("--public-key", type=Path, required=True)
    p.add_argument("--prefix", type=Path)
    p.add_argument("--check-media", action="store_true")
    p.add_argument("--managed", action="store_true")
    args = parser.parse_args()
    for key, value in vars(args).items():
        if isinstance(value, Path):
            # Keep the requested basename without resolving an existing destination symlink.
            setattr(args, key, value.absolute())
    try:
        require(not getattr(args, "check_media", False) or args.prefix is not None, "--check-media requires --prefix")
        require(not getattr(args, "managed", False) or args.prefix is not None, "--managed requires --prefix")
        return {"build": build, "sign": sign, "authorize-signers": authorize_signers,
                "verify": verify}[args.command](args)
    except (ValueError, OSError, KeyError, tarfile.TarError, subprocess.CalledProcessError) as exc:
        parser.exit(1, f"swarm release: {exc}\n")


if __name__ == "__main__":
    raise SystemExit(main())
