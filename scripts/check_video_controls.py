"""Verify paused Windows VFR stepping, resume and A/B using video_controls_fixture.py."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from bench_startup import Desktop
from check_seek_keys import key


STEPS = (-1, 1, 1, 1, 1, 1, 1, -1, -1)
DRAW = re.compile(r"video underlay pts_us=(\d+) clock_us=(\d+).*? serial=(\d+)")


def draws(text):
    generations = {}
    for pts, clock, serial in DRAW.findall(text):
        generations.setdefault(int(serial), []).append((int(pts), int(clock)))
    return generations


def verify(text, pts, hardware, system=False):
    expected = ("d3d11va", "nv12") if hardware else ("software", "yuv420p")
    if system:
        expected = ("media-foundation", "nv12")
    if set(re.findall(r'backend="([^"]+)".*?output_format=(\w+)', text)) != {expected}:
        raise RuntimeError(f"Expected {expected} throughout playback")
    if " ERROR " in text or "hw open timeout" in text:
        raise RuntimeError("Playback errors in trace")
    groups = draws(text)
    if groups[1][-1] != (0, 0) or groups[2][-1] != (5_000_000, 5_000_000):
        raise RuntimeError("Paused Left/Right failed to reach origin and first chapter boundary")
    index = pts.index(5_000_000)
    for serial, direction in enumerate(STEPS, 3):
        index += direction
        point = pts[index]
        if set(groups[serial]) != {(point, point)}:
            raise RuntimeError(f"Expected paused adjacent PTS {point} at generation {serial}, got {groups[serial]}")
    resume = 3 + len(STEPS)
    anchor = pts[index]
    if not anchor <= groups[resume][0][1] <= anchor + 200_000 or groups[resume][-1][1] < anchor + 600_000:
        raise RuntimeError("Playback failed to resume from the stepped position")
    loops = list(map(int, re.findall(r"A/B loop a_us=(\d+)", text)))
    if len(loops) < 3 or set(loops) != {anchor}:
        raise RuntimeError(f"Loop start moved from {anchor}: {loops}")
    for serial in range(resume + 1, resume + 4):
        pts_us, clock_us = groups[serial][0]
        if not (anchor <= pts_us <= anchor + 200_000 and anchor <= clock_us <= anchor + 200_000):
            raise RuntimeError(f"Loop failed to return to A at generation {serial}")
    return dict(backend=expected[0], pixel_format=expected[1], steps=len(STEPS),
                anchor_us=anchor, loops=len(loops), observed_generations=list(groups))


def exercise(desktop, proc, log):
    def wait(label, predicate):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline and proc.poll() is None:
            result = predicate(draws(log.read_text(encoding="utf-8", errors="replace")))
            if result:
                return result
            time.sleep(.04)
        raise RuntimeError(f"Timeout or player exit during {label}")

    hwnd = wait("window discovery", lambda _: desktop.window(proc.pid))

    def press(code):
        key(desktop, hwnd, proc, code)

    wait("clock startup", lambda g: g.get(0) and g[0][-1][1] >= 500_000)
    press(32)  # Pause, then seek to zero and the 5 s keyframe.
    for serial, code in enumerate([37, 39, *(190 if d > 0 else 188 for d in STEPS)], 1):
        press(code)
        wait(f"generation {serial}", lambda g: serial in g)
    press(219)  # [ sets A exactly on the last stepped frame.
    press(32)
    resume = 3 + len(STEPS)
    wait("resumed clock", lambda g: resume in g and g[resume][-1][1] >= g[resume-1][-1][1] + 700_000)
    press(221)  # ] sets B.
    wait("three loop returns", lambda g: resume + 3 in g)
    if desktop.owner(hwnd) != proc.pid or not desktop.user.PostMessageW(hwnd, 16, 0, 0):
        raise RuntimeError("Cannot close test window")
    if proc.wait(timeout=45):
        raise RuntimeError("Player failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("log", type=Path)
    backend = parser.add_mutually_exclusive_group()
    backend.add_argument("--hardware", action="store_true", help="require D3D11VA transfer")
    backend.add_argument("--system", action="store_true", help="require Media Foundation NV12")
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    args = parser.parse_args()
    oracle = json.loads((args.directory / "oracle.json").read_text(encoding="utf-8"))
    if 5_000_000 not in oracle["keyframes_us"]:
        raise RuntimeError("Missing fixture keyframe")
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(KOMA_WIN="800x600", KOMA_NO_CLIPBOARD="1", NO_COLOR="1",
               RUST_LOG="info,video=debug,koma_frame=trace")
    if not (args.hardware or args.system):
        env["KOMA_DECODER_SW"] = "1"
    desktop = Desktop()
    with tempfile.TemporaryDirectory(prefix="koma-test-") as home, args.log.open("xb") as output:
        env["KOMA_HOME"] = str(Path(home).resolve())
        proc = subprocess.Popen([args.exe, (args.directory / "player.mkv").resolve(strict=True)],
                                stdout=output, stderr=subprocess.STDOUT, env=env,
                                creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            exercise(desktop, proc, args.log)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
    print(json.dumps(verify(args.log.read_text(encoding="utf-8"), oracle["pts_us"],
                            args.hardware, args.system)))


if __name__ == "__main__":
    main()
