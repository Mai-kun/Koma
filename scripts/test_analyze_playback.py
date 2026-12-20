import unittest

from analyze_playback import analyze


def draw(pts, clock, drops, serial=0):
    return (f"2026-01-01T00:00:00.{clock:06d}Z TRACE koma_frame: video underlay "
            f"pts_us={pts} clock_us={clock} dropped={drops} serial={serial}\n")


class PlaybackTest(unittest.TestCase):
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
