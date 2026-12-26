"""Exercise isolated Koma restarts on Windows with a 12 s+ video and 16 s music fixture.

Use a new output directory. Copies, configuration, per-launch logs and a compact
JSON record stay there for diagnosis. Run in the staged native environment.
"""
import argparse
import ctypes
from ctypes import wintypes
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import time

from bench_startup import Desktop
from check_seek_keys import key
from check_video_controls import draws


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def read(path):
    return json.loads(path.read_text(encoding="utf-8"))


def exercise(root, exe, video, audio):
    desktop = Desktop()
    home = root / "home"
    home.mkdir()
    prefs, state = home / "preferences.json", home / "state.json"
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(KOMA_HOME=str(home), KOMA_NO_CLIPBOARD="1", KOMA_DECODER_SW="1",
               NO_COLOR="1", RUST_LOG="info,app=debug,koma_frame=trace")
    results = []

    def launch(name, media=None, *, shortcut=None, resize=False, resume=False):
        logfile = root / f"{name}.log"
        command = [exe, media] if media else [exe]
        with logfile.open("xb") as log:
            proc = subprocess.Popen(command, env=env, stdout=log, stderr=subprocess.STDOUT,
                                    creationflags=subprocess.CREATE_NO_WINDOW)
            try:
                def wait(label, predicate):
                    deadline = time.monotonic() + 45
                    while proc.poll() is None and time.monotonic() < deadline:
                        text = logfile.read_text(encoding="utf-8", errors="replace")
                        if predicate(text):
                            return
                        time.sleep(.05)
                    raise RuntimeError(f"{name} exited or timed out waiting for {label}")

                wait("window", lambda _: desktop.window(proc.pid))
                hwnd = desktop.window(proc.pid)
                wait("first draw", lambda s: 'phase="render: первый AfterRendering' in s)
                if resize:
                    desktop.user.MoveWindow.argtypes = [wintypes.HWND] + [ctypes.c_int] * 5
                    require(desktop.owner(hwnd) == proc.pid and
                            desktop.user.MoveWindow(hwnd, 60, 60, 810, 640, True),
                            "Cannot resize test window")
                if media == video:
                    wait("video clock", lambda s: any(
                        samples[-1][1] > (4_500_000 if resume else 500_000)
                        for samples in draws(s).values()))
                elif media == audio:
                    wait("music start", lambda s: "аудио: трек запущен" in s)
                if resume:
                    wait("resume", lambda s: "requested resume" in s)
                if shortcut is not None:
                    key(desktop, hwnd, proc, shortcut)
                if media and not resume:
                    key(desktop, hwnd, proc, 32)  # Pause, then seek 5 seconds.
                    key(desktop, hwnd, proc, 39)
                    if media == video:
                        wait("paused seek", lambda s: 1 in draws(s))
                time.sleep(.5)  # Let posted inputs reach the event loop before WM_CLOSE.
                size = desktop.size(hwnd)
                require(desktop.owner(hwnd) == proc.pid and
                        desktop.user.PostMessageW(hwnd, 16, 0, 0), "Cannot close test window")
                require(proc.wait(timeout=45) == 0, f"{name} exit {proc.returncode}")
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
        text = logfile.read_text(encoding="utf-8", errors="replace")
        require(("requested resume" in text) == resume, f"{name} unexpected resume decision")
        require(" ERROR " not in text, f"{name} application error")
        row = dict(name=name, exit=proc.returncode, client_px=size, resume=resume)
        if media:
            recent = read(state)["recent"]
            require(Path(recent[0]["path"]) == media, f"{name} unexpected recent item")
            pos = recent[0]["position_us"]
            require(4_000_000 <= pos < recent[0]["duration_us"] - 3_000_000,
                    f"{name} missing or invalid saved position {pos}")
            row["position_us"] = pos
        results.append(row)
        print(json.dumps(row), flush=True)
        (root / "results.json").write_text(json.dumps(results, indent=2), encoding="utf-8")
        return size

    # A legacy document is upgraded on the first deliberate change. Use a
    # non-default accelerator to prove the live key map survives each launch.
    prefs.write_text(json.dumps(dict(version=0, volume=.6, speed=1.25, history=True,
                                     resume=True, shortcuts={"volume-down": "F6"},
                                     presets={"Quiet": {"preamp": -4.5}})), encoding="utf-8")
    size = launch("video", video, shortcut=0x75, resize=True)
    require(read(prefs)["version"] == 1 and math.isclose(read(prefs)["volume"], .5, abs_tol=.001),
            "Migration or custom command failed")
    require(read(state).get("window"), "No restorable window geometry")
    again = launch("video-resume", video, shortcut=0x75, resume=True)
    require(max(abs(a - b) for a, b in zip(size, again)) <= 2, "Window size changed on restart")
    saved = read(prefs)
    require(math.isclose(saved["volume"], .4, abs_tol=.001) and saved["speed"] == 1.25
            and saved["presets"]["Quiet"]["preamp"] == -4.5 and saved["hwaccel"],
            "Shortcut, rate, preset or temporary decoder override leaked across restarts")

    # Replace only the disposable copy. Same path, bytes, size and timestamps,
    # different file identity. The old bookmark must no longer apply.
    replacement = video.with_suffix(".replacement")
    shutil.copy2(video, replacement)
    replacement.replace(video)
    launch("video-replaced", video)
    launch("music", audio)
    launch("music-resume", audio, resume=True)
    require(len(read(state)["recent"]) == 2, "Duplicate or missing recent items")
    for label, blob in [("malformed", b'{"version":'), ("newer", b'{"version":999}')]:
        prefs.write_bytes(blob)
        state.write_bytes(blob)
        launch(label, shortcut=40)  # A real volume change must not overwrite recovery input.
        require(prefs.read_bytes() == state.read_bytes() == blob, f"{label} was overwritten")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("video", type=Path)
    parser.add_argument("audio", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    args = parser.parse_args()
    root = args.directory.resolve()
    root.mkdir(parents=True)
    video = root / ("video" + args.video.suffix)
    audio = root / ("music" + args.audio.suffix)
    shutil.copy2(args.video, video)
    shutil.copy2(args.audio, audio)
    exercise(root, args.exe.resolve(strict=True), video, audio)


if __name__ == "__main__":
    main()
