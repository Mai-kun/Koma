import unittest

from analyze_playback import analyze, validate_backend


def draw(pts, clock, drops, serial=0):
    return (f"2026-01-01T00:00:00.{clock:06d}Z TRACE koma_frame: video underlay "
            f"pts_us={pts} clock_us={clock} dropped={drops} serial={serial}\n")


class PlaybackTest(unittest.TestCase):
    def test_detects_repeating_intervals_from_monotonic_time(self):
        times = [0, 1000, 9000, 26000, 51000, 59000, 76000, 101000, 110000]
        log = "".join(draw(i, i, 0).rstrip() + f" elapsed_us={t}\n" for i, t in enumerate(times))
        stats = analyze(log, 1, 8)
        self.assertAlmostEqual(stats["lag3"], 1)
        self.assertEqual((stats["under_10ms"], stats["over_24ms"]), (2, 2))

    def test_hardware_rejects_mixed_and_fallback_paths(self):
        sw = 'backend="software" output_format=yuv420p'
        hw = 'backend="d3d11va" output_format=nv12'
        validate_backend(hw, "hw")
        for log in ("", sw, hw + "\n" + sw, "hw open timeout " + hw, " ERROR " + hw):
            with self.assertRaises(ValueError):
                validate_backend(log, "hw")

    def test_packaged_system_mode_is_distinct_and_strict(self):
        mf = 'backend="media-foundation" input_format=23 output_format=nv12 side_data=0'
        validate_backend(mf, "mf")
        for mode, log in (("mf", mf.replace("nv12", "p010le")), ("mf", ""),
                          ("mf", mf + '\nbackend="d3d11va" output_format=nv12'),
                          ("mf", " ERROR " + mf), ("hw", mf), ("sw", mf), ("typo", mf)):
            with self.subTest(mode=mode, log=log), self.assertRaises(ValueError):
                validate_backend(log, mode)

    def test_duplicates_and_late_drops_are_counted_separately(self):
        log = (draw(10, 10, 4) + draw(10, 20, 4)
               + "TRACE koma_frame: late replacement pts_us=20\n"
               + draw(30, 30, 5) + draw(40, 40, 5))
        stats = analyze(log, 20, 40)
        self.assertEqual(stats["startup_drops"], 4)
        self.assertEqual(stats["changed_pts"], 1)
        self.assertEqual(stats["repeats"], 1)
        self.assertEqual(stats["late_replacements"], 1)
        self.assertEqual(stats["drop_pct"], 50)

    def test_rejects_seek_or_incomplete_interval(self):
        log = draw(10, 10, 0) + draw(20, 20, 0)
        with self.assertRaises(ValueError):
            analyze(log, 20, 40)
        with self.assertRaises(ValueError):
            analyze(log + draw(50, 50, 0, 1), 20, 40)
