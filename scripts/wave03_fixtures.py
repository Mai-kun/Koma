"""Disposable Wave 03 media. Requires ffmpeg and ffprobe on PATH.

python scripts/wave03_fixtures.py generate target/wave03/fixtures
python scripts/wave03_fixtures.py codecs target/wave03/codecs
python scripts/wave03_fixtures.py check target/wave03/fixtures
python scripts/wave03_fixtures.py check export.png --size 359x641 --reference alpha.png --transform transpose=clock
"""

import argparse
import hashlib
import json
import struct
import subprocess
import zlib
from pathlib import Path


TRACKS = {"01.flac": "flac", "02.mp3": "libmp3lame", "03.m4a": "aac", "04.ogg": "libvorbis"}


def ffmpeg(*args):
    return subprocess.check_output([
        "ffmpeg", "-v", "error", "-xerror", "-nostdin", "-n", "-filter_threads", "1",
        "-threads", "1", *args,
    ])


def probe(path):
    return json.loads(subprocess.check_output([
        "ffprobe", "-v", "error", "-show_streams", "-show_format", "-of", "json", path
    ]))


def png(width, height, depth):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    header = struct.pack(">IIBBBBB", width, height, depth, 6, 0, 0, 0)
    rows = bytearray()
    maximum = (1 << depth) - 1
    pack = struct.Struct(">4H" if depth == 16 else "4B").pack
    for y in range(height):
        rows.append(0)
        for x in range(width):
            # Independent ramps, high-frequency detail and hidden RGB under zero alpha.
            rows.extend(pack(x * maximum // (width - 1), y * maximum // (height - 1),
                             (x * 193 + y * 373) & maximum, (x * 5 // width) * maximum // 4))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def generate(root):
    root.mkdir(parents=True, exist_ok=False)
    images, audio = root / "images", root / "audio"
    images.mkdir()
    audio.mkdir()
    alpha = images / "alpha.png"
    alpha.write_bytes(png(641, 359, 8))
    (images / "rgba16.png").write_bytes(png(257, 129, 16))
    jpeg = ffmpeg("-i", alpha, "-frames:v", "1", "-pix_fmt", "yuvj444p",
                  "-c:v", "mjpeg", "-threads", "1", "-f", "image2pipe", "-")
    # APP1 TIFF little endian, one SHORT Orientation=6 (90 degrees clockwise).
    exif = b"Exif\0\0II" + struct.pack("<HIHHHIII", 42, 8, 1, 0x112, 3, 1, 6, 0)
    (images / "exif.jpg").write_bytes(
        jpeg[:2] + b"\xff\xe1" + struct.pack(">H", len(exif) + 2) + exif + jpeg[2:])

    for number, (name, encoder) in enumerate(TRACKS.items(), 1):
        # Two-second alternating soft/loud sections make waveform alignment visible.
        pitch = 110 * (number + 1)
        signal = "|".join(f"(0.08+0.42*mod(floor(t/2)\\,2))*sin(2*PI*{hz}*t)"
                          for hz in (pitch, pitch + 110))
        args = ["-f", "lavfi", "-i", f"aevalsrc={signal}:s=48000:d=16"]
        if name.endswith(".ogg"):
            args += ["-map", "0:a", "-fflags", "+bitexact"]
        else:
            cover = root / f"cover-{number}.jpg"
            ffmpeg("-i", alpha, "-vf", f"scale=320:320,hue=h={number * 90}",
                   "-frames:v", "1", "-threads", "1", "-update", "1", cover)
            args += ["-i", cover, "-map", "0:a", "-map", "1:v", "-c:v", "copy",
                     "-disposition:v", "attached_pic", "-metadata:s:v", "comment=Cover (front)"]
        ffmpeg(*args, "-c:a", encoder, "-threads", "1", "-metadata", "artist=Koma",
               "-metadata", f"title=Pulse {number}", "-metadata", "album=Wave 03", audio / name)


def pixels(path, fmt, transform="null"):
    return ffmpeg("-i", path, "-vf", transform, "-frames:v", "1", "-pix_fmt", fmt,
                  "-threads", "1", "-f", "rawvideo", "-")


def check_image(path, size=None, reference=None, transform="null"):
    stream = probe(path)["streams"][0]
    actual = f"{stream['width']}x{stream['height']}"
    if size and size != actual:
        raise ValueError(f"{path}: expected {size}, got {actual}")
    fmt = "rgba64be" if stream["pix_fmt"] == "rgba64be" else "rgba"
    data = pixels(path, fmt)
    if not data or (reference and data != pixels(reference, fmt, transform)):
        raise ValueError(f"{path}: empty or mismatched pixels")
    print(path, actual, stream["pix_fmt"], "decoded", fmt, hashlib.sha256(data).hexdigest())
    return stream["pix_fmt"]


def check(root):
    images = root / "images"
    for name, width, height, depth, fmt in (
            ("alpha.png", 641, 359, 8, "rgba"), ("rgba16.png", 257, 129, 16, "rgba64be")):
        path = images / name
        if (check_image(path, f"{width}x{height}") != fmt
                or path.read_bytes() != png(width, height, depth)):
            raise ValueError(f"Unexpected image content in {path}")
    photo = images / "exif.jpg"
    check_image(photo, "641x359")
    raw = ffmpeg("-noautorotate", "-i", photo, "-vf", "transpose=clock", "-frames:v", "1",
                 "-pix_fmt", "rgba", "-f", "rawvideo", "-")
    if pixels(photo, "rgba") != raw:
        raise ValueError("Unexpected EXIF orientation")
    for number, name in enumerate(TRACKS, 1):
        path = root / "audio" / name
        streams = probe(path)["streams"]
        track, = [s for s in streams if s["codec_type"] == "audio"]
        covers = [s for s in streams if s["disposition"]["attached_pic"]]
        if (track["sample_rate"], track["channels"], len(covers)) != ("48000", 2, int(number < 4)):
            raise ValueError(f"Unexpected stream layout in {path}")
        if covers and pixels(path, "rgba") != pixels(root / f"cover-{number}.jpg", "rgba"):
            raise ValueError(f"Cover mismatch in {path}")
        pcm = ffmpeg("-i", path, "-map", "0:a", "-f", "s16le", "-")
        # Inspect 100 ms of left-channel PCM halfway through each two-second section.
        peaks = [max(struct.unpack_from("<9600h", pcm, second * 48000 * 4)[::2])
                 for second in range(1, 16, 2)]
        if abs(len(pcm) / 192000 - 16) > 0.1 or not all(
                (1500 < peak < 4000 if i % 2 == 0 else 12000 < peak < 21000)
                for i, peak in enumerate(peaks)):
            raise ValueError(f"Unexpected duration or waveform in {path}: {peaks}")
        print(path, track["codec_name"], len(pcm) / 192000, "s, covers", len(covers), "peaks", peaks)


def codecs(root):
    """Generate an independent decoder corpus with odd dimensions and mono Opus."""
    root.mkdir(parents=True, exist_ok=False)
    src = root / "pattern.png"
    src.write_bytes(png(73, 49, 8))
    for extension, encoder in (("webp", "libwebp"), ("jxl", "libjxl"), ("qoi", "qoi"),
                               ("bmp", "bmp"), ("hdr", "hdr"), ("pgm", "pgm"),
                               ("ppm", "ppm"), ("pam", "pam"), ("pfm", "pfm")):
        path = root / f"pattern.{extension}"
        ffmpeg("-i", src, "-frames:v", "1", "-threads", "1", "-c:v", encoder,
               "-f", "image2", "-update", "1", path)
        check_image(path, "73x49")
    (root / "pattern.ff").write_bytes(b"farbfeld" + struct.pack(">II", 73, 49)
                                      + pixels(src, "rgba64be"))
    ffmpeg("-f", "lavfi", "-i", "sine=frequency=330:sample_rate=44100:duration=5",
           "-ac", "1", "-c:a", "libopus", root / "mono.opus")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("generate").add_argument("path", type=Path)
    commands.add_parser("codecs").add_argument("path", type=Path)
    inspect = commands.add_parser("check")
    inspect.add_argument("path", type=Path)
    inspect.add_argument("--size")
    inspect.add_argument("--reference", type=Path)
    inspect.add_argument("--transform", default="null", help="FFmpeg filter applied to reference")
    args = parser.parse_args()
    if args.action == "generate":
        generate(args.path)
        check(args.path)
    elif args.action == "codecs":
        codecs(args.path)
    elif args.path.is_dir():
        check(args.path)
    else:
        check_image(args.path, args.size, args.reference, args.transform)
