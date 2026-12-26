import io
import unittest
from contextlib import redirect_stdout

from check_seek_keys import check


def draw(serial, pts):
    return f"video underlay pts_us={pts} clock_us={pts} dropped=0 serial={serial}\n"


class SeekKeysTest(unittest.TestCase):
    def test_seek_tracks_clock_when_displayed_time_is_stale(self):
        before = draw(0, 4_500_000)
        with redirect_stdout(io.StringIO()):
            check(before + draw(1, 9_500_000) + draw(2, 4_500_000))
            moving = before + draw(1, 9_500_000) + draw(1, 10_500_000) + draw(2, 5_500_000)
            check(moving, playing=True)
            with self.assertRaisesRegex(RuntimeError, "clock movement"):
                check(moving)
            with self.assertRaisesRegex(RuntimeError, "playback clock"):
                check(before + draw(1, 7_500_000) + draw(2, 2_500_000))

    def test_rejects_old_generation_after_seek(self):
        before = draw(0, 4_500_000)
        with self.assertRaisesRegex(RuntimeError, "seek generations"):
            check(before + draw(1, 9_500_000) + before + draw(2, 4_500_000))
