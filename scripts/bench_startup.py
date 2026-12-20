"""Time a prebuilt Windows release on an unobstructed accelerated desktop.

From the repository root, enter the MSVC environment and run
    python scripts/bench_startup.py target/wave012/new-run

The fixture directory must contain images/test0.png (1280x720 color bars)
and fixture.mkv (scripts/color_fixture.py). Each launch uses a new process.
The OS and GPU caches are left intact. Polling gives upper bounds on when
the window and colors became observable, without measuring monitor scanout.
"""

import argparse
import ctypes as c
from ctypes import wintypes as w
import json
import math
import os
from pathlib import Path
import re
import statistics
import subprocess
import time


def startup_marks(log, mode):
    text = re.sub(r"\x1b\[[\d;]*m", "", log.read_text("utf-8", errors="replace"))
    if " ERROR " in text:
        raise RuntimeError(f"Application error in {log}")
    if mode == "photo":
        if "ffmpeg:" in text:
            raise RuntimeError(f"Unexpected FFmpeg activity in {log}")
    else:
        backend, fmt = ("software", "yuv420p10le") if mode == "sw" else ("d3d11va", "p010le")
        if not re.search(rf'backend="{backend}".*output_format={fmt}\b', text):
            raise RuntimeError(f"Expected {backend} {fmt} in {log}")
        if mode == "hw":
            window = text.find('phase="ui: окно Slint создано')
            device = text.find('phase="video: device open started"')
            if window < 0 or device <= window:
                raise RuntimeError(f"Expected Slint window creation before D3D11 open in {log}")

    marks = {}
    for ms, phase in re.findall(r'elapsed_ms=(\d+) phase="([^"]+)"', text):
        if phase.startswith("ui: окно Slint создано"):
            marks["main_to_slint_ms"] = int(ms)
        elif phase.startswith("render: первый AfterRendering"):
            marks["main_to_ui_ms"] = int(ms)
        elif phase == "render: first media AfterRendering":
            marks["main_to_media_ms"] = int(ms)
    if len(marks) != 3:
        raise RuntimeError(f"Incomplete startup marks in {log}: {marks}")
    return marks


def summarize(samples):
    result = {}
    for key in samples[0]:
        if key.endswith("_ms"):
            values = sorted(row[key] for row in samples)
            result[key] = {
                "p50": statistics.median(values),
                "p95": values[math.ceil(0.95 * len(values)) - 1],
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


def measure(desktop, exe, media, mode, log):
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(RUST_LOG="info", NO_COLOR="1", KOMA_WIN="800x600", KOMA_NO_CLIPBOARD="1")
    if mode == "sw":
        env["KOMA_DECODER_SW"] = "1"

    def elapsed():
        return round((time.perf_counter() - start) * 1000, 3)

    with log.open("xb") as output:
        start = time.perf_counter()
        proc = subprocess.Popen([exe, media], stdout=output, stderr=subprocess.STDOUT,
                                env=env, creationflags=subprocess.CREATE_NO_WINDOW)
        times = {"spawn_ms": elapsed()}
        hwnd = None
        try:
            # Keep the Wave 01.2 baseline polling periods and post-match dwell.
            while proc.poll() is None and elapsed() < 90_000:
                hwnd = desktop.window(proc.pid)
                if hwnd:
                    break
                time.sleep(0.040)
            if not hwnd:
                raise RuntimeError(f"No visible client for PID {proc.pid}, see {log}")
            times["start_to_window_ms"] = elapsed()
            deadline = time.perf_counter() + 4
            while proc.poll() is None and time.perf_counter() < deadline:
                rgb = desktop.sample(hwnd)
                if rgb and matches(mode, rgb):
                    times["start_to_pixels_ms"] = elapsed()
                    times["size"] = desktop.size(hwnd)
                    times["rgb"] = rgb
                    break
                time.sleep(0.025)
            else:
                raise RuntimeError(f"No matching client pixels, see {log}")
            time.sleep(0.65)
        finally:
            if proc.poll() is None:
                hwnd = desktop.window(proc.pid)
                try:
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
    if proc.returncode:
        raise RuntimeError(f"Exit {proc.returncode:#x}, see {log}")
    return times | startup_marks(log, mode)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory for logs and JSON")
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    parser.add_argument("--fixtures", type=Path, default=Path("target/wave011"))
    parser.add_argument("--runs", type=int, default=20, help="launches per mode")
    args = parser.parse_args()
    if os.name != "nt" or args.runs < 1:
        parser.error("Use Windows and a positive run count")
    exe = args.exe.resolve(strict=True)
    photo = (args.fixtures / "images/test0.png").resolve(strict=True)
    movie = (args.fixtures / "fixture.mkv").resolve(strict=True)
    desktop = Desktop()
    args.output.mkdir(parents=True)
    samples = {"photo": [], "sw": [], "hw": []}
    with (args.output / "samples.jsonl").open("x", encoding="utf-8") as file:
        for index in range(args.runs):
            for mode, rows in samples.items():
                media = photo if mode == "photo" else movie
                log = args.output / f"{mode}{index}.log"
                row = measure(desktop, exe, media, mode, log)
                rows.append(row)
                print(json.dumps(dict(mode=mode, index=index, **row)), file=file, flush=True)
                print(log.stem, row, flush=True)
    report = dict(exe=str(exe), photo=str(photo), movie=str(movie), runs=args.runs,
                  timings={mode: summarize(rows) for mode, rows in samples.items()})
    with (args.output / "summary.json").open("x", encoding="utf-8") as file:
        json.dump(report, file, indent=2)
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
