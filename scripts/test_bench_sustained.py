import io
import json
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import bench_sustained as bench
from bench_playback import measure_cpu


class SustainedTest(unittest.TestCase):
    def test_cpu_uses_total_ticks_across_unequal_windows(self):
        samples = iter([(0, 0), (60, 100), (150, 200), (150, 225)])
        ticks = iter([15, 25, 30, 30])
        desktop = SimpleNamespace(host_times=samples.__next__, cpu_ticks=lambda _: next(ticks))
        with patch("bench_playback.time") as clock:
            clock.perf_counter.side_effect = [0, 0, 4, 4, 8, 8, 9]
            row = measure_cpu(desktop, None, 9)
        self.assertEqual(row["seconds"], 9)
        self.assertAlmostEqual(row["background_pct"], 100 * 60 / 225)
        self.assertEqual([p["background_pct"] for p in row["periods"]], [30, 5, 100])

    def simulate(self, loads, budget):
        samples = [(0, 0)]
        for load in loads:
            idle, total = samples[-1]
            samples.append((idle + 100 - load, total + 100))
        desktop = SimpleNamespace(host_times=iter(samples).__next__)
        log = io.StringIO()
        with patch.object(bench, "time") as clock:
            clock.monotonic.side_effect = lambda: clock.sleep.call_count * 5
            clock.time.return_value = 0
            guard = bench.preflight(desktop, "sw", budget, log)
        return guard, [json.loads(line) for line in log.getvalue().splitlines()]

    def test_identity_audit_detects_sparse_trace_and_boundary_losses(self):
        from analyze_playback import audit_identities
        line = "koma_frame: video underlay serial=1 pts_us=2 clock_us=2\n"
        trace = line * 2 + "koma_frame: late replacement serial=1 pts_us=4 clock_us=5\n"
        audit = audit_identities(trace, [1, 2, 3, 4, 5], 2, 5)
        self.assertEqual(audit, dict(expected=3, drawn=1, late=[4], missing=[3],
                                     unexpected=[], duplicates=0))
        with self.assertRaises(ValueError):
            audit_identities(trace + line.replace("serial=1", "serial=2"), [2], 2, 5)

    def test_missing_source_frame_prevents_pass(self):
        row = dict(guard=dict(quiet=True), runner=dict(exit=0), cpu=dict(background_pct=5),
                   metrics=dict(changed_pts=1, drops=0, unclassified=0),
                   identities=dict(expected=3600, late=[], missing=[3], duplicates=0, unexpected=[]))
        bench.classify(row)
        self.assertFalse(row["admitted"])
        self.assertIn("validation_failed", row["reasons"])

    def test_skip_loaded_cases_without_launching(self):
        import tempfile
        from pathlib import Path
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            out = root / "results"
            for name in ("koma", "1280x720-60.mkv", "1920x1080-60.mkv"):
                (root / name).touch()
            args = ["bench", str(out), d, "--exe", str(root / "koma"), "--require-quiet"]
            with patch("sys.argv", args), patch.object(bench, "Desktop"), \
                    patch.object(bench, "source_pts", return_value=[0]), \
                    patch.object(bench, "preflight", return_value=dict(quiet=False, waited_s=30)), \
                    patch.object(bench, "invoke") as launch:
                self.assertEqual(bench.main(), 2)
                launch.assert_not_called()
            self.assertEqual(len((out / "results.jsonl").read_text().splitlines()), 4)

    def test_hot_sample_resets_streak(self):
        guard, records = self.simulate([10, 23] + [22] * 6, 50)
        self.assertTrue(guard["quiet"])
        self.assertEqual([r["streak"] for r in records], [1, 0, 1, 2, 3, 4, 5, 6])

    def test_timeout_keeps_rejected_samples(self):
        guard, records = self.simulate([10] * 5, 29)
        self.assertFalse(guard["quiet"])
        self.assertEqual(len(records), 5)

    def test_admission_is_independent_of_drop_rate(self):
        row = dict(guard=dict(quiet=True), runner=dict(exit=0), cpu=dict(background_pct=25),
                   metrics=dict(changed_pts=999, drops=1, unclassified=0),
                   identities=dict(expected=1001, late=[1], missing=[], unexpected=[], duplicates=0))
        bench.classify(row)
        self.assertTrue(row["admitted"])
        self.assertFalse(row["below_drop_limit"])
        row["cpu"]["background_pct"] = 25.1
        row["metrics"]["changed_pts"] = 1000
        bench.classify(row)
        self.assertTrue(row["below_drop_limit"])
        self.assertEqual(row["reasons"], ["background_over_limit"])
        row["guard"]["quiet"] = False
        row["runner"]["exit"] = 1
        bench.classify(row)
        self.assertFalse(row["admitted"])
        self.assertEqual(row["reasons"], ["validation_failed", "no_quiet_preflight",
                                          "background_over_limit"])
