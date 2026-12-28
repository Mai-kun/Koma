"""Draft identity checks use a tiny synthetic payload. No executable is run."""
import hashlib
import tarfile
from io import BytesIO
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest
import zipfile

from release_manifest import prepare, sha256


class ManifestTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.version = tomllib.loads(Path("Cargo.toml").read_text("utf8"))["package"]["version"]
        self.channel = "preview" if "-" in self.version.partition("+")[0] else "stable"
        self.key = Path("packaging/windows/update-public.xml")
        self.rev = "a" * 40
        self.zip = self.root / "Koma-windows-x64-portable-aaaaaaa.zip"
        self.setup = self.root / "Koma-windows-x64-setup-aaaaaaa.exe"
        self.notices = self.root / "notices" / "THIRD-PARTY-NOTICES.txt"
        self.notices.parent.mkdir()
        self.notices.write_bytes(b"synthetic notice")

    def build(self, key, repo="Mai-kun/Koma"):
        with zipfile.ZipFile(self.zip, "w") as archive:
            archive.comment = self.rev.encode()
            archive.writestr("Koma/BUILD-INFO.json", json.dumps(dict(
                revision=self.rev, version=self.version, update_public_sha256=sha256(self.key),
                repository=repo, runtime={}, target="x86_64-pc-windows-msvc")))
            archive.writestr("Koma/KomaUpdate.exe", key)
            archive.writestr("Koma/" + self.notices.name, self.notices.read_bytes())
            archive.writestr("Koma/sbom.json", b"{}")
        tar = BytesIO()
        with tarfile.open(fileobj=tar, mode="w", pax_headers={"comment": self.rev}) as kit:
            kit.addfile(tarfile.TarInfo("Koma/README.md"))
        digest = hashlib.sha256(b"sample").hexdigest()
        index = dict(revision=self.rev, target="x86_64-pc-windows-msvc",
                     crates={"test.crate": digest}, native={"archives": {"https://example.invalid/test.tar": digest}})
        files = {"sources.json": json.dumps(index).encode(),
                 "rust/test.crate": b"sample", "native/test.tar": b"sample",
                 "pe.json": b"{}", "notices/sbom.json": b"{}", "Koma.tar": tar.getvalue(),
                 "notices/" + self.notices.name: self.notices.read_bytes()}
        with zipfile.ZipFile(self.root / "koma-source.zip", "w") as archive:
            archive.comment = self.rev.encode()
            for name, data in files.items():
                archive.writestr(name, data)
            archive.writestr("MANIFEST.sha256", "".join(
                f"{hashlib.sha256(v).hexdigest()}  {k}\n" for k, v in sorted(files.items())))
        self.setup.write_bytes(b"fixture" + self.zip.read_bytes())

    def draft(self, name):
        prepare(self.root, self.root / name, self.rev, self.channel, "v" + self.version)

    def test_exact_package_and_channel(self):
        self.build(self.key.read_bytes())
        self.draft("valid")
        manifest = json.loads((self.root / "valid/update-manifest.json").read_bytes())
        self.assertEqual(len(manifest), 9)
        self.assertEqual(len((self.root / "valid/SHA256SUMS.txt").read_bytes().splitlines()), 6)
        self.assertEqual(manifest["sha256"], sha256(self.setup))
        self.assertEqual(manifest["channel"], self.channel)
        self.assertEqual(manifest["version"], self.version)
        self.assertEqual(manifest["installer"], f"Koma-{self.version}-windows-x64-setup.exe")
        notes = (self.root / "valid/NOTES.md").read_text("utf8")
        for expected in [sha256(self.setup), "Mai-kun/Koma/.github/workflows/release.yml",
                         "refs/tags/v" + self.version, self.rev, "Smart App Control"]:
            self.assertIn(expected, notes)
        with self.assertRaises(ValueError):
            prepare(self.root, self.root / "other", self.rev,
                    "stable" if self.channel == "preview" else "preview", "v" + self.version)

    @unittest.skipUnless(shutil.which("pwsh"), "requires PowerShell 7.4+")
    def test_review_rejects_mismatched_download_before_network(self):
        setup = self.root / f"Koma-{self.version}-windows-x64-setup.exe"
        setup.write_bytes(b"synthetic download")
        for revision, version, failure in [
                ("refs/heads/dev", self.version, "Require the reviewed version"),
                (self.rev, self.version + "1", "Unexpected installer"),
                (self.rev, self.version, "Installer digest mismatch")]:
            with self.subTest(failure=failure):
                result = subprocess.run(
                    ["pwsh", "-NoProfile", "-File", "scripts/verify_installer.ps1",
                     "-Installer", str(setup), "-Revision", revision,
                     "-Version", version, "-ApprovedSha256", "0" * 64],
                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=30)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(failure.encode(), result.stdout)

    def test_wrong_source_revision(self):
        self.build(self.key.read_bytes())
        with zipfile.ZipFile(self.root / "koma-source.zip", "a") as source:
            source.comment = b"f" * 40
        with self.assertRaisesRegex(ValueError, "Mismatched corresponding source"):
            self.draft("mismatch")

    def test_internal_payload_cannot_be_promoted(self):
        self.build(self.key.read_bytes())
        with self.assertRaisesRegex(ValueError, "Internal package"):
            prepare(self.root, self.root / "public", self.rev, self.channel,
                    "v" + self.version, require_public=True)

    def test_reject_substitution(self):
        self.build(b"development")
        with self.assertRaisesRegex(ValueError, "Portable"):
            self.draft("wrong-key")
        self.build(self.key.read_bytes(), "someone/else")
        with self.assertRaisesRegex(ValueError, "Portable"):
            self.draft("wrong-repository")
        self.build(self.key.read_bytes())
        self.setup.write_bytes(b"x" * 1024)
        with self.assertRaisesRegex(ValueError, "payload"):
            self.draft("wrong-setup")
