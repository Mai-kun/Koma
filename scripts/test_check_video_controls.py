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
