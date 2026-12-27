"""Lightweight distribution invariants independent of a native build."""
import hashlib
from pathlib import Path
import tempfile
import unittest
import zipfile

from portable import archive, extensions
from runtime_pe import imports


class PortableTests(unittest.TestCase):
    def test_shell_types(self):
        rows = extensions().decode().splitlines()
        groups = dict(row.split(":")[::-1] for row in rows)
        self.assertEqual(len(groups), len(rows))
        self.assertEqual(groups["png"], "image")
        self.assertEqual(groups["mp3"], "audio")
        self.assertEqual(groups["mp4"], "video")
        self.assertTrue({"dll", "exe", "url", "lnk", "cmd"}.isdisjoint(groups))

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
