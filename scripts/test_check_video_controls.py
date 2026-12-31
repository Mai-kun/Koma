import unittest
from pathlib import Path

from check_video_controls import STEPS, verify


class VideoControlsTest(unittest.TestCase):
    def test_trim_grip_band_and_seek_area_have_disjoint_vertical_bounds(self):
        # Slint centers a shorter Rectangle when y is implicit. The trim
        # band must start at zero and end exactly where the seek area starts;
        # otherwise the later seek TouchArea intercepts visible grip pixels.
        hud = (Path(__file__).resolve().parents[1] / "ui" / "hud.slint").read_text(encoding="utf-8")
        band = hud.split("trim-band := Rectangle {", 1)[1].split("for grip in", 1)[0]
        seek = hud.split("timeline-ta := TouchArea {", 1)[1].split("pointer-event(ev)", 1)[0]
        self.assertRegex(band, r"(?m)^\s*y:\s*0px\s*;")
        self.assertRegex(band, r"(?m)^\s*height:\s*root\.grip-band\s*;")
        self.assertRegex(seek, r"(?m)^\s*y:\s*root\.grip-band\s*;")

    def test_crop_controls_use_clear_dock_regions_not_fixed_overlay(self):
        # Source-level contract: the toolbar's blocker and scroll area must
        # stay outside the resize hit bands, even when no letterbox fits.
        ui = Path(__file__).resolve().parents[1] / "ui"
        crop = (ui / "video_tools.slint").read_text(encoding="utf-8").split(
            "export component VideoCropOverlay", 1)[1]
        self.assertIn("crop-bar := Rectangle {", crop, "missing collision-aware crop control dock")
        bar = crop.split("crop-bar := Rectangle {", 1)[1].split("Flickable {", 1)[0]
        for invariant in (
            "min(18px, root.rw / 4)", "min(18px, root.rh / 4)",
            "min(root.img-y * 1px + root.img-h * 1px, root.ry + root.rh + self.hit-y) + 4px",
            "max(root.img-y * 1px, root.ry - self.hit-y) - 4px",
            "root.rx + self.hit-x + 4px", "root.rx + root.rw - self.hit-x - 4px",
            "root.ry + self.hit-y + 4px", "root.ry + root.rh - self.hit-y - 4px",
            "self.below-y + self.height <= limit", "min(limit, self.above-bottom) - self.height >= root.dock-top",
            "min(limit, self.inside-bottom) - self.inside-top >= self.height",
            "self.inside-right - self.inside-left >= self.usable-width",
            "self.left-width >= self.usable-width", "self.right-width >= self.usable-width",
            "visible: self.zone != 0;", "clip: true;", "width: min(crop-controls.preferred-width, self.slot-width);",
        ):
            self.assertIn(invariant, bar)
        self.assertNotIn("animate y", bar)
        self.assertIn("pub const CROP_HIT_PX: f32 = 18.0;", (ui.parent / "src" / "video_tools.rs").read_text(encoding="utf-8"))

    def test_crop_cursor_classification_is_bound_to_current_hover_position(self):
        # Slint reads mouse_cursor in its input filter after updating mouse-x/y.
        # TouchArea.moved only runs with a grab, so imperative hover updates
        # there cannot classify normal unpressed pointer movement.
        ui = Path(__file__).resolve().parents[1] / "ui"
        crop = (ui / "video_tools.slint").read_text(encoding="utf-8").split(
            "export component VideoCropOverlay", 1)[1]
        touch = crop.split("crop-ta := TouchArea {", 1)[1].split("scroll-event(ev)", 1)[0]
        self.assertRegex(touch, r"property <int> hover-code:\s*self\.has-hover && self\.enabled\s*\? root\.hit-test\(self\.mouse-x / 1px, self\.mouse-y / 1px\) : 0;")
        self.assertIn("pure callback hit-test(float,float) -> int;", crop)
        self.assertIn("pure callback video-crop-hit(float,float) -> int;", (ui / "main.slint").read_text(encoding="utf-8"))
        self.assertIn("self.dragging ? self.drag-code : self.hover-code", touch)
        self.assertNotIn("self.hover-code =", touch)

    def test_crop_dock_reference_geometry_at_narrow_and_full_bleed_sizes(self):
        # Numeric reference for the source contract above, not a native input
        # simulation. Actual Slint raster and grip drag checks are separate.
        def place(w, h, source, selection, top, preferred):
            ix, iy, ir, ib = source
            x, y, r, b = selection
            hx, hy = min(18, (r - x) / 4), min(18, (b - y) / 4)
            below = max(top, min(ib, b + hy) + 4)
            above = max(iy, y - hy) - 4
            il, iright = max(8, x + hx + 4), min(w - 8, r - hx - 4)
            it, ibottom = max(top, y + hy + 4), b - hy - 4
            lw = max(0, max(ix, x - hx) - 12)
            rs = min(ir, r + hx) + 4
            rw = max(0, w - 8 - rs)
            for limit in (min(preferred, h - 8), h - 8):
                if below + 44 <= limit:
                    return "below", (8, below, w - 8, below + 44)
                if min(limit, above) - 44 >= top:
                    return "above", (8, min(limit, above) - 44, w - 8, min(limit, above))
                if iright - il >= 72 and min(limit, ibottom) - it >= 44:
                    return "inside", (il, min(limit, ibottom) - 44, iright, min(limit, ibottom))
                if limit - top >= 44 and max(lw, rw) >= 72:
                    return ("left", (8, limit - 44, 8 + lw, limit)) if lw >= rw else (
                        "right", (rs, limit - 44, w - 8, limit))
            return "none", None

        cases = []
        # Actual failed host client: source y=128..432, HUD starts y=496;
        # old toolbar y=400..444 crossed the bottom band. At 96 DPI, 125/150%
        # monitor scaling modeled by converting the same physical raster to DIP.
        for dpi in (1, 1.25, 1.5):
            w, h = 540 / dpi, 560 / dpi
            media = (0, 128 / dpi, w, 432 / dpi)
            cases.extend([(w, h, media, media, 8, h - 64, "below" if dpi == 1 else "above"),
                          (w, h, (0, 0, w, h), (0, 0, w, h), 8, h - 64, "inside"),
                          (w, h, media, (w / 2 - 8, h / 2 - 8, w / 2 + 8, h / 2 + 8), 8, h - 64, "below"),
                          (w, h, (0, 0, w, h), (w / 2 - 8, 0, w / 2 + 8, h), 8, h - 64, "left")])

        for w, h, media, selection, top, preferred, expected in cases:
            zone, bar = place(w, h, media, selection, top, preferred)
            with self.subTest(w=w, selection=selection):
                self.assertEqual(zone, expected)
                self.assertIsNotNone(bar)
                l, t, r, b = bar
                self.assertTrue(0 <= l < r <= w and 0 <= t < b <= h)
                x, y, sx, sy = selection
                hx, hy = min(18, (sx - x) / 4), min(18, (sy - y) / 4)
                bands = ((x - hx, y - hy, sx + hx, y + hy),
                         (x - hx, sy - hy, sx + hx, sy + hy),
                         (x - hx, y, x + hx, sy), (sx - hx, y, sx + hx, sy))
                for a, c, d, e in bands:
                    a, c, d, e = max(a, media[0]), max(c, media[1]), min(d, media[2]), min(e, media[3])
                    self.assertTrue(r <= a or l >= d or b <= c or t >= e, (bar, (a, c, d, e)))

    def setUp(self):
        self.pts = [4_960_000, 5_000_000, 5_040_000, 5_120_000, 5_200_000, 5_280_000,
                    5_360_000, 5_400_000]
        self.trace = ['backend="software" output_format=yuv420p']

        def draw(pts, serial):
            self.trace.append(f"video underlay pts_us={pts} clock_us={pts} dropped=0 serial={serial}")

        draw(500_000, 0)
        draw(0, 1)
        draw(5_000_000, 2)
        index = 1
        for serial, direction in enumerate(STEPS, 3):
            index += direction
            draw(self.pts[index], serial)
        anchor = self.pts[index]
        draw(anchor, serial + 1)
        draw(anchor + 720_000, serial + 1)
        end = anchor + 720_000
        def state(a, b, repeat):
            self.trace.append(f"video trim state start_us={a} end_us={b} duration_us=20000000 grips=true repeat={str(repeat).lower()}")
        state(anchor, end, False)
        draw(end + 400_000, serial + 1)
        state(anchor, end, True)
        for generation in range(serial + 2, serial + 6):
            self.trace.append(f"video trim seek target_us={anchor}")
            draw(anchor, generation)
        state(anchor, end, False)
        draw(end + 400_000, serial + 5)
        state(0, 20_000_000, False)

    def test_adjacent_frames_and_returns(self):
        self.assertEqual(verify("\n".join(self.trace), self.pts, False)["loops"], 3)

    def test_reject_skipped_step(self):
        self.trace[4] = self.trace[4].replace("4960000", "5000000")
        with self.assertRaisesRegex(RuntimeError, "adjacent"):
            verify("\n".join(self.trace), self.pts, False)

    def test_reject_loop_drift(self):
        i = next(i for i, line in enumerate(self.trace) if "video trim seek" in line)
        self.trace[i] = "video trim seek target_us=6000000"
        with self.assertRaisesRegex(RuntimeError, "Loop start moved"):
            verify("\n".join(self.trace), self.pts, False)

    def test_reject_loop_before_explicit_enable(self):
        i = next(i for i, line in enumerate(self.trace) if "repeat=false" in line)
        self.trace.insert(i + 1, "video trim seek target_us=5000000")
        with self.assertRaisesRegex(RuntimeError, "Repeat off"):
            verify("\n".join(self.trace), self.pts, False)

    def test_reject_reset_missing(self):
        self.trace.pop()
        with self.assertRaisesRegex(RuntimeError, "reset"):
            verify("\n".join(self.trace), self.pts, False)

    def test_reject_selection_lost_on_disable(self):
        del self.trace[-3]
        with self.assertRaisesRegex(RuntimeError, "retain selection"):
            verify("\n".join(self.trace), self.pts, False)

    def test_reject_fallback(self):
        with self.assertRaisesRegex(RuntimeError, "d3d11va"):
            verify("\n".join(self.trace), self.pts, True)

    def test_require_system_backend_and_nv12(self):
        self.trace[0] = 'backend="media-foundation" output_format=nv12'
        result = verify("\n".join(self.trace), self.pts, False, system=True)
        self.assertEqual(result["backend"], "media-foundation")
        for fallback in ('backend="d3d11va" output_format=nv12',
                         'backend="media-foundation" output_format=yuv420p'):
            with self.subTest(fallback=fallback), self.assertRaisesRegex(RuntimeError, "media-foundation"):
                verify("\n".join(self.trace + [fallback]), self.pts, False, system=True)
