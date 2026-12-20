"""Verify the four neutral patch centers in an actual Koma capture or F12 PNG."""
import argparse
from pathlib import Path
import struct
import subprocess

REFERENCE = [(0, 0, 0), (255, 255, 255), (128, 128, 128), (205, 45, 0)]


def check(path, snapshot):
    with path.open("rb") as f:
        header = f.read(24)
    if not header.startswith(b"\x89PNG\r\n\x1a\n") or header[12:16] != b"IHDR":
        raise ValueError(f"{path} is not a PNG")
    w, h = struct.unpack_from(">II", header, 16)
    if snapshot and (w, h) != (256, 192):
        raise ValueError(f"Expected a native 256 x 192 snapshot, got {w} x {h}")
    rgb = subprocess.check_output([
        "ffmpeg", "-nostdin", "-v", "error", "-threads", "1", "-i", path,
        "-frames:v", "1", "-pix_fmt", "rgb24", "-f", "rawvideo", "pipe:1",
    ])
    if len(rgb) != w * h * 3:
        raise ValueError("Incomplete RGB frame")
    # Koma Auto aspect fits and centers the 4:3 fixture inside the framebuffer.
    width = min(w, h * 4 / 3)
    samples = []
    for i in range(4):
        x = int((w - width) / 2 + width * (2 * i + 1) / 8)
        offset = 3 * ((h // 2) * w + x)
        samples.append(tuple(rgb[offset:offset + 3]))
    error = max(abs(a - b) for p, q in zip(samples, REFERENCE) for a, b in zip(p, q))
    print(path, (w, h), samples, "max error", error)
    if error > 3:
        raise ValueError("Main 10 patch error exceeds three 8-bit codes")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--snapshot", action="store_true", help="require native dimensions")
    parser.add_argument("files", nargs="+", type=Path)
    args = parser.parse_args()
    for path in args.files:
        check(path, args.snapshot)
