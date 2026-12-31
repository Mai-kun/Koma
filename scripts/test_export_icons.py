"""Regression for font-dependent export disclosure glyphs (source only)."""
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]
ICON = 'icons/chevron-down.svg'


class ExportIconTest(unittest.TestCase):
    def test_disclosure_uses_bundled_vector_assets(self):
        for file in ("themed_choice.slint", "video_export.slint"):
            with self.subTest(file=file):
                source = (ROOT / "ui" / file).read_text(encoding="utf-8")
                for glyph in ("\u2304", "\u25be", "\u25b4"):
                    self.assertNotIn(glyph, source)
                self.assertIn(f'@image-url("{ICON}")', source)
        self.assertTrue((ROOT / "ui" / ICON).is_file())


if __name__ == "__main__":
    unittest.main()
