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

    def test_video_export_and_trim_use_accessible_vector_pills(self):
        source = (ROOT / "ui/video_tools.slint").read_text(encoding="utf-8")
        pill = source.split("component VideoPillButton inherits Rectangle", 1)[1].split("component VideoSep", 1)[0]
        export = source.split("btn-export := VideoPillButton {", 1)[1].split("btn-trim :=", 1)[0]
        trim = source.split("btn-trim := VideoPillButton {", 1)[1].split("btn-zoom :=", 1)[0]
        zoom = source.split("btn-zoom := VideoPillButton {", 1)[1].split("VideoSep {}", 1)[0]
        for button, icon, callback in (
            (export, "export.svg", "export-video"),
            (trim, "scissors.svg", "toggle-trim"),
        ):
            self.assertIn(f'icon: @image-url("icons/{icon}");', button)
            self.assertIn("show-icon: true;", button)
            self.assertIn(f"clicked => root.{callback}();", button)
            self.assertTrue((ROOT / "ui/icons" / icon).is_file())
        self.assertIn("highlight: root.export-highlight;", export)
        self.assertIn('Shortcuts.tip(', export)
        self.assertIn("Export video", export)
        self.assertIn("active: root.trim-active;", trim)
        self.assertIn("enabled: root.trim-available;", trim)
        self.assertIn("Hide trim handles", trim)
        self.assertIn("Show trim handles", trim)
        self.assertIn('label: root.zoom-percent + "%";', zoom)
        self.assertNotIn("show-icon:", zoom)
        # Existing pill mouse, keyboard, accessibility and highlighted contrast
        # stay shared. Icon scales via Design, never reduces the hit target.
        for term in (
            "width: root.show-icon ? 38px : Math.max(38px, pill-text.preferred-width + 18px);",
            "height: 36px;",
            "if root.show-icon: Image {",
            "min(Design.icon, min(parent.width, parent.height) - 8px)",
            "visible: !root.show-icon;",
            "accessible-label: root.tooltip",
            "accessible-enabled: root.enabled;",
            "enabled: root.enabled && !Shortcuts.recording;",
            'ev.text == Key.Return || ev.text == " "',
            "root.highlight ? #10192b",
            "!root.enabled ? #939db3",
        ):
            self.assertIn(term, pill)
        main = (ROOT / "ui/main.slint").read_text(encoding="utf-8")
        self.assertIn("export-video => ExportPanel.open-panel();", main)
        self.assertIn("toggle-trim => root.video-trim-toggle();", main)


if __name__ == "__main__":
    unittest.main()
