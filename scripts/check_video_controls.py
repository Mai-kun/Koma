"""Verify VFR stepping and explicit video trim repeat; requires a dedicated guest operator."""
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
TRIM = re.compile(r"video trim state start_us=(\d+) end_us=(\d+) duration_us=(\d+) grips=(true|false) repeat=(true|false)")
RETURN = re.compile(r"video trim seek target_us=(\d+)")


def states(text):
    return [(int(a), int(b), int(d), g == "true", r == "true")
            for a, b, d, g, r in TRIM.findall(text)]


def repeated(text):
    return list(map(int, RETURN.findall(text)))


def transitions(text):
    """State transitions plus source-order draw/seek evidence; ignore repeat syncs."""
    last = None
    events = []
    for line in text.splitlines():
        if m := TRIM.search(line):
            a, b, d, g, r = m.groups()
            state = (int(a), int(b), int(d), g == "true", r == "true")
            if state != last:
                events.append(("state", state))
                last = state
        elif m := RETURN.search(line):
            events.append(("seek", int(m[1])))
        elif m := DRAW.search(line):
            events.append(("draw", tuple(map(int, m.groups()))))
    return events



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
    events = transitions(text)
    selected = next(((i, state) for i, (kind, state) in enumerate(events)
                     if kind == "state" and state[0] == anchor
                     and anchor < state[1] < state[2] and state[3] and not state[4]), None)
    if selected is None:
        raise RuntimeError("Missing selected range with repeat off")
    begin, (start, end, duration, _, _) = selected
    def locate(after, predicate):
        return next((i for i in range(after + 1, len(events)) if predicate(*events[i])), None)
    on = locate(begin, lambda k, v: k == "state" and v == (start, end, duration, True, True))
    if on is None:
        raise RuntimeError("Repeat never explicitly enabled")
    def progressed(part):
        return any(k == "draw" and v[1] >= end + 300_000 for k, v in part)
    if not progressed(events[begin:on]) or any(k == "seek" for k, _ in events[begin:on]):
        raise RuntimeError("Repeat off did not play beyond B or performed unexpected range seek")
    off = locate(on, lambda k, v: k == "state" and v[:3] == (start, end, duration) and not v[4])
    if off is None:
        raise RuntimeError("Disabling repeat did not retain selection")
    seeks = [v for k, v in events[on:off] if k == "seek"]
    # One seek when enabling outside the range, followed by three real returns.
    if len(seeks) < 4 or set(seeks) != {anchor}:
        raise RuntimeError(f"Loop start moved or insufficient returns: {seeks}")
    landings = []
    for i in range(on, off):
        if events[i][0] != "seek":
            continue
        next_draw = locate(i, lambda k, v: k == "draw")
        if next_draw is not None and next_draw < off:
            pts_us, clock_us, _ = events[next_draw][1]
            landings.append(anchor <= pts_us <= anchor + 200_000
                            and anchor <= clock_us <= anchor + 200_000)
    if sum(landings) < 4:
        raise RuntimeError("Loop seeks did not visibly land near A")
    reset = locate(off, lambda k, v: k == "state"
                   and v[:3] == (0, duration, duration) and not v[4])
    if reset is None:
        raise RuntimeError("Explicit reset did not restore full neutral range")
    if not progressed(events[off:reset]) or any(k == "seek" for k, _ in events[off:reset]):
        raise RuntimeError("Repeat disabled but playback did not pass B")
    return dict(backend=expected[0], pixel_format=expected[1], steps=len(STEPS),
                anchor_us=anchor, end_us=end, loops=len(seeks)-1,
                observed_generations=list(groups))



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
    press(221)  # ] sets B, but must NOT turn repeat on.
    def trace():
        return log.read_text(encoding="utf-8", errors="replace")
    def until(label, predicate):
        return wait(label, lambda _: predicate(trace()))
    a, b, d, _, _ = until("select without repeat", lambda t: next(
        (s for s in reversed(states(t)) if s[0] > 0 and s[1] < s[2] and s[3] and not s[4]), None))
    until("play beyond B with repeat off", lambda t: any(
        c >= b + 400_000 for _, c in draws(t).get(resume, [])))
    press(32)
    print("GUEST: click the video Repeat button ON (do not change range).", flush=True)
    # No global pointer or focus changes. Guest operator clicks real Slint control.
    until("operator enables repeat", lambda t: states(t) and states(t)[-1] == (a,b,d,True,True))
    until("seek to A on enable outside range", lambda t: repeated(t) == [a])
    press(32)
    until("three loop returns", lambda t: len(repeated(t)) >= 4
          and len(draws(t)) >= resume + 5)
    press(32)
    print("GUEST: click the video Repeat button OFF (leave range intact).", flush=True)
    until("operator disables repeat", lambda t: states(t) and states(t)[-1] == (a,b,d,True,False))
    generation = max(draws(trace()))
    press(32)
    until("play beyond B after repeat disabled", lambda t: any(
        c >= b + 400_000 for _, c in draws(t).get(generation, [])))
    press(32)
    print("GUEST: click the explicit trim Reset control (do not open another source).", flush=True)
    until("operator resets", lambda t: states(t) and states(t)[-1][:3] == (0,d,d)
          and not states(t)[-1][4])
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
    parser.add_argument("--isolated-guest", action="store_true", required=True,
                        help="confirm dedicated guest and operator available for three UI clicks")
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
