"""Source regression for export footer clipping at large UI scales.

Native 540x560/125-150% rendering and mouse/keyboard checks remain required.
"""
from pathlib import Path
import unittest


class ExportLayoutTest(unittest.TestCase):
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
