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
        self.assertIn("ExportPanel.external-track-count", draft)
        self.assertIn("self.cards-height", draft)
        self.assertIn("self.card-count", draft)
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
            "if root.manual": 5,
            "if root.advanced": 4,
            "if root.advanced && ExportPanel.has-preset": 1,
            "if root.advanced && ExportPanel.hdr10-available": 1,
        }))
        self.assertIn("fixed-row-count: 1 + (self.manual ? 5 : 0)", draft)
        # Every actual wrapping hint participates in one actual-width meter.
        for name in ("method", "quality", "size", "speed", "hdr", "empty-audio", "empty-subtitles", "tracks"):
            self.assertIn(f"self.{name}-hint", draft)
            self.assertIn(f"text: root.{name}-hint;", draft)
        self.assertIn('self.interval-hint + "\\n"', draft)
        hints = Counter(re.findall(r"^        (if .+): Hint \{", draft, re.MULTILINE))
        self.assertEqual(hints, Counter({
            "if !root.manual": 1,
            "if root.manual": 2,
            "if root.advanced": 2,
            "if root.advanced && ExportPanel.has-quality": 1,
            "if root.advanced && !ExportPanel.hdr10-available": 1,
            "if root.audio-empty": 1,
            "if root.subtitles-empty": 1,
        }))

    def test_ordered_cards_measure_each_real_row_and_external_chooser(self):
        root = Path(__file__).resolve().parents[1]
        source = (root / "ui/video_export.slint").read_text(encoding="utf-8")
        draft = source.split("component Draft inherits Rectangle", 1)[1].split("export component VideoExportDialog", 1)[0]
        card = source.split("component TrackCard inherits Rectangle", 1)[1].split("component ProgressBar", 1)[0]
        # Each audio/subtitle card is header + source + offset + bitrate/mode,
        # plus optional file chooser and one separator. Every row is fixed.
        rows = Counter(re.findall(r"^        (?:(if .+): )?(?:Row|HorizontalLayout|ThemedChoice) \{", card, re.MULTILINE))
        self.assertEqual(rows, Counter({"": 3, "if root.track-row.external": 1,
                                       "if root.kind == 0": 1, "if root.kind == 1": 1}))
        self.assertIn("Rectangle { height: 1px; background: Design.line; }", card)
        self.assertIn("height: parent.height;", card)
        self.assertIn("spacing: root.row-gap;", card)
        self.assertIn("card-extra-height: Design.menu-row + self.card-gap;", draft)
        self.assertIn("card-base-height: 4 * self.card-extra-height + 1px;", draft)
        self.assertIn("self.card-count * self.card-base-height", draft)
        self.assertIn("(self.manual ? ExportPanel.external-track-count : 0) * self.card-extra-height", draft)
        self.assertEqual(draft.count("height: root.card-base-height + (row.external ? root.card-extra-height : 0px);"), 2)
        self.assertIn("self.visible-audio-rows.length + self.visible-subtitle-rows.length", draft)
        self.assertIn("visible-audio-rows: self.manual ? ExportPanel.audio-rows : [];", draft)
        self.assertIn("visible-subtitle-rows: self.manual ? ExportPanel.subtitle-rows : [];", draft)
        self.assertIn("for row[idx] in root.visible-audio-rows: TrackCard", draft)
        self.assertIn("for row[idx] in root.visible-subtitle-rows: TrackCard", draft)
        self.assertIn("ExportPanel.manual-toggle()", draft)
        self.assertIn("disclosure: true;", draft)
        self.assertIn('@image-url("icons/chevron-down.svg")', source)
        # Rust's authoritative count includes unpicked external rows and only
        # replaces the projected model on structural/discrete edits.
        controller = (root / "src/export_ui.rs").read_text(encoding="utf-8")
        self.assertIn("external: self.source == external_choice", controller)
        self.assertIn(".filter(|row| row.source == external_choice)", controller)
        self.assertIn("p.set_external_track_count(", controller)
        self.assertIn("self.audio_rows.external_count(audio_external)", controller)
        self.assertIn("self.subtitle_rows.external_count(subtitle_external)", controller)
        self.assertIn('if !matches!(op, "offset" | "kbps")', controller)
        # A long ordered list is simply many fixed-height cards; no estimates
        # based on aggregate implicit layout height, even at 16 external rows.
        self.assertNotIn("preferred-height", card)
        self.assertIn("in property <ExportTrackRow> track-row;", card)
        self.assertNotIn("in property <ExportTrackRow> row;", card)
        self.assertEqual(draft.count("track-row: row;"), 2)

    def test_effective_codec_is_shared_by_auto_manual_and_summary(self):
        root = Path(__file__).resolve().parents[1]
        ui = (root / "ui/video_export.slint").read_text(encoding="utf-8")
        controller = (root / "src/export_ui.rs").read_text(encoding="utf-8")
        # Show the same effective route in the measured manual hint, compact
        # Auto and the summary before submitting; don't add an unmeasured row.
        manual_hint = ui.split("property <string> method-hint:", 1)[1].split(";\n", 1)[0]
        self.assertIn("ExportPanel.method-label", manual_hint)
        self.assertIn("self.manual ? self.method-hint : ExportPanel.method-label", ui)
        self.assertIn("text: ExportPanel.method-label;", ui)
        route = controller.split("fn planned_route(", 1)[1].split("\nfn ", 1)[0]
        self.assertIn("req.container.transcode_audio_codec()", route)
        self.assertIn("req.encoding.is_none()", route)
        self.assertIn("req.audio.is_empty()", route)
        self.assertIn("req.soft_count()", route)
        refresh = controller.split("fn refresh(", 1)[1].split("\n    fn start(", 1)[0]
        self.assertIn("let route = planned_route(&req, &d.audio)?;", refresh)
        self.assertLess(refresh.index("d.auto_request(ui, self, caps)?"), refresh.index("planned_route(&req"))
        self.assertLess(refresh.index("p.set_method_label(Default::default());"), refresh.index("planned_route(&req"))
        self.assertIn("let mut summary = vec![route,", refresh)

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
