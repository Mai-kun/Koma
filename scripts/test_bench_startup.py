"""Run with python scripts/test_bench_startup.py. No Windows desktop required."""

from contextlib import redirect_stdout
import io
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import bench_startup as bench


SLINT = '2026-01-01T00:00:00.500Z  INFO startup: elapsed_ms=300 phase="ui: окно Slint создано"\n'
DEVICE = 'elapsed_ms=305 phase="video: device open started"\n'
RENDER = ('elapsed_ms=380 phase="render: первый AfterRendering (кадр завершён)"\n'
          'elapsed_ms=400 phase="render: first media AfterRendering"\n')
HW = 'backend="d3d11va" input_format=171 output_format=p010le\n'
SW = 'backend="software" input_format=62 output_format=yuv420p10le\n'
MF = 'backend="media-foundation" input_format=158 output_format=p010le\n'
MF_OPEN = ('elapsed_ms=305 phase="video: system codec open started"\n'
           'elapsed_ms=310 phase="video: system codec open complete"\n')


class BenchTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.args = SimpleNamespace(output=Path(temp.name), runs=1, extra_pairs=1,
                                    admission_seconds=0, max_background_cpu=25)

    def test_device_order_format_and_phase_validation(self):
        log = self.args.output / "test.log"
        row = dict(launch_utc=1767225600)
        log.write_text(SLINT + DEVICE + HW + RENDER, encoding="utf-8")
        bench.startup_marks(log, "hw", row)
        self.assertEqual(row["pre_main_estimate_ms"], 200)
        self.assertEqual(row["main_to_media_ms"], 400)
        self.assertEqual(row["main_to_ui_ms"], 380)
        for invalid in [DEVICE + SLINT + HW + RENDER, SLINT + DEVICE + HW,
                        SLINT + DEVICE + SW + RENDER, SLINT + DEVICE + HW + SW + RENDER]:
            log.write_text(invalid, encoding="utf-8")
            with self.assertRaises(RuntimeError):
                bench.startup_marks(log, "hw", {})

    def test_device_order_uses_monotonic_time_across_threads(self):
        log = self.args.output / "test.log"
        window = SLINT.rstrip() + " elapsed_us=300000 thread=ThreadId(1)\n"
        device = DEVICE.rstrip() + " elapsed_us=305000 thread=ThreadId(2)\n"
        log.write_text(device + window + HW + RENDER, encoding="utf-8")
        bench.startup_marks(log, "hw", {})
        log.write_text(window + device.replace("305000", "299000") + HW + RENDER, encoding="utf-8")
        with self.assertRaises(RuntimeError):
            bench.startup_marks(log, "hw", {})

    def test_published_system_codec_profile_does_not_double_count_backends(self):
        cases = bench.media_cases("system-mf", "bars.png", "main10.mkv")
        self.assertEqual(cases, {"photo": "bars.png", "mf-hevc-main10": "main10.mkv"})
        self.assertEqual(set(bench.build_summary([], "candidate", cases)["counts"]), set(cases))
        self.assertEqual(bench.media_cases("legacy", "p", "v"), {"photo": "p", "sw": "v", "hw": "v"})

    def test_media_foundation_requires_actual_p010_and_completed_open(self):
        log = self.args.output / "mf.log"
        def verify(body):
            log.write_text(SLINT + body + RENDER, encoding="utf-8")
            row = {}
            bench.startup_marks(log, "mf-hevc-main10", row)
            return row
        self.assertEqual(verify(MF_OPEN + MF)["backend"], "media-foundation")
        for invalid in [MF, MF_OPEN, MF_OPEN + SW, MF_OPEN + HW, MF_OPEN + MF + SW,
                        MF_OPEN + MF.replace("p010le", "nv12"), MF_OPEN.replace("310", "301") + MF,
                        MF_OPEN + MF + "hw open timeout\n"]:
            with self.subTest(body=invalid), self.assertRaises(RuntimeError):
                verify(invalid)

    def test_host_accounting_and_admission(self):
        self.assertEqual(bench.cpu_load((100, 200), (150, 300)), 50)
        self.assertEqual(bench.cpu_load((100, 200), (150, 300), 15), 35)
        with self.assertRaises(RuntimeError):
            bench.cpu_load((10, 20), (10, 20))
        desktop = SimpleNamespace(host_times=iter([(0, 0), (10, 100), (90, 200)]).__next__)
        with patch.object(bench.time, "sleep"):
            row = {}
            self.assertEqual(bench.admit(desktop, self.args, row, 0.5), 0)
            self.assertEqual(row, {"pre_cpu_pct": 20, "extra_wait_s": 0.5})

    def test_trace_keeps_interleaved_repeated_phases_separate(self):
        log = self.args.output / "test.log"
        log.write_text(SLINT + 'elapsed_ms=1 phase="open" elapsed_us=1901 thread=ThreadId(3)\n'
                       'elapsed_ms=1 phase="open" elapsed_us=1620 thread=ThreadId(2)\n'
                       + RENDER, encoding="utf-8")
        row = {}
        bench.startup_marks(log, "photo", row)
        self.assertEqual(row["trace"], [
            dict(phase="open", elapsed_us=1901, thread=3),
            dict(phase="open", elapsed_us=1620, thread=2),
        ])
        self.assertEqual(row["main_to_media_ms"], 400)

    def series(self, measure):
        file = io.StringIO()
        with patch.object(bench, "measure", side_effect=measure), \
                patch.object(bench, "admit", return_value=0), redirect_stdout(io.StringIO()):
            rows = bench.run_series(self.args, None, dict(baseline="a", candidate="b"),
                                    {"photo": "test.png"}, file)
        self.assertEqual(rows, [json.loads(line) for line in file.getvalue().splitlines()])
        return rows

    def test_no_selective_admission(self):
        def loaded(desktop, exe, media, mode, log, row):
            row["background_cpu_pct"] = 80 if exe == "a" and row["index"] == 0 else 10
            log.write_text(SLINT + RENDER, encoding="utf-8")

        rows = self.series(loaded)
        self.assertEqual([r["build"] for r in rows], ["baseline", "candidate",
                                                     "candidate", "baseline"])
        self.assertEqual([r["accepted"] for r in rows], [False, False, True, True])
        self.assertEqual(rows[0]["cpu_over_limit"], ["background_cpu_pct"])
        self.assertEqual(rows[1]["cpu_over_limit"], [])
        self.assertEqual(rows[1]["rejected_by"], ["baseline"])
        self.assertEqual(rows[2]["rejected_by"], [])
        report = bench.build_summary(rows, "baseline")
        self.assertEqual(report["counts"]["photo"]["contaminated"], 1)
        self.assertEqual(report["all_successful"]["photo"]["background_cpu_pct"]["max"], 80)
        self.assertEqual(report["timings"]["photo"]["background_cpu_pct"]["max"], 10)

    def test_timeout_keeps_evidence_and_stops(self):
        def timeout(desktop, exe, media, mode, log, row):
            log.write_text(SLINT + RENDER, encoding="utf-8")
            if exe == "b":
                raise subprocess.TimeoutExpired("close", 45)

        rows = self.series(timeout)
        self.assertEqual(len(rows), 2)
        self.assertFalse(any(r["accepted"] for r in rows))
        self.assertEqual(rows[1]["main_to_media_ms"], 400)
        self.assertEqual(bench.build_summary(rows, "candidate")["counts"]["photo"]["timeouts"], 1)


if __name__ == "__main__":
    unittest.main()
