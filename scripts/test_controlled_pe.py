"""Verify offline PE provenance and the separation between CLI and playback."""

import hashlib
import io
import json
from pathlib import Path
import struct
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import runtime_pe as pe
from controlled_native import recipe_digest


def image(normal="", delayed=""):
    """Minimal PE32+ fixture with space for one import of each kind."""
    data = bytearray(1024)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 0x3C, 64)
    struct.pack_into("<4sHH12xH2xH", data, 64, b"PE\0\0", 0x8664, 1, 240, 0x20B)
    optional = 64 + 24
    struct.pack_into("<I", data, optional + 108, 16)
    struct.pack_into("<III", data, optional + 240 + 12, 512, 512, 512)
    for name, index, stride, field, rva in (
        (normal, 1, 20, 12, 512), (delayed, 13, 32, 4, 768),
    ):
        if name:
            struct.pack_into("<II", data, optional + 112 + index * 8, rva, stride * 2)
            data[rva] = 1
            struct.pack_into("<I", data, rva + field, rva + 100)
            data[rva + 100:rva + 100 + len(name)] = name.encode("ascii")
    return bytes(data)


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


class ControlledPeTests(unittest.TestCase):
    def setUp(self):
        self.prefix = Path(self.enterContext(tempfile.TemporaryDirectory()))
        cache = self.prefix / "packages"
        cache.mkdir()
        self.exe = self.prefix / "Koma.exe"
        self.exe.write_bytes(image("AVCODEC-62.DLL", "libplacebo-387.dll"))
        images = {
            "ffmpeg/bin/avcodec-62.dll": image("libdav1d-7.dll"),
            pe.PLACEBO: image("liblcms2-2.dll"),
            "tools/bin/ffmpeg.exe": image("avcodec-62.dll"),
            "tools/bin/ffprobe.exe": image("avcodec-62.dll", "avformat-62.dll"),
            "tools/bin/avcodec-62.dll": image("libdav1d-7.dll", "kernel32.dll"),
            "tools/bin/avformat-62.dll": image(),
        }
        self.record = dict(recipe_sha256=recipe_digest(), built={})
        for key, data in images.items():
            path = self.prefix / key
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            self.record["built"][key] = digest(path)
        self.marker = self.prefix / "controlled.json"
        self.marker.write_text(json.dumps(self.record))

        def package(name, key):
            data = image("kernel32.dll")
            (self.prefix / key).write_bytes(data)
            with tarfile.open(cache / name, "w:zst") as archive:
                entry = tarfile.TarInfo(key)
                entry.size = len(data)
                archive.addfile(entry, io.BytesIO(data))
            return dict(url=pe.UCRT + name, sha256=digest(cache / name))

        def source(name):
            (cache / name).write_bytes(name.encode())
            return dict(url="https://example.invalid/" + name, sha256=digest(cache / name))

        self.locks = {
            "controlled-packages.json": {
                "ffmpeg": source("ff-source"),
                "dav1d": package("dav1d.pkg.tar.zst", "ucrt64/bin/libdav1d-7.dll"),
            },
            "msvc-packages.json": {"ucrt64": {
                "lcms.pkg.tar.zst": package("lcms.pkg.tar.zst", "ucrt64/bin/liblcms2-2.dll")["sha256"],
            }},
            "placebo-sources.json": {"sources": {"libplacebo": source("pl-source")}},
        }
        self.enterContext(patch.object(pe, "pins", side_effect=self.locks.__getitem__))

    def test_separate_closures_include_delayed_and_shared_imports(self):
        audit = pe.combined_inventory(self.exe, self.prefix)
        tools = audit.pop("tools")
        self.assertEqual(audit, pe.inventory(self.exe, self.prefix))
        self.assertEqual(tools, pe.tools_inventory(self.prefix))
        self.assertEqual(tools["system"], ["kernel32.dll"])
        self.assertEqual({f["source"]: f.get("archive") for f in audit["files"]}, {
            None: None, pe.PLACEBO: "pl-source", "ffmpeg/bin/avcodec-62.dll": "ff-source",
            "ucrt64/bin/libdav1d-7.dll": "dav1d.pkg.tar.zst",
            "ucrt64/bin/liblcms2-2.dll": "lcms.pkg.tar.zst",
        })
        self.assertCountEqual([f["source"] for f in tools["files"]], [
            "tools/bin/ffmpeg.exe", "tools/bin/ffprobe.exe", "tools/bin/avcodec-62.dll",
            "tools/bin/avformat-62.dll", "ucrt64/bin/libdav1d-7.dll",
        ])
        for item in tools["files"]:
            self.assertTrue(item["url"].endswith("/" + item["archive"]))
            self.assertEqual(item["archive_sha256"], digest(self.prefix / "packages" / item["archive"]))

    def test_cli_cannot_fall_back_to_playback(self):
        (self.prefix / "tools/bin/avcodec-62.dll").unlink()
        with self.assertRaisesRegex(ValueError, "Unresolved dependency avcodec"):
            pe.tools_inventory(self.prefix)

    def test_playback_cannot_fall_back_to_cli(self):
        (self.prefix / "ffmpeg/bin/avcodec-62.dll").unlink()
        with self.assertRaisesRegex(ValueError, "Unresolved dependency avcodec"):
            pe.inventory(self.exe, self.prefix)

    def test_ambiguous_staged_dll_fails(self):
        (self.prefix / "ucrt64/bin/avcodec-62.dll").write_bytes(image())
        with self.assertRaisesRegex(ValueError, "Ambiguous DLL avcodec"):
            pe.tools_inventory(self.prefix)

    def test_changed_binary_or_source_fails(self):
        for path in [*self.record["built"], "ucrt64/bin/libdav1d-7.dll", "ucrt64/bin/liblcms2-2.dll",
                     "packages/ff-source", "packages/pl-source", "packages/dav1d.pkg.tar.zst"]:
            with self.subTest(path=path):
                file = self.prefix / path
                original = file.read_bytes()
                file.write_bytes(original + b"changed")
                with self.assertRaisesRegex(ValueError, "differs from|Bad archive digest"):
                    pe.combined_inventory(self.exe, self.prefix)
                file.write_bytes(original)

    def test_recipe_and_built_paths_fail_closed(self):
        for change in (dict(recipe_sha256="b" * 64), dict(built={}),
                       dict(built=self.record["built"] | {"../bad.dll": "a" * 64}),
                       dict(built=self.record["built"] | {"ucrt64/bin/libdav1d-7.dll": "a" * 64})):
            self.marker.write_text(json.dumps(self.record | change))
            with self.assertRaises(ValueError):
                pe.inventory(self.exe, self.prefix)

    def test_legacy_prefix_does_not_bundle_cli(self):
        self.marker.unlink()
        with self.assertRaisesRegex(ValueError, "controlled build"):
            pe.tools_inventory(self.prefix)
        self.exe.write_bytes(image("avcodec-62.dll"))
        path = self.prefix / "ffmpeg/bin/avcodec-62.dll"
        path.write_bytes(image())
        archive = self.prefix / "packages/dev.zip"
        with zipfile.ZipFile(archive, "w") as package:
            package.write(path, "dev/bin/avcodec-62.dll")
        self.locks["msvc-packages.json"]["ffmpeg"] = dict(
            url="https://example.invalid/dev.zip", sha256=digest(archive))
        audit = pe.combined_inventory(self.exe, self.prefix)
        self.assertNotIn("tools", audit)
        self.assertEqual(audit["files"][1]["archive"], "dev.zip")
