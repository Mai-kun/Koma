"""Lightweight distribution invariants independent of a native build."""
import hashlib
from pathlib import Path
import tempfile
import unittest
import zipfile

from portable import archive, extensions
from runtime_pe import imports


class PortableTests(unittest.TestCase):
    def test_clearance_is_bound_to_protected_release(self):
        import os
        from unittest.mock import patch
        from portable import public_candidate
        rev = "a" * 40
        with patch.dict(os.environ, {}, clear=True):
            self.assertFalse(public_candidate(rev, "1.2.3"))
            os.environ.update(GITHUB_REPOSITORY="Mai-kun/Koma", GITHUB_REF="refs/tags/v1.2.3",
                              GITHUB_REF_PROTECTED="true", GITHUB_ACTIONS="true",
                              GITHUB_SHA=rev, KOMA_CLEARED_REVISION=rev)
            self.assertTrue(public_candidate(rev, "1.2.3"))
            for key in list(os.environ):
                with self.subTest(key=key), patch.dict(os.environ, {key: "wrong"}):
                    with self.assertRaises(ValueError):
                        public_candidate(rev, "1.2.3")

    def test_shell_types(self):
        rows = extensions().decode().splitlines()
        self.assertEqual(rows, sorted(rows))
        groups = dict(row.split(":")[::-1] for row in rows)
        self.assertEqual(len(groups), len(rows))
        for kind, members in (
            ("image", "png jpg jpeg jfif jpe ff farbfeld jxl gif apng tga ico tif tiff avif heic heif pbm pnm"),
            ("audio", "mp3 aif aiff m4a alac ac3 eac3 aifc m4b mka weba wave"),
            ("video", "mp4 m4v mpg mpeg asf mts m2t"),
        ):
            for ext in members.split():
                self.assertEqual(groups[ext], kind)
        self.assertTrue({"dll", "exe", "url", "lnk", "cmd", "m3u", "m3u8"}.isdisjoint(groups))

    def test_registration_matches_documented_inventory(self):
        source = Path(__file__).resolve().parents[1] / "docs/FORMATS.md"
        table = source.read_text("utf8").split("| Extensions |", 1)[1].split("\n\n", 1)[0]
        documented = [ext for line in table.splitlines()[2:]
                      for ext in line.split("|")[1].split()]
        generated = [row.split(":")[1] for row in extensions().decode().splitlines()]
        self.assertCountEqual(generated, documented)

    def test_archive_cannot_overwrite_and_uses_stable_order(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp, "portable.zip")
            files = {"Koma/README.txt": b"a", "Koma/BUILD-INFO.json": b"{}"}
            revision = "a" * 40
            archive(path, files, revision)
            before = hashlib.sha256(path.read_bytes()).digest()
            with self.assertRaises(FileExistsError):
                archive(path, {"other": b"unexpected"}, revision)
            self.assertEqual(before, hashlib.sha256(path.read_bytes()).digest())
            with zipfile.ZipFile(path) as z:
                self.assertEqual(z.namelist(), sorted(files))
                self.assertEqual(revision.encode(), z.comment)
                self.assertEqual(files, {n: z.read(n) for n in z.namelist()})

    def test_non_pe_rejected(self):
        with self.assertRaises(ValueError):
            imports(bytes(512))
