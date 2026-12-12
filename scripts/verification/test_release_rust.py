#!/usr/bin/env python3
"""Checks release archive allowlists and digest pins without production assets."""
import argparse
import base64
import importlib.util
import json
import os

from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("release", Path(__file__).parents[1] / "release-rust.py")
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)
NAME = "swarm-rust_0.1.0_linux_amd64.tar.gz"


def archive_files():
    native = "node_modules/@snazzah/davey-linux-x64-gnu/package.json"
    media = {name: name.encode() for name in (*release.MEDIA, "node", "NODE-LICENSE", native)}
    pins = {p: {} for p in release.TARGETS}
    pins["linux-x86_64"] = {name: release.digest(data) for name, data in media.items()}
    pins = release.json_bytes(pins)
    files = {f"media/linux-x86_64/{name}": data for name, data in media.items()}
    files.update({
        "swarm": b"fixture",
        "LICENSE": b"fixture",
        "media-pins.json": pins,
        "compat.json": release.json_bytes({
            "format": 1, "channel": "rust-preview", "version": "0.1.0", "source": "a" * 40,
            "media_pins_sha256": release.digest(pins),
        }),
    })
    return files


def include_notices(files):
    files["notices/cargo.json"] = b"{}"
    files["notices/toolchain/COPYRIGHT-library.html"] = b"fixture"
    for name in release.DAVE_NOTICE_NAMES:
        files[name] = b"fixture"


class ArchiveTest(unittest.TestCase):
    def setUp(self):
        self.files = archive_files()

    def inspect(self, original_manifest=None):
        manifest = original_manifest or {name: release.digest(data) for name, data in self.files.items()}
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / NAME
            release.archive(path, dict(self.files, **{"files.json": release.json_bytes(manifest)}))
            return release.inspect_archive(path.read_bytes(), release.ASSET.fullmatch(NAME))

    def test_content_and_tampering(self):
        self.assertEqual(self.inspect()[0], self.files)
        path = "media/linux-x86_64/swarm-discord-voice"
        self.files[path] = b"wrong blob"
        with self.assertRaisesRegex(ValueError, "media pin differs"):
            self.inspect()
        del self.files[path]
        with self.assertRaisesRegex(ValueError, "media pin differs"):
            self.inspect()

    def test_retired_member_and_traversal(self):
        self.files["swarm-remote"] = b"fixture"
        with self.assertRaisesRegex(ValueError, "retired members"):
            self.inspect()
        self.files["../outside"] = b"fixture"
        with self.assertRaisesRegex(ValueError, "invalid archive member"):
            self.inspect()

    def test_media_directories_stay_private_with_a_group_writable_umask(self):
        with tempfile.TemporaryDirectory() as directory:
            old_mask = os.umask(0o002)
            try:
                release.install_members(Path(directory), {"media/p/node_modules/pkg/test.js": b"fixture"})
            finally:
                os.umask(old_mask)
            target = Path(directory) / "media/p/node_modules/pkg/test.js"
            self.assertEqual(target.read_bytes(), b"fixture")
            for parent in target.parents:
                if parent == Path(directory):
                    break
                self.assertEqual(parent.stat().st_mode & 0o777, 0o700)

    def test_swapped_card(self):
        manifest = {name: release.digest(data) for name, data in self.files.items()}
        self.files["compat.json"] = self.files["compat.json"].replace(b"0.1.0", b"0.0.0")
        with self.assertRaisesRegex(ValueError, "member digest mismatch"):
            self.inspect(manifest)
        with self.assertRaisesRegex(ValueError, "invalid compatibility card"):
            self.inspect()

    def test_forward_authority_is_explicit_unique_and_versioned(self):
        card = json.loads(self.files["compat.json"]) | {
            "channel": "rust-native-preview", "upgrade_runtime": 2, "managed_format": 1,
            "generation_pins": 1, "live_adoption": 1, "forward_sources": ["b" * 40],
            "state_abi": 1, "protocol": 1, "shimwire": 1, "media_protocol": 1,
        }
        self.files["compat.json"] = release.json_bytes(card)
        with self.assertRaisesRegex(ValueError, "missing pinned DAVE notices"):
            self.inspect()
        include_notices(self.files)
        self.assertEqual(self.inspect()[1], card)
        with patch.object(release, "MAX_METADATA", 512):
            with self.assertRaisesRegex(ValueError, "native limits"):
                self.inspect()
        with self.assertRaisesRegex(ValueError, "native limits"):
            release.strict_json(b'{"name":"' + b":" * 131072 + b'"}')
        for key, value in (("generation_pins", False), ("live_adoption", True),
                           ("live_adoption", 2), ("protocol", 0), ("forward_sources", None),
                           ("forward_sources", ["A" * 40]), ("forward_sources", ["a" * 40]),
                           ("forward_sources", ["b" * 40] * 2), ("forward_sources", ["short"])):
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                self.files["compat.json"] = release.json_bytes(card | {key: value})
                self.inspect()
        self.files["compat.json"] = release.json_bytes(card).replace(b"{", b'{"live_adoption":1,', 1)
        with self.assertRaisesRegex(ValueError, "duplicate JSON member"):
            self.inspect()

