"""Time a prebuilt Windows release on an unobstructed accelerated desktop.

From the repository root, enter the MSVC environment and run
    python scripts/bench_startup.py target/wave012/new-run

The fixture directory must contain images/test0.png (1280x720 color bars)
and fixture.mkv (scripts/color_fixture.py). Each launch uses a new process.
The OS and GPU caches are left intact. Polling gives upper bounds on when
the window and colors became observable, without measuring monitor scanout.

Use --baseline OLD.exe for alternating A/B pairs. A pair is valid only when
both launches succeed and meet the same pre-launch and background CPU cap.
All observations remain in samples.jsonl. The CPU cap defaults to 100 for
compatibility. Choose a quiet-host threshold before starting a comparison.

For a Windows system-codec package, use --profile system-mf: it runs PNG
and one Media Foundation HEVC Main 10 case, not separate software/hardware
cases. --video-fixture may select another known Main 10 color-bar fixture
with the same layout; the compatible Windows decoder must already be present.
"""

import argparse
import ctypes as c
from ctypes import wintypes as w
from datetime import datetime
import hashlib
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile
import time


def startup_marks(log, mode, row):
    text = re.sub(r"\x1b\[[\d;]*m", "", log.read_text("utf-8", errors="replace"))
    row["hardware_timeout"] = "hw open timeout" in text
    decoded = re.findall(r'backend="([^"]+)".*output_format=(\w+)', text)
    if decoded:
        row["backend"], row["format"] = decoded[0]
    marks = re.findall(r'elapsed_ms=(\d+) phase="([^"]+)"', text)
    row["phases_ms"] = {phase: int(ms) for ms, phase in marks}
    # Keep repeated events and thread identity. Logging can interleave after
    # the monotonic sample was taken. Do not derive acceptance from this list.
    row["trace"] = [
        dict(phase=phase, elapsed_us=int(us), thread=int(thread))
        for phase, us, thread in re.findall(
            r'phase="([^"]+)" elapsed_us=(\d+) thread=ThreadId\((\d+)\)', text)
    ]
    for ms, phase in marks:
        if phase.startswith("ui: окно Slint создано"):
            row["main_to_slint_ms"] = int(ms)
        elif phase.startswith("render: первый AfterRendering"):
            row["main_to_ui_ms"] = int(ms)
        elif phase == "render: first media AfterRendering":
            row["main_to_media_ms"] = int(ms)

    # Cross-process UTC estimate includes process creation and time spent
    # logging the first mark. Keep separate from all monotonic measurements.
    first = re.search(r'^(\S+Z)\s+INFO startup: .*elapsed_ms=(\d+) phase=', text, re.M)
    if first and "launch_utc" in row:
        logged = datetime.fromisoformat(first[1].replace("Z", "+00:00")).timestamp()
        row["pre_main_estimate_ms"] = round((logged - row["launch_utc"]) * 1000 - int(first[2]), 3)

    if " ERROR " in text:
        raise RuntimeError(f"Application error in {log}")
    if mode == "photo":
        if "ffmpeg:" in text:
            raise RuntimeError(f"Unexpected FFmpeg activity in {log}")
    else:
        backend, fmt = {
            "sw": ("software", "yuv420p10le"),
            "hw": ("d3d11va", "p010le"),
            "mf-hevc-main10": ("media-foundation", "p010le"),
        }[mode]
        if not decoded or set(decoded) != {(backend, fmt)} or row["hardware_timeout"]:
            raise RuntimeError(f"Expected {backend} {fmt} in {log}")
        if mode == "mf-hevc-main10":
            phases = row["phases_ms"]
            start = phases.get("video: system codec open started")
            end = phases.get("video: system codec open complete")
            if start is None or end is None or end < start:
                raise RuntimeError(f"Expected completed Media Foundation codec open in {log}")
        if mode == "hw":
            window = text.find('phase="ui: окно Slint создано')
            device = text.find('phase="video: device open started"')
            # Threads can log out of order after taking monotonic samples.
            windows = [m["elapsed_us"] for m in row["trace"]
                       if m["phase"].startswith("ui: окно Slint создано")]
            devices = [m["elapsed_us"] for m in row["trace"]
                       if m["phase"] == "video: device open started"]
            if windows and devices:
                window, device = min(windows), min(devices)
            if window < 0 or device <= window:
                raise RuntimeError(f"Expected Slint window creation before D3D11 open in {log}")

    if not all(key in row for key in ("main_to_slint_ms", "main_to_ui_ms", "main_to_media_ms")):
        raise RuntimeError(f"Incomplete startup marks in {log}: {marks}")


