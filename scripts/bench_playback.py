"""Trace prebuilt Koma on Windows. Do not mix seeks into steady playback."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from bench_startup import Desktop, cpu_load
from analyze_playback import BACKENDS, validate_backend


def measure_cpu(desktop, process, duration):
    # Keep whole-interval accounting. Shorter windows expose bursts of load.
    start = time.perf_counter()
    before = previous = desktop.host_times()
    ticks = last_ticks = desktop.cpu_ticks(process)
    periods = []
    for offset in [*range(4, duration, 4), duration]:
        time.sleep(max(0, start + offset - time.perf_counter()))
        after, current = desktop.host_times(), desktop.cpu_ticks(process)
        seconds = time.perf_counter() - start
        if after[1] > previous[1]:
            periods.append(dict(end_s=seconds, host_pct=cpu_load(previous, after),
                                background_pct=cpu_load(previous, after, current - last_ticks)))
            previous, last_ticks = after, current
    cpu = current - ticks
    return dict(seconds=seconds, host_pct=cpu_load(before, after),
                background_pct=cpu_load(before, after, cpu), cpu_ms=cpu / 10000,
                periods=periods)


def play(desktop, path, mode, args):
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(RUST_LOG="info,koma_frame=trace", NO_COLOR="1",
               KOMA_WIN="800x600", KOMA_NO_CLIPBOARD="1")
    if mode == "sw":
        env["KOMA_DECODER_SW"] = "1"
    log = args.output / f"{mode}-{path.stem}.log"
    with tempfile.TemporaryDirectory(prefix="koma-test-") as home, log.open("xb") as file:
        env["KOMA_HOME"] = str(Path(home).resolve())
        p = subprocess.Popen([args.exe, path], env=env, stdout=file, stderr=subprocess.STDOUT,
                             creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            deadline = time.monotonic() + 90
            while not (hwnd := desktop.window(p.pid)):
                if p.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f"No window for {log}")
                time.sleep(.04)
            if desktop.size(hwnd) != (800, 600):
                raise RuntimeError(f"Unexpected window size for {log}")
            duration = 64 if path.stem.startswith(("1280x", "1920x")) else 9
            row = measure_cpu(desktop, p, duration)
            if desktop.owner(hwnd) != p.pid or not desktop.user.PostMessageW(hwnd, 16, 0, 0):
                raise RuntimeError(f"Cannot close {log}")
            row["exit"] = p.wait(timeout=45)
            log.with_suffix(".json").write_text(json.dumps(row), encoding="utf-8")
            print(log, row, flush=True)
            if p.returncode:
                raise RuntimeError(f"Exit {p.returncode} for {log}")
            validate_backend(log.read_text(encoding="utf-8", errors="replace"), mode)
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("clips", nargs="+", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    parser.add_argument("--mode", choices=[*BACKENDS, "both"], default="both",
                        help="mf: packaged 8-bit H.264 Windows system decoder; both: legacy sw + hw")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    desktop = Desktop()
    for clip in args.clips:
        for mode in (["sw", "hw"] if args.mode == "both" else [args.mode]):
            play(desktop, clip.resolve(strict=True), mode, args)