class ManagedBootstrapTest(unittest.TestCase):
    def test_signed_native_card_creates_native_route_marker(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch).resolve() / "install"
            root.mkdir(mode=0o700)
            card = {"version": "0.1.0", "source": "a" * 40, "managed_format": 1,
                    "upgrade_runtime": 2, "state_abi": 1, "channel": "rust-native-preview"}
            encoded = release.json_bytes(card)
            app = b"#!/bin/sh\ncat <<'EOF'\n" + encoded + b"EOF\n"
            release.managed_install(root, b"disposable",
                                    {"swarm": app, "compat.json": encoded}, card, False)
            self.assertEqual((root / ".swarm-managed").read_bytes(), b"2\n")
            actual = root / "releases" / release.release_id(card) / "swarm"
            self.assertEqual((root / "swarm").resolve(), actual)


class SignerAuthorizationTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.dist = Path(scratch.name).resolve()
        self.authorization = self.dist / release.RELEASE_SIGNERS
        self.checksums = b"synthetic checksum manifest\n"
        self.root, self.root_public = self.key_pair("root")
        self.delegate, self.delegate_public = self.key_pair("delegate")
        self.other, self.other_public = self.key_pair("other")

    def key_pair(self, name):
        private, public = self.dist / (name + "-private.pem"), self.dist / (name + "-public.pem")
        release.openssl("genpkey", "-algorithm", "Ed25519", "-out", private)
        release.openssl("pkey", "-in", private, "-pubout", "-out", public)
        return private, public

    def issue(self, *keys, expires="2099-02-03"):
        command = [sys.executable, release.__file__, "authorize-signers", "--private-key", self.root,
                   "--expires", expires, "--output", self.authorization]
        for key in keys:
            command.extend(("--public-key", key))
        return subprocess.run(command, capture_output=True, text=True, timeout=10)

    def attach_signature(self, private):
        sig = release.sign_ed25519(private, self.checksums)
        (self.dist / "checksums.txt.sig").write_bytes(base64.b64encode(sig) + b"\n")

    def set_envelope(self, payload, *, signer=None, context=release.SIGNERS_CONTEXT):
        signature = release.sign_ed25519(signer or self.root, context + payload)
        self.authorization.write_bytes(release.json_bytes({
            "authorization": base64.b64encode(payload).decode(), "signature": base64.b64encode(signature).decode(),
        }))

    def verify_signature(self, checksums=None, *, public_pem=None):
        release.verify_release_signature(self.dist, checksums or self.checksums,
                                         public_pem if public_pem is not None else self.root_public.read_bytes())

    def test_root_signature_wins_even_with_a_malformed_sidecar(self):
        self.attach_signature(self.root)
        self.verify_signature()
        self.authorization.write_bytes(b"malformed sidecar")
        self.verify_signature()

    def test_supplied_root_must_be_ed25519_and_authenticate_the_sidecar(self):
        issued = self.issue(self.delegate_public)
        self.assertEqual(issued.returncode, 0, issued.stderr)
        self.attach_signature(self.delegate)
        with self.assertRaisesRegex(ValueError, "authorization signature mismatch"):
            self.verify_signature(public_pem=self.other_public.read_bytes())
        self.verify_signature(public_pem=b"\n" + self.root_public.read_bytes().replace(b"\n", b"\r\n"))
        private, public = self.dist / "x25519-private.pem", self.dist / "x25519-public.pem"
        release.openssl("genpkey", "-algorithm", "X25519", "-out", private)
        release.openssl("pkey", "-in", private, "-pubout", "-out", public)
        with self.assertRaisesRegex(ValueError, "Ed25519 public key in PEM SPKI format"):
            self.verify_signature(public_pem=public.read_bytes())

    def test_delegated_signers_need_root_authorization_and_cannot_sign_altered_checksums(self):
        self.attach_signature(self.delegate)
        with self.assertRaisesRegex(ValueError, "no release-signers.json authorization"):
            self.verify_signature()
        issued = self.issue(self.other_public, self.delegate_public)
        self.assertEqual(issued.returncode, 0, issued.stderr)
        self.verify_signature()
        with self.assertRaisesRegex(ValueError, "unrecognized release signer"):
            self.verify_signature(b"altered checksums\n")
        self.attach_signature(self.other)
        self.verify_signature()

    def test_issuer_rejects_expired_invalid_duplicate_and_existing_output(self):
        for keys, date, message in (
            ((self.delegate_public,), "2000-01-01", "must be in the future"),
            ((self.delegate_public,), "20990203", "must use YYYY-MM-DD"),
            ((self.delegate_public, self.delegate_public), "2099-02-03", "duplicate authorized"),
        ):
            with self.subTest(date=date, message=message):
                failure = self.issue(*keys, expires=date)
                self.assertEqual(failure.returncode, 1, failure.stderr)
                self.assertIn(message, failure.stderr)
                self.assertFalse(self.authorization.exists())
        self.authorization.write_bytes(b"keep existing bytes")
        failure = self.issue(self.delegate_public)
        self.assertEqual(failure.returncode, 1, failure.stderr)
        self.assertEqual(self.authorization.read_bytes(), b"keep existing bytes")

    def test_authorization_expiry_is_exclusive_and_signed_by_the_root_in_this_context(self):
        issued = self.issue(self.delegate_public)
        self.assertEqual(issued.returncode, 0, issued.stderr)
        self.attach_signature(self.delegate)
        payload = base64.b64decode(json.loads(self.authorization.read_bytes())["authorization"])
        expires = json.loads(payload)["expires"]
        self.assertEqual(expires, 4073760000)  # 2099-02-03 00:00:00 UTC
        with patch.object(release.time, "time", return_value=expires - 1):
            self.verify_signature()
        with patch.object(release.time, "time", return_value=expires):
            with self.assertRaisesRegex(ValueError, "authorization expired"):
                self.verify_signature()
        for signer, context in ((self.delegate, release.SIGNERS_CONTEXT), (self.root, b"other-context\n")):
            with self.subTest(signer=signer.name, context=context):
                self.set_envelope(payload, signer=signer, context=context)
                with self.assertRaisesRegex(ValueError, "authorization signature mismatch"):
                    self.verify_signature()

    def test_authorization_must_be_strict_and_bounded(self):
        issued = self.issue(self.delegate_public)
        self.assertEqual(issued.returncode, 0, issued.stderr)
        self.attach_signature(self.delegate)
        envelope = json.loads(self.authorization.read_bytes())
        raw = base64.b64decode(envelope["authorization"])
        self.authorization.write_bytes(release.json_bytes(envelope).replace(b"{", b'{"signature":"bad",', 1))
        with self.assertRaisesRegex(ValueError, "duplicate JSON member"):
            self.verify_signature()
        self.authorization.write_bytes(b" " * (release.MAX_AUTHORIZATION + 1))
        with self.assertRaisesRegex(ValueError, "exceeds the 8192-byte limit"):
            self.verify_signature()
        manifest = json.loads(raw)
        mutations = (
            (raw.replace(b"{", b'{"format":1,', 1), "duplicate JSON member"),
            (release.json_bytes(manifest | {"format": True}), "authorization format"),
            (release.json_bytes(manifest | {"expires": False}), "authorization expiry"),
            (release.json_bytes(manifest | {"keys": manifest["keys"] * 2}), "duplicate authorized"),
            (release.json_bytes(manifest | {"keys": manifest["keys"] * 9}), "1 to 8"),
            (release.json_bytes(manifest | {"keys": []}), "1 to 8"),
            (release.json_bytes(manifest | {"keys": ["", *manifest["keys"]]}), "key length"),
        )
        for payload, message in mutations:
            with self.subTest(message=message):
                self.set_envelope(payload)
                with self.assertRaisesRegex(ValueError, message):
                    self.verify_signature()

    def test_managed_install_keeps_the_root_key_after_delegated_verification(self):
        issued = self.issue(self.delegate_public)
        self.assertEqual(issued.returncode, 0, issued.stderr)
        files = archive_files()
        include_notices(files)
        card = json.loads(files["compat.json"]) | {"channel": "rust-native-preview", "managed_format": 1,
                                                   "upgrade_runtime": 2, "state_abi": 1,
                                                   "generation_pins": 1, "live_adoption": 1,
                                                   "forward_sources": [], "protocol": 1, "shimwire": 1,
                                                   "media_protocol": 1}
        files["compat.json"] = release.json_bytes(card)
        files["swarm"] = b"#!/bin/sh\ncat <<'EOF'\n" + files["compat.json"] + b"EOF\n"
        files["files.json"] = release.json_bytes({name: release.digest(data) for name, data in files.items()})
        release.archive(self.dist / NAME, files)
        artifacts = [NAME, "swarm-rust_0.1.0_darwin_all.tar.gz", "swarm-rust_0.1.0_linux_arm64.tar.gz",
                     "swarm-rust-install.py", "swarm-rust-install.md"]
        for name in artifacts[1:]:
            (self.dist / name).write_bytes(b"other fixture artifact")
        (self.dist / release.NATIVE_CHANNEL).write_bytes(
            release.json_bytes({key: card[key] for key in ("channel", "version", "source")}))
        artifacts.append(release.NATIVE_CHANNEL)
        self.checksums = "".join(f"{release.file_hash(self.dist / name)}  {name}\n" for name in artifacts).encode()
        (self.dist / "checksums.txt").write_bytes(self.checksums)
        self.attach_signature(self.delegate)
        prefix = self.dist / "installation"
        args = argparse.Namespace(dist=self.dist, archive=NAME, public_key=self.root_public,
                                  prefix=prefix, managed=True, check_media=False)
        with patch.object(release, "host_platform", return_value="linux-x86_64"):
            release.verify(args)
        self.assertEqual((prefix / "public.pem").read_bytes(), self.root_public.read_bytes())
        self.assertNotEqual((prefix / "public.pem").read_bytes(), self.delegate_public.read_bytes())
        proof = prefix / "proofs" / release.release_id(card)
        self.assertEqual((prefix / "pins" / release.release_id(card)).stat().st_mode & 0o777, 0o600)
        expected = {NAME, release.NATIVE_CHANNEL, "swarm-rust-install.py", "swarm-rust-install.md",
                    "checksums.txt", "checksums.txt.sig", release.RELEASE_SIGNERS}
        self.assertEqual({path.name for path in proof.iterdir()}, expected | {"accepted-at"})
        self.assertGreater(int((proof / "accepted-at").read_text()), 0)
        for name in expected:
            self.assertEqual((proof / name).read_bytes(), (self.dist / name).read_bytes())
            self.assertEqual((proof / name).stat().st_mode & 0o777, 0o600)
        release.verified_archive(proof, NAME, (prefix / "public.pem").read_bytes())
        (proof / NAME).write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "archive checksum"):
            release.verified_archive(proof, NAME, (prefix / "public.pem").read_bytes())


if __name__ == "__main__":
    unittest.main()