def summarize(samples):
    result = {}
    for key in sorted({k for row in samples for k in row}):
        if key.endswith(("_ms", "_pct")) and key != "phases_ms":
            values = sorted(row[key] for row in samples if key in row)
            result[key] = {
                "count": len(values),
                "p50": statistics.median(values),
                "p95": values[math.ceil(0.95 * len(values)) - 1],
                "max": values[-1],
            }
    return result


def matches(mode, rgb):
    left, middle, right = rgb
    if mode == "photo":
        return left[0] > 200 and left[1] < 40 and min(right[1:]) > 200
    return (max(left) < 25 and min(middle) > 220 and right[0] > 180
            and right[1] < 70 and right[2] < 30)


class Desktop:
    def __init__(self):
        self.kernel = c.WinDLL("kernel32", use_last_error=True)
        self.kernel.GetProcessTimes.argtypes = [w.HANDLE] + [c.POINTER(c.c_uint64)] * 4
        self.user = c.WinDLL("user32", use_last_error=True)
        self.user.SetProcessDPIAware()
        self.callback = c.WINFUNCTYPE(w.BOOL, w.HWND, w.LPARAM)
        self.user.EnumWindows.argtypes = [self.callback, w.LPARAM]
        self.user.GetWindowThreadProcessId.argtypes = [w.HWND, c.POINTER(w.DWORD)]
        self.user.IsWindowVisible.argtypes = [w.HWND]
        self.user.GetClientRect.argtypes = [w.HWND, c.POINTER(w.RECT)]
        self.user.PostMessageW.argtypes = [w.HWND, w.UINT, w.WPARAM, w.LPARAM]
        self.user.GetDC.argtypes = [w.HWND]
        self.user.GetDC.restype = w.HDC
        self.user.ReleaseDC.argtypes = [w.HWND, w.HDC]
        self.pixel = c.WinDLL("gdi32").GetPixel
        self.pixel.argtypes = [w.HDC, c.c_int, c.c_int]
        self.pixel.restype = w.DWORD

    def host_times(self):
        idle, kernel, user = (c.c_uint64() for _ in range(3))
        if not self.kernel.GetSystemTimes(c.byref(idle), c.byref(kernel), c.byref(user)):
            raise c.WinError(c.get_last_error())
        return idle.value, kernel.value + user.value

    def cpu_ticks(self, proc):
        times = [c.c_uint64() for _ in range(4)]
        if not self.kernel.GetProcessTimes(int(proc._handle), *map(c.byref, times)):
            raise c.WinError(c.get_last_error())
        return times[2].value + times[3].value

    def owner(self, hwnd):
        pid = w.DWORD()
        self.user.GetWindowThreadProcessId(hwnd, c.byref(pid))
        return pid.value

    def size(self, hwnd):
        rect = w.RECT()
        self.user.GetClientRect(hwnd, c.byref(rect))
        return rect.right, rect.bottom

    def window(self, pid):
        found = []

        @self.callback
        def visit(hwnd, _):
            if (self.owner(hwnd) == pid and self.user.IsWindowVisible(hwnd)
                    and min(self.size(hwnd)) > 100):
                found.append(hwnd)
                return False
            return True

        self.user.EnumWindows(visit, 0)
        return found[0] if found else None

    def sample(self, hwnd):
        width, height = self.size(hwnd)
        dc = self.user.GetDC(hwnd)
        if not dc:
            raise c.WinError(c.get_last_error())
        try:
            colors = [self.pixel(dc, width * i // 8, height // 2) for i in (1, 3, 7)]
        finally:
            self.user.ReleaseDC(hwnd, dc)
        if 0xFFFFFFFF in colors:
            return None
        return [(v & 255, (v >> 8) & 255, (v >> 16) & 255) for v in colors]


def cpu_load(before, after, process=0):
    idle, total = after[0] - before[0], after[1] - before[1]
    if total <= 0 or not 0 <= idle <= total:
        raise RuntimeError("Invalid host CPU sample")
    # GetSystemTimes includes idle in kernel time. CPU accounting is
    # quantized and the two calls are not simultaneous.
    return 100 * max(0, total - idle - process) / total


def admit(desktop, args, row, budget):
    before = desktop.host_times()
    waited = 0
    while True:
        time.sleep(0.5)
        after = desktop.host_times()
        row["pre_cpu_pct"] = cpu_load(before, after)
        if row["pre_cpu_pct"] <= args.max_background_cpu or waited + 0.5 > budget:
            row["extra_wait_s"] = waited
            return budget - waited
        before = after
        waited += 0.5


def measure(desktop, exe, media, mode, log, row):
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(RUST_LOG="info", NO_COLOR="1", KOMA_WIN="800x600", KOMA_NO_CLIPBOARD="1")
    if mode == "sw":
        env["KOMA_DECODER_SW"] = "1"

    def elapsed():
        return round((time.perf_counter() - start) * 1000, 3)

    with tempfile.TemporaryDirectory(prefix="koma-test-") as home, log.open("xb") as output:
        env["KOMA_HOME"] = str(Path(home).resolve())
        before = desktop.host_times()
        row["launch_utc"] = time.time()
        start = time.perf_counter()
        proc = subprocess.Popen([exe, media], stdout=output, stderr=subprocess.STDOUT,
                                env=env, creationflags=subprocess.CREATE_NO_WINDOW)
        row["spawn_ms"] = elapsed()
        hwnd = None
        try:
            # Keep the Wave 01.2 baseline polling periods and post-match dwell.
            while proc.poll() is None and elapsed() < 90_000:
                hwnd = desktop.window(proc.pid)
                if hwnd:
                    break
                time.sleep(0.040)
            if not hwnd:
                row["timeout"] = proc.poll() is None
                raise RuntimeError(f"No visible client for PID {proc.pid}, see {log}")
            row["start_to_window_ms"] = elapsed()
            deadline = time.perf_counter() + 4
            while proc.poll() is None and time.perf_counter() < deadline:
                rgb = desktop.sample(hwnd)
                if rgb and matches(mode, rgb):
                    row["start_to_pixels_ms"] = elapsed()
                    after = desktop.host_times()
                    ticks = desktop.cpu_ticks(proc)
                    row["app_cpu_ms"] = ticks / 10_000
                    row["app_one_core_pct"] = row["app_cpu_ms"] * 100 / row["start_to_pixels_ms"]
                    row["host_cpu_pct"] = cpu_load(before, after)
                    row["background_cpu_pct"] = cpu_load(before, after, ticks)
                    row["size"] = desktop.size(hwnd)
                    row["rgb"] = rgb
                    if row["size"] != (800, 600):
                        raise RuntimeError(f"Unexpected client size {row['size']}")
                    break
                time.sleep(0.025)
            else:
                row["timeout"] = proc.poll() is None
                raise RuntimeError(f"No matching client pixels, see {log}")
            time.sleep(0.65)
        finally:
            if proc.poll() is None:
                try:
                    hwnd = desktop.window(proc.pid)
                    if not hwnd or desktop.owner(hwnd) != proc.pid:
                        raise RuntimeError(f"No client to close for PID {proc.pid}, see {log}")
                    if not desktop.user.PostMessageW(hwnd, 0x0010, 0, 0):  # WM_CLOSE
                        raise c.WinError(c.get_last_error())
                    proc.wait(timeout=45)
                finally:
                    # A failed benchmark must not strand its own test process.
                    # Propagate the original failure even after cleanup.
                    if proc.poll() is None:
                        proc.kill()
                        proc.wait()
                    row["exit_code"] = proc.returncode
            else:
                row["exit_code"] = proc.returncode
    if proc.returncode:
        raise RuntimeError(f"Exit {proc.returncode:#x}, see {log}")


def run_series(args, desktop, executables, media, file):
    records = []
    accepted = dict.fromkeys(media, 0)
    budget = args.admission_seconds
    for index in range(args.runs + args.extra_pairs):
        for mode, path in media.items():
            if accepted[mode] >= args.runs:
                continue
            pair = []
            order = list(executables) if index % 2 == 0 else list(reversed(executables))
            for name in order:
                log = args.output / f"{'base-' if name == 'baseline' else ''}{mode}{index}.log"
                row = dict(mode=mode, index=index, build=name, log=log.name, timeout=False)
                try:
                    budget = admit(desktop, args, row, budget)
                    measure(desktop, executables[name], path, mode, log, row)
                except (OSError, RuntimeError, subprocess.TimeoutExpired) as exc:
                    row["error"] = str(exc)
                    row["timeout"] |= isinstance(exc, subprocess.TimeoutExpired)
                if log.exists():
                    try:
                        startup_marks(log, mode, row)
                    except (OSError, RuntimeError, ValueError) as exc:
                        row.setdefault("error", str(exc))
                row["cpu_over_limit"] = [
                    k for k in ("pre_cpu_pct", "background_cpu_pct")
                    if row.get(k, 0) > args.max_background_cpu
                ]
                row["contaminated"] = bool(row["cpu_over_limit"])
                pair.append(row)
            rejected_by = [row["build"] for row in pair if "error" in row or row["contaminated"]]
            valid = not rejected_by
            accepted[mode] += valid
            for row in pair:
                row["accepted"] = valid
                row["rejected_by"] = rejected_by
                print(json.dumps(row), file=file, flush=True)
                print(row["log"], row.get("error", row.get("main_to_media_ms")), valid, flush=True)
            records.extend(pair)
            if any(row["timeout"] or row.get("hardware_timeout") for row in pair):
                return records
        if all(count == args.runs for count in accepted.values()):
            break
    return records


def build_summary(records, name, modes=("photo", "sw", "hw")):
    result = dict(timings={}, all_successful={}, counts={})
    for mode in modes:
        rows = [r for r in records if r["build"] == name and r["mode"] == mode]
        valid = [r for r in rows if r["accepted"]]
        result["counts"][mode] = dict(
            launched=len(rows), accepted=len(valid), failures=sum("error" in r for r in rows),
            timeouts=sum(r["timeout"] or r.get("hardware_timeout", False) for r in rows),
            contaminated=sum(r["contaminated"] for r in rows),
        )
        result["timings"][mode] = summarize(valid)
        result["all_successful"][mode] = summarize([r for r in rows if "error" not in r])
    return result


def media_cases(profile, photo, movie):
    if profile == "system-mf":
        return {"photo": photo, "mf-hevc-main10": movie}
    return {"photo": photo, "sw": movie, "hw": movie}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory for logs and JSON")
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    parser.add_argument("--baseline", type=Path, help="prebuilt release to alternate with --exe")
    parser.add_argument("--fixtures", type=Path, default=Path("target/wave011"))
    parser.add_argument("--profile", choices=("legacy", "system-mf"), default="legacy",
                        help="legacy separate SW/D3D11VA, or production system-codec PNG + MF")
    parser.add_argument("--video-fixture", type=Path, help="known HEVC Main 10 color-bar clip")
    parser.add_argument("--runs", type=int, default=20, help="launches per mode")
    parser.add_argument("--max-background-cpu", type=float, default=100,
                        help="host %% cap before launch and after subtracting app CPU through pixels")
    parser.add_argument("--extra-pairs", type=int, default=0,
                        help="maximum additional attempts per mode to reach --runs valid pairs")
    parser.add_argument("--admission-seconds", type=int, default=60,
                        help="total extra 0.5 s idle checks in seconds, then flag loaded launches")
    args = parser.parse_args()
    if os.name != "nt" or args.runs < 1:
        parser.error("Use Windows and a positive run count")
    if not 0 <= args.max_background_cpu <= 100 or min(args.extra_pairs, args.admission_seconds) < 0:
        parser.error("CPU must be 0..100 and admission seconds and extra pairs non-negative")
    exe = args.exe.resolve(strict=True)
    photo = (args.fixtures / "images/test0.png").resolve(strict=True)
    movie = (args.video_fixture or args.fixtures / "fixture.mkv").resolve(strict=True)
    desktop = Desktop()
    args.output.mkdir(parents=True)
    executables = {}
    if args.baseline:
        executables["baseline"] = args.baseline.resolve(strict=True)
    executables["candidate"] = exe
    media = media_cases(args.profile, photo, movie)
    report = dict(exe=str(exe), photo=str(photo), movie=str(movie), profile=args.profile, runs=args.runs,
                  max_background_cpu=args.max_background_cpu, extra_pairs=args.extra_pairs,
                  admission_seconds=args.admission_seconds, logical_processors=os.cpu_count(),
                  builds={})
    for name, path in executables.items():
        with path.open("rb") as binary:
            digest = hashlib.file_digest(binary, "sha256").hexdigest()
        report["builds"][name] = dict(path=str(path), sha256=digest)
    with (args.output / "samples.jsonl").open("x", encoding="utf-8") as file:
        records = run_series(args, desktop, executables, media, file)
    # Do not warm the media cache before the first observation.
    report["fixture_sha256"] = {}
    for path in (photo, movie):
        with path.open("rb") as file:
            report["fixture_sha256"][path.name] = hashlib.file_digest(file, "sha256").hexdigest()
    for name, build in report["builds"].items():
        build.update(build_summary(records, name, media))
    report["timings"] = report["builds"]["candidate"]["timings"]
    with (args.output / "summary.json").open("x", encoding="utf-8") as file:
        json.dump(report, file, indent=2)
    print(json.dumps(report["timings"], indent=2))
    if any("error" in row for row in records):
        raise SystemExit("Failed launch or validation. Inspect samples.jsonl")
    if any(r["accepted"] < args.runs for r in report["builds"]["candidate"]["counts"].values()):
        raise SystemExit("Too few admitted samples. Inspect summary.json")


if __name__ == "__main__":
    main()
