"""Source regression for export footer clipping at large UI scales.

Native 540x560/125-150% rendering and mouse/keyboard checks remain required.
"""
from pathlib import Path
import unittest


class ExportLayoutTest(unittest.TestCase):
    def test_scroll_extent_uses_preferred_height_at_the_actual_viewport_width(self):
        source = (Path(__file__).resolve().parents[1] / "ui/video_export.slint").read_text(encoding="utf-8")
        body = source.split("body-scroll := ScrollView {", 1)[1].split("footer := VerticalLayout {", 1)[0]
        # Slint 1.18.1 defaults to the direct layout minimum height, which
        # stops short of the bottom track rows in the wrapped narrow form.
        self.assertIn("content-width: self.visible-width;", body)
        self.assertIn("content-height: max(self.visible-height, body.preferred-height);", body)
        self.assertIn("body := VerticalLayout {", body)
        self.assertIn("padding-bottom: Design.gap;", body)
        self.assertIn("if root.editing: Draft {}", body)

    def test_footer_is_anchored_independently_of_wrapped_scrollable_draft(self):
        source = (Path(__file__).resolve().parents[1] / "ui/video_export.slint").read_text(encoding="utf-8")
        draft, dialog = source.split("component Draft inherits VerticalLayout", 1)[1].split("export component VideoExportDialog", 1)
        self.assertNotIn("ScrollView {", draft, "nested manual scroll cannot constrain the entire Draft")
        body, footer = dialog.split("body-scroll := ScrollView {", 1)[1].split("footer := VerticalLayout {", 1)
        self.assertIn("height: max(0px, footer.y - self.y - 10px);", body)
        self.assertIn("if root.editing: Draft {}", body)
        self.assertNotIn("ExportPanel.submit()", body)
        self.assertIn("y: parent.height - 16px - self.height;", footer)
        self.assertIn('label: "Экспорт";', footer)
        self.assertIn("enabled: ExportPanel.can-start;", footer)
        self.assertIn("clicked => ExportPanel.submit();", footer)
        self.assertIn("ExportPanel.pick(0)", footer)
        self.assertIn("ExportPanel.cancel()", footer)
        self.assertIn("ExportPanel.reveal()", footer)


if __name__ == "__main__":
    unittest.main()
