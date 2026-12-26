"""Check arrow seeks after HUD auto-hide on the Windows 12 s seek fixture."""
import argparse
from itertools import groupby
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from bench_startup import Desktop


def key(desktop, hwnd, process, code):
    if desktop.owner(hwnd) != process.pid:
        raise RuntimeError("Lost test window")
    scan = desktop.user.MapVirtualKeyW(code, 0) << 16
    if code in (37, 39):
        scan |= 1 << 24
    for message, flags in [(256, 1), (257, 0xC0000001)]:
        if not desktop.user.PostMessageW(hwnd, message, code, scan | flags):
            raise RuntimeError("Cannot send test key")


def check(text, playing=False):
    draws = re.findall(r"video underlay pts_us=(\d+) clock_us=(\d+).*? serial=(\d+)", text)
    frames = [(int(pts), int(clock), int(serial)) for pts, clock, serial in draws]
    generations = [serial for serial, _ in groupby(s for _, _, s in frames)]
    if " ERROR " in text or generations != [0, 1, 2]:
        raise RuntimeError("Expected initial playback, Right and Left seek generations")
    for serial, step in [(1, 5_000_000), (2, -5_000_000)]:
        before = next(clock for _, clock, s in reversed(frames) if s == serial - 1)
        after = next(pts for pts, _, s in frames if s == serial)
        print(f"Generation {serial}, prior clock {before} us, first PTS {after} us")
        # Allow for input delivery and the 24 fps frame grid. Avoid end clamping.
        if serial == 1 and not 3_000_000 < before < 6_500_000:
            raise RuntimeError("Seek outside test interval")
        if abs(after - before - step) > 200_000:
            raise RuntimeError("Arrow seek did not follow the playback clock")
    clocks = [clock for _, clock, serial in frames if serial == 1]
    if (playing and clocks[-1] <= clocks[0]) or (not playing and len(set(clocks)) != 1):
        raise RuntimeError("Unexpected clock movement between arrow seeks")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument("clip", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    parser.add_argument("--playing", action="store_true", help="skip the initial pause")
    args = parser.parse_args()
    desktop = Desktop()
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(KOMA_WIN="800x600", KOMA_NO_CLIPBOARD="1", KOMA_DECODER_SW="1",
               NO_COLOR="1", RUST_LOG="info,koma_frame=trace")
    with tempfile.TemporaryDirectory(prefix="koma-test-") as home, args.log.open("xb") as log:
        env["KOMA_HOME"] = str(Path(home).resolve())
        proc = subprocess.Popen([args.exe, args.clip.resolve(strict=True)], env=env,
                                stdout=log, stderr=subprocess.STDOUT,
                                creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            deadline = time.monotonic() + 45
            while not (hwnd := desktop.window(proc.pid)):
                if proc.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError("No visible test window")
                time.sleep(.04)
            time.sleep(4.5)  # HUD hides after 2.5 s without pointer input.
            for code in ((39, 37) if args.playing else (32, 39, 37)):
                key(desktop, hwnd, proc, code)
                time.sleep(1)
            if desktop.owner(hwnd) != proc.pid or not desktop.user.PostMessageW(hwnd, 16, 0, 0):
                raise RuntimeError("Cannot close test window")
            if proc.wait(timeout=45):
                raise RuntimeError("Player failed")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    check(args.log.read_text(encoding="utf-8"), args.playing)


if __name__ == "__main__":
    main()
