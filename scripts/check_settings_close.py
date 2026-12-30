"""Windows regression: open Settings on playing video with C, click its X once.
Use an unobscured test window, a known-good 15s+ clip and a fresh output directory.
No global mouse/keyboard events; only target the HWND of the isolated child.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import time

from bench_startup import Desktop
from check_seek_keys import key
from check_video_controls import draws


def exercise(root, exe, clip):
    desktop = Desktop()
    home = root / "home"
    home.mkdir(parents=True, exist_ok=False)
    prefs = home / "preferences.json"
    prefs.write_text(json.dumps(dict(version=1, update_policy=0, volume=0.0,
                                      history=False, remember_window=True, ui_scale=0)),
                     encoding="utf-8")
    logfile = root / "player.log"
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env.update(KOMA_HOME=str(home), KOMA_WIN="1080x760", KOMA_NO_CLIPBOARD="1",
               KOMA_DECODER_SW="1", NO_COLOR="1", RUST_LOG="info,koma_frame=trace")
    with logfile.open("xb") as output:
        proc = subprocess.Popen([exe, clip], env=env, stdout=output, stderr=subprocess.STDOUT,
                                creationflags=subprocess.CREATE_NO_WINDOW)

        def wait(predicate, label, timeout=8):
            until = time.monotonic() + timeout
            while proc.poll() is None and time.monotonic() < until:
                result = predicate()
                if result:
                    return result
                time.sleep(.04)
            raise RuntimeError(f"No {label}; see {logfile}")

        try:
            hwnd = wait(lambda: desktop.window(proc.pid), "visible test window", 30)
            def post(msg, wp=0, lp=0):
                if desktop.owner(hwnd) != proc.pid or not desktop.user.PostMessageW(hwnd, msg, wp, lp):
                    raise RuntimeError("Lost test window")

            def clock_started():
                frames = draws(logfile.read_text(encoding="utf-8", errors="replace")).get(0, ())
                return frames and frames[-1][1] > 600_000

            wait(clock_started, "advancing video clock", 30)
            w, h = desktop.size(hwnd)
            if abs(w / 1080 - h / 760) > .01:
                raise RuntimeError(f"Unexpected client size: {w}x{h}")
            scale = w / 1080

            def dialog_visible():
                if desktop.owner(hwnd) != proc.pid:
                    raise RuntimeError("Lost test window")
                dc = desktop.user.GetDC(hwnd)
                if not dc:
                    raise RuntimeError("Cannot sample test window")
                try:
                    # At this fixed logical size the rail starts at (70,40).
                    # Sample the rail and header surfaces, not the changing video.
                    for x, y, expected in ((74, 240, (16, 19, 29)),
                                           (540, 44, (20, 23, 34)),
                                           (865, 44, (20, 23, 34))):
                        value = desktop.pixel(dc, round(x * scale), round(y * scale))
                        if value == 0xFFFFFFFF:
                            raise RuntimeError("Cannot sample test window")
                        if any(abs(((value >> (8 * i)) & 255) - channel) > 3
                               for i, channel in enumerate(expected)):
                            return False
                    return True
                finally:
                    desktop.user.ReleaseDC(hwnd, dc)

            def click(x, y):
                point = (round(y * scale) << 16) | round(x * scale)
                post(0x0200, 0, point)  # WM_MOUSEMOVE
                post(0x0201, 1, point)  # one left-button down/up, no focus click
                post(0x0202, 0, point)

            def luminance(rgb):
                values = [i / 255 for i in rgb]
                linear = [i / 12.92 if i <= .04045 else ((i + .055) / 1.055) ** 2.4
                          for i in values]
                return sum(i * w for i, w in zip(linear, (.2126, .7152, .0722)))

            def check_checkbox_contrast(checked):
                if desktop.owner(hwnd) != proc.pid:
                    raise RuntimeError("Lost test window")
                dc = desktop.user.GetDC(hwnd)
                if not dc:
                    raise RuntimeError("Cannot sample test window")
                panel = luminance((20, 23, 34))

                def contrast(x, y):
                    color = desktop.pixel(dc, round(x * scale), round(y * scale))
                    if color == 0xFFFFFFFF:
                        raise RuntimeError("Cannot sample test window")
                    value = luminance([(color >> (8 * i)) & 255 for i in range(3)])
                    return (max(panel, value) + .05) / (min(panel, value) + .05)

                try:
                    # General checkbox label and square in the fixed-size dialog.
                    # Multiple raster samples tolerate text/edge antialiasing.
                    label = [contrast(x, y) for y in range(178, 194, 2)
                             for x in range(348, 525, 2)]
                    square = [contrast(x, y) for y in range(177, 196)
                              for x in range(318, 336)]
                    fill = [contrast(x, y) for y in (180, 191) for x in (322, 330)]
                    if sum(v >= 4.5 for v in label) < 10 or max(square) < 3:
                        raise RuntimeError("Low contrast on General checkbox label or square")
                    # Checked fill is accent, unchecked fill is dark with a visible edge.
                    if checked != (sum(v >= 3 for v in fill) >= 2):
                        raise RuntimeError("Checkbox visual state did not match preference")
                    print(f"Checkbox {'checked' if checked else 'unchecked'}: "
                          f"label max {max(label):.2f}:1, square max {max(square):.2f}:1",
                          flush=True)
                finally:
                    desktop.user.ReleaseDC(hwnd, dc)

            for cycle in range(1, 4):
                if dialog_visible():
                    raise RuntimeError("Expected unobscured playback before C")
                key(desktop, hwnd, proc, ord("C"))
                wait(dialog_visible, "visible Settings after C")
                time.sleep(.25)  # Allow the opening fade to finish.
                if cycle == 2:
                    check_checkbox_contrast(True)
                    click(327, 186)  # Remember window size, harmless in the isolated profile.
                    time.sleep(.3)
                    check_checkbox_contrast(False)
                    click(918, 682)  # General Settings Save.
                    wait(lambda: not json.loads(prefs.read_text(encoding="utf-8"))["remember_window"],
                         "saved remember_window=false")
                elif cycle == 3:
                    check_checkbox_contrast(False)  # Reopened state agrees with persisted setting.
                click(966, 78)
                time.sleep(.4)  # Longer than the closing fade.
                if dialog_visible():
                    click(966, 78)  # Diagnose only after recording the failed first click.
                    time.sleep(.4)
                    outcome = "also failed" if dialog_visible() else "closed Settings"
                    raise RuntimeError(f"Cycle {cycle}: first click failed; second {outcome}")
                print(f"Cycle {cycle}: C opened Settings; first click closed it.", flush=True)
            post(0x0010)  # WM_CLOSE, the isolated child only
            if proc.wait(timeout=15):
                raise RuntimeError("Player exit failed")
            if json.loads(prefs.read_text(encoding="utf-8"))["remember_window"]:
                raise RuntimeError("Changed preference did not survive clean exit")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("clip", type=Path)
    parser.add_argument("--exe", type=Path, required=True)
    args = parser.parse_args()
    exercise(args.directory.resolve(), args.exe.resolve(strict=True), args.clip.resolve(strict=True))
