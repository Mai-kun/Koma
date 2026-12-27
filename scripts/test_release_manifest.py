"""Draft identity checks use a tiny synthetic payload. No executable is run."""
import json
from pathlib import Path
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
                repository=repo, target="x86_64-pc-windows-msvc")))
            archive.writestr("Koma/KomaUpdate.exe", key)
            archive.writestr("Koma/" + self.notices.name, self.notices.read_bytes())
        self.setup.write_bytes(b"fixture" + self.zip.read_bytes())

    def draft(self, name):
        prepare(self.root, self.root / name, self.rev, self.channel, "v" + self.version)

    def test_exact_package_and_channel(self):
        self.build(self.key.read_bytes())
        self.draft("valid")
        manifest = json.loads((self.root / "valid/update-manifest.json").read_bytes())
        self.assertEqual(len(manifest), 9)
        self.assertEqual(manifest["sha256"], sha256(self.setup))
        self.assertEqual(manifest["channel"], self.channel)
        with self.assertRaises(ValueError):
            prepare(self.root, self.root / "other", self.rev,
                    "stable" if self.channel == "preview" else "preview", "v" + self.version)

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
