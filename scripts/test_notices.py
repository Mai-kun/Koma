"""Verify the offline provenance and integrity of supplemental license texts."""

import hashlib
import json
from pathlib import Path
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import notices


class NoticeTests(unittest.TestCase):
    def test_supplements_match_locked_versions_and_cover_all_texts(self):
        packages = tomllib.loads((notices.ROOT / "Cargo.lock").read_text("utf-8"))["package"]
        keys = {p["name"] + "@" + p["version"] for p in packages}
        seen = set()
        for key, source in notices.SOURCES["crates"].items():
            self.assertIn(key, keys)
            self.assertRegex(source["revision"], r"^[a-f0-9]{40}$")
            for label, data in notices.pinned_texts(source["texts"]):
                self.assertTrue(data.decode().strip(), label)
                seen.add(hashlib.sha256(data).hexdigest())
        for entries in notices.SOURCES["native"].values():
            for url, data in notices.pinned_texts(entries):
                self.assertRegex(url, r"^https://raw\.githubusercontent\.com/.+/[a-f0-9]{40}/")
                self.assertTrue(data.decode().strip())
                seen.add(hashlib.sha256(data).hexdigest())
        runtime = json.loads((notices.ROOT / "scripts/runtime-notices.json").read_bytes())
        for _, data in notices.pinned_texts(runtime):
            self.assertTrue(data.strip())
            seen.add(hashlib.sha256(data).hexdigest())
        codecs = json.loads((notices.ROOT / "scripts/codec-sources.json").read_bytes())
        for row in codecs.values():
            for _, data in notices.pinned_texts(row.get("upstream_notices", {})):
                self.assertTrue(data.strip())
                seen.add(hashlib.sha256(data).hexdigest())
        self.assertEqual(seen, {p.stem for p in notices.NOTICES.glob("*.txt")})

    def test_cannot_reuse_texts_for_different_versions_or_commits(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp)
            vcs = path / ".cargo_vcs_info.json"
            vcs.write_text(json.dumps({"git": {"sha1": "0" * 40}}))
            self.assertEqual(notices.supplemental_crate_texts("lofty", "99.0.0", path), [])
            with self.assertRaisesRegex(ValueError, "source revision"):
                notices.supplemental_crate_texts("lofty", "0.25.5", path)
            source = notices.SOURCES["crates"]["lofty@0.25.5"]
            vcs.write_text(json.dumps({"git": {"sha1": source["revision"]}}))
            texts = dict(notices.supplemental_crate_texts("lofty", "0.25.5", path))
            url = f"https://raw.githubusercontent.com/Serial-ATA/lofty-rs/{source['revision']}"
            self.assertIn(b"Copyright (c) 2020 Serial", texts[url + "/LICENSE-MIT"])
            self.assertIn(b"Apache License", texts[url + "/LICENSE-APACHE"])

    def test_tamper_or_invalid_reference_rejected(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(notices, "NOTICES", Path(temp)):
            digest = hashlib.sha256(b"expected").hexdigest()
            Path(temp, digest + ".txt").write_bytes(b"replaced")
            for value in (digest, "../outside"):
                with self.assertRaisesRegex(ValueError, "digest"):
                    list(notices.pinned_texts({"COPYING": value}))
