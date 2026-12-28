"""Small offline fixtures for source selection, integrity and reproducibility."""

import hashlib
import io
import json
from pathlib import Path
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch
import zipfile

import corresponding_source as source


def digest(data):
    return hashlib.sha256(data).hexdigest()


class SourceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.lock = source.pins("controlled-packages.json")
        self.placebo = source.pins("placebo-sources.json")

    def test_signed_package_record_coverage(self):
        ucrt = source.pins("ucrt-sources.json")
        codecs = source.pins("codec-sources.json")
        self.assertEqual({name: row["binary_sha256"] for name, row in ucrt.items()},
                         source.pins("msvc-packages.json")["ucrt64"])
        self.assertEqual({name: row["binary_sha256"] for name, row in codecs.items()},
                         {source.basename(r["url"]): r["sha256"] for r in self.lock.values()
                          if r["url"].startswith(source.runtime_pe.UCRT)})
        for row in (ucrt | codecs).values():
            self.assertEqual(row["signer"], "5F944B027F7FE2091985AA2EFA11531AA0AA7F57")
            for key in ("source", "signature", "pkgbuild", "srcinfo", "buildinfo", "pkginfo"):
                self.assertRegex(row[key + "_sha256"], "^[0-9a-f]{64}$")
            self.assertRegex(row["recipe_url"], r"/[0-9a-f]{40}/[^/]+/PKGBUILD$")

    def test_selects_runtime_and_active_headers_only(self):
        def item(row):
            return dict(source="bin/test", archive=source.basename(row["url"]),
                        archive_sha256=row["sha256"])

        playback = [dict(source=None), item(self.lock["ffmpeg"]),
                    item(self.placebo["sources"]["libplacebo"]), item(self.lock["dav1d"])]
        pe = dict(files=playback)
        self.assertEqual(set(source.select_packages(pe, self.lock, self.placebo)),
                         {source.basename(self.lock["dav1d"]["url"])})
        tools = [item(self.lock[name]) for name in ("ffmpeg", "dav1d", "libvpx")]
        pe["tools"] = dict(files=tools)
        self.assertEqual(set(source.select_packages(pe, self.lock, self.placebo)),
                         {source.basename(self.lock[k]["url"])
                          for k in ("dav1d", "libvpx", "ffnvcodec-headers")})
        tools[-1]["archive_sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            source.select_packages(pe, self.lock, self.placebo)
        tools[-1]["archive"] = "unmapped"
        with self.assertRaisesRegex(ValueError, "No source"):
            source.select_packages(pe, self.lock, self.placebo)

    @unittest.skipUnless(sys.version_info >= (3, 14), "Python 3.14+ needed for MSYS2 tar.zst")
    def test_recipe_must_match_binary_buildinfo(self):
        path = self.root / "example.pkg.tar.zst"
        recipe = digest(b"recipe")
        info = f"pkgbase = example\npkgver = 1-1\npkgbuild_sha256sum = {recipe}\n".encode()
        with tarfile.open(path, "w:zst") as tar:
            for name, data in ((".BUILDINFO", info), (".PKGINFO", b"package")):
                member = tarfile.TarInfo(name)
                member.size = len(data)
                tar.addfile(member, io.BytesIO(data))
        row = dict(binary_sha256=source.checksum(path), buildinfo_sha256=digest(info),
                   pkginfo_sha256=digest(b"package"), pkgbuild_sha256=recipe,
                   pkgbase="example", pkgver="1-1")
        self.assertEqual(source.binary_metadata(path, row)[".BUILDINFO"], info)
        row["pkgbuild_sha256"] = "0" * 64
        with self.assertRaisesRegex(ValueError, "pkgbuild_sha256sum"):
            source.binary_metadata(path, row)
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            source.metadata(path, {".PKGINFO": recipe})

    def test_refuses_stale_or_missing_source_without_network(self):
        path = self.root / "lib.crate"
        path.write_bytes(b"other")
        with patch.object(source, "package", side_effect=AssertionError):
            with self.assertRaisesRegex(ValueError, "SHA-256"):
                source.resolve("https://example.org/lib.crate", digest(b"good"), [self.root], True)
            with self.assertRaisesRegex(FileNotFoundError, "offline"):
                source.resolve("https://example.org/missing", digest(b"good"), [self.root], True)

    def test_only_activated_locked_crates_are_collected(self):
        crate = self.root / "example-1.0.0.crate"
        crate.write_bytes(b"package")
        (self.root / "other-1.0.0.crate").write_bytes(b"unused")
        rows = [dict(name="example", version="1.0.0", digest=digest(b"package")),
                dict(name="winit", version="0", digest=None)]
        files = {}
        with patch.object(source.notices, "rust_inputs", return_value=rows):
            self.assertEqual(source.rust(files, self.root, True), {crate.name: digest(b"package")})
        self.assertEqual(list(files), ["rust/" + crate.name])

    def test_notices_must_cover_tools_and_match_license_digests(self):
        key = digest(b"license")
        (self.root / "licenses").mkdir()
        license_file = self.root / "licenses" / (key + ".txt")
        license_file.write_bytes(b"license")
        (self.root / "THIRD-PARTY-NOTICES.txt").write_text(f"   COPYING -> licenses/{key}.txt\n")
        exe = dict(name="ffprobe.exe", source="tools/bin/ffprobe.exe", sha256=digest(b"exe"))
        pe = dict(files=[], tools=dict(files=[exe]))
        sbom = self.root / "sbom.json"
        sbom.write_text(json.dumps(dict(components=[])))
        with self.assertRaisesRegex(ValueError, "ffprobe"):
            source.licenses({}, self.root, pe)
        hashes = [dict(alg="SHA-256", content=exe["sha256"])]
        sbom.write_text(json.dumps(dict(components=[dict(hashes=hashes)])))
        files = {}
        source.licenses(files, self.root, pe)
        self.assertEqual(files[f"notices/licenses/{key}.txt"], b"license")
        license_file.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            source.licenses({}, self.root, pe)

    def test_build_records_cannot_include_workstation_paths(self):
        path = self.root / "config.h"
        for value in (b"H:/prefix", b"C:\\Users\\someone", b"/c/project", b"/home/test"):
            path.write_bytes(value)
            with self.assertRaisesRegex(ValueError, "machine-local"):
                source.generated(path)
        path.write_bytes(b"--prefix=/koma/playback")
        self.assertEqual(source.generated(path), path.read_bytes())

    def test_zip_repeatability_and_changed_input(self):
        path = self.root / "test.crate"
        path.write_bytes(b"crate")
        files = {"rust/test.crate": (path, digest(b"crate")), "README.txt": b"fixture"}
        first, second = self.root / "one.zip", self.root / "two.zip"
        source.archive(first, files, "a" * 40)
        source.archive(second, dict(reversed(files.items())), "a" * 40)
        self.assertEqual(first.read_bytes(), second.read_bytes())
        with zipfile.ZipFile(first) as zipped:
            self.assertEqual(zipped.comment, b"a" * 40)
            self.assertIn(digest(b"crate") + "  rust/test.crate",
                          zipped.read("MANIFEST.sha256").decode())
        path.write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            source.archive(self.root / "bad.zip", files, "a" * 40)


if __name__ == "__main__":
    unittest.main()
