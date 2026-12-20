"""Generate and validate the neutral BT.709 playback fixture. Needs FFmpeg with libx265."""
import json
from pathlib import Path
import struct
import subprocess
import sys

W, H = 256, 192
PATCHES = [(64, 512, 512), (940, 512, 512), (504, 512, 512), (324, 360, 800)]


def frame():
    data = bytearray()
    for c in range(3):
        w, h = (W, H) if c == 0 else (W // 2, H // 2)
        row = b"".join(struct.pack("<H", p[c]) * (w // 4) for p in PATCHES)
        data.extend(row * h)
    return bytes(data)


def main(path):
    # No overwrite. A low QP keeps the clip Main 10 for hardware decoding.
    subprocess.run([
        "ffmpeg", "-v", "error", "-n", "-f", "rawvideo", "-pixel_format", "yuv420p10le",
        "-video_size", f"{W}x{H}", "-framerate", "24", "-i", "pipe:0",
        "-c:v", "libx265", "-threads", "1", "-preset", "ultrafast",
        "-x265-params", "pools=1:frame-threads=1:qp=1:log-level=error",
        "-colorspace", "bt709", "-color_range", "tv", "-color_primaries", "bt709",
        "-color_trc", "iec61966-2-1", "-chroma_sample_location", "left", path,
    ], input=frame() * 48, check=True)
    stream = json.loads(subprocess.check_output([
        "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_streams", "-of", "json", path,
    ]))["streams"][0]
    for key, expected in {
        "profile": "Main 10", "pix_fmt": "yuv420p10le", "color_space": "bt709",
        "color_range": "tv", "color_primaries": "bt709", "color_transfer": "iec61966-2-1",
        "chroma_location": "left",
    }.items():
        if stream.get(key) != expected:
            raise ValueError(f"{key} expected {expected}, got {stream.get(key)}")
    decoded = subprocess.check_output([
        "ffmpeg", "-v", "error", "-threads", "1", "-i", path, "-frames:v", "1",
        "-pix_fmt", "yuv420p10le", "-f", "rawvideo", "pipe:1",
    ])
    points = []
    for i, patch in enumerate(PATCHES):
        values = []
        offset = 0
        for c, expected in enumerate(patch):
            w, h = (W, H) if c == 0 else (W // 2, H // 2)
            index = offset + (h // 2) * w + (2 * i + 1) * w // 8
            value, = struct.unpack_from("<H", decoded, 2 * index)
            if abs(value - expected) > 2:
                raise ValueError(f"patch {i} channel {c} expected {expected}, got {value}")
            values.append(value)
            offset += w * h
        points.append(values)
    print(path, stream["profile"], stream["pix_fmt"], points)


if __name__ == "__main__":
    if len(sys.argv) != 2 or Path(sys.argv[1]).suffix.lower() != ".mkv":
        raise SystemExit("usage: python3 scripts/color_fixture.py NEW_FILE.mkv")
    main(Path(sys.argv[1]).absolute())
