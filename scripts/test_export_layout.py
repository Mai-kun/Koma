"""Source regression for export footer clipping at large UI scales.

Native 540x560/125-150% rendering and mouse/keyboard checks remain required.
"""
from pathlib import Path
import unittest
from collections import Counter
import re


class ExportLayoutTest(unittest.TestCase):
    def test_toolbar_checkbox_resynchronizes_after_user_toggle(self):
        source = (Path(__file__).resolve().parents[1] / "ui/settings.slint").read_text(encoding="utf-8")
        group = source.split("component ToolbarGroup inherits VerticalLayout", 1)[1].split("component ToolbarCustomization", 1)[0]
        # Slint CheckBox sets its checked property on click, removing a
        # one-way binding. A reset must still project Rust's authoritative
        # value into the same live widget without switching tabs or reopening.
        self.assertIn("toggle-box := CheckBox {", group)
        self.assertIn("checked: root.checked;", group)
        self.assertRegex(group, r"changed checked\s*=>\s*\{\s*toggle-box\.checked\s*=\s*root\.checked;\s*\}")
        self.assertIn("toggled => Options.toolbar-group(root.group, self.checked);", group)

    def test_top_level_focus_router_does_not_consume_first_modal_press(self):
        source = (Path(__file__).resolve().parents[1] / "ui/main.slint").read_text(encoding="utf-8")
        router = source.split("app-keys := FocusScope {", 1)[1]
        guard = re.search(r"focus-on-click:\s*([^;]+);", router)
        self.assertIsNotNone(guard)
        # Slint 1.18.1 accepts a mouse press when a FocusScope with
        # focus-on-click enabled lacks focus. Keep it disabled while these
        # four panels own focus, but preserve ordinary player click focus.
        clauses = {part.strip() for part in guard.group(1).split("&&")}
        self.assertEqual(clauses, {"!root.settings-open", "!root.export-modal",
                                   "!root.saved-lists-open", "!root.collection-open"})

    def test_scroll_extent_uses_preferred_height_at_the_actual_viewport_width(self):
        source = (Path(__file__).resolve().parents[1] / "ui/video_export.slint").read_text(encoding="utf-8")
        body = source.split("body-scroll := ScrollView {", 1)[1].split("footer := VerticalLayout {", 1)[0]
        # Slint 1.18.1 defaults to the direct layout minimum height, which
        # stops short of the bottom track rows in the wrapped narrow form.
        self.assertIn("content-width: self.visible-width;", body)
        self.assertIn("? draft.measured-height + Design.gap : body.preferred-height);", body)
        self.assertIn("body := VerticalLayout {", body)
        self.assertIn("padding-bottom: Design.gap;", body)
        self.assertIn("draft := Draft {", body)
        self.assertIn("visible: root.editing;", body)

    def test_editing_extent_is_independent_of_nested_layout_preferred_height(self):
        source = (Path(__file__).resolve().parents[1] / "ui/video_export.slint").read_text(encoding="utf-8")
        self.assertIn("component Draft inherits Rectangle", source)
        draft = source.split("component Draft inherits Rectangle", 1)[1].split("export component VideoExportDialog", 1)[0]
        self.assertIn("fixed-row-count * Design.menu-row", draft)
        self.assertIn("hint-meter.preferred-height", draft)
        self.assertIn("width: root.measure-width;", draft)
        self.assertIn("root.visible-hints", draft)
        self.assertIn("ExportPanel.external-audio", draft)
        self.assertIn("ExportPanel.external-sub", draft)
        self.assertIn("ExportPanel.has-preset", draft)
        self.assertIn("ExportPanel.has-quality", draft)
        self.assertIn("draft.measured-height + Design.gap", source)
        self.assertIn("height: root.editing ? self.measured-height : 0px;", source)
        self.assertNotIn("component EncodeSettings inherits", source)
        self.assertNotIn("component Tracks inherits", source)
        # Direct fixed row declarations (one method row contains two buttons).
        rows = Counter(re.findall(r"^        (?:(if .+): )?(?:Action|Row|HorizontalLayout|CheckBox) \{", draft, re.MULTILINE))
        self.assertEqual(rows, Counter({
            "": 1,
            "if ExportPanel.manual": 4,
            "if ExportPanel.manual && ExportPanel.advanced": 4,
            "if ExportPanel.manual && ExportPanel.advanced && (ExportPanel.has-preset)": 1,
            "if ExportPanel.manual && (ExportPanel.external-audio)": 1,
            "if ExportPanel.manual && (ExportPanel.advanced && ExportPanel.audio > 0)": 1,
            "if ExportPanel.manual && (ExportPanel.external-sub)": 1,
            "if ExportPanel.manual && (ExportPanel.advanced && ExportPanel.sub > 0)": 1,
            "if ExportPanel.manual && (!ExportPanel.advanced)": 1,
        }))
        # All six actual helper strings are shared by the same measured text.
        for name in ("method", "quality", "size", "speed", "shift", "chapters"):
            self.assertIn(f"self.{name}-hint", draft)
            self.assertIn(f"text: root.{name}-hint;", draft)
        self.assertIn('self.interval-hint + "\\n"', draft)

    def test_footer_is_anchored_independently_of_wrapped_scrollable_draft(self):
        source = (Path(__file__).resolve().parents[1] / "ui/video_export.slint").read_text(encoding="utf-8")
        draft, dialog = source.split("component Draft inherits Rectangle", 1)[1].split("export component VideoExportDialog", 1)
        self.assertNotIn("ScrollView {", draft, "nested manual scroll cannot constrain the entire Draft")
        body, footer = dialog.split("body-scroll := ScrollView {", 1)[1].split("footer := VerticalLayout {", 1)
        self.assertIn("height: max(0px, footer.y - self.y - 10px);", body)
        self.assertIn("draft := Draft {", body)
        self.assertIn("visible: root.editing;", body)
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
