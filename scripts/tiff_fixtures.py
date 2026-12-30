"""Generate deterministic, disposable Classic TIFF fixtures without dependencies."""

import argparse
import hashlib
import json
import struct
import zlib
from pathlib import Path


def pack(fmt, *items):
    return struct.pack("<" + fmt, *items)


def write_tiff(path, pages, bad_page=None):
    """Page = width, height, samples, depth, orientation, full raw raster."""
    result = bytearray(b"II" + pack("HI", 42, 8))
    previous_link = None
    for i, (w, h, samples, bits, orientation, raster) in enumerate(pages):
        if len(result) % 2:
            result.append(0)
        if previous_link is not None:
            struct.pack_into("<I", result, previous_link, len(result))
        start = len(result)
        strip = start + 2 + 12 * 12 + 4 + (6 if samples == 3 else 0)
        entries = [
            (256, 4, 1, w), (257, 4, 1, h),
            (258, 3, samples, strip - 6 if samples == 3 else bits),
            (259, 3, 1, 1), (262, 3, 1, 2 if samples == 3 else 1),
            (273, 4, 1, 0x7ffffff0 if i == bad_page else strip),
            (274, 3, 1, orientation), (277, 3, 1, samples),
            (278, 4, 1, h), (279, 4, 1, len(raster)),
            (284, 3, 1, 1), (339, 3, 1, 1),
        ]
        result.extend(pack("H", len(entries)))
        for entry in entries:
            result.extend(pack("HHII", *entry))
        previous_link = len(result)
        result.extend(pack("I", 0))
        if samples == 3:
            result.extend(pack("HHH", bits, bits, bits))
        result.extend(raster)
    path.write_bytes(result)


def rgb(w, h, color, orientation=1):
    return w, h, 3, 8, orientation, bytes(color) * (w * h)


def write_png(path, w, h, color):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(
            ">I", zlib.crc32(tag + data)
        )
    path.write_bytes(b"\x89PNG\r\n\x1a\n" + chunk(
        b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    ) + chunk(b"IDAT", zlib.compress((b"\0" + bytes(color) * w) * h))
        + chunk(b"IEND", b""))


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def generate(root):
    root.mkdir(parents=True, exist_ok=False)
    images = root / "input"
    images.mkdir()
    red, green, purple, yellow, cyan = (
        (230, 35, 40), (22, 185, 78), (120, 45, 205), (242, 194, 27), (10, 160, 225)
    )
    w, h = 47, 29
    # Orientation 6: clockwise. The left purple source half becomes the top.
    oriented = (w, h, 3, 8, 6, (
        bytes(purple) * (w // 2) + bytes(yellow) * (w - w // 2)) * h)
    pages = [rgb(64, 40, red), rgb(64, 40, green), oriented]
    write_tiff(images / "01-pages.tif", pages)
    write_tiff(images / "03-single.tif", [rgb(64, 40, cyan)])
    write_png(images / "02-other.png", 55, 33, cyan)
    gray = [0x0102, 0x0199, 0x8080, 0xfffe]
    write_tiff(images / "04-gray16.tiff", [(4, 3, 1, 16, 1, pack("4H", *gray) * 3)])
    write_tiff(images / "05-proxy.tiff", [rgb(3400, 2600, red), rgb(3400, 2600, green)])
    write_tiff(images / "06-bad-second.tif", pages[:2], bad_page=1)
    (images / "07-invalid.tif").write_bytes(b"II" + pack("HI", 42, 0x7ffffffe))
    # Replacement fixture stays outside input to avoid changing file navigation.
    write_tiff(root / "replacement.tif", [rgb(65, 41, cyan)])
    (root / "home").mkdir()
    (root / "output").mkdir()
    manifest = {
        "sha256": {p.relative_to(root).as_posix(): sha(p) for p in sorted(images.iterdir())}
        | {"replacement.tif": sha(root / "replacement.tif")},
        "outputs": {
            "p0.png": [64, 40, [[0, 0, *red]]],
            "p1.png": [64, 40, [[0, 0, *green], [63, 39, *green]]],
            "p2.png": [29, 47, [[0, 0, *purple], [28, 46, *yellow]]],
            "proxy-p1.png": [3400, 2600, [[0, 0, *green], [3399, 2599, *green]]],
        },
        "gray16_first_row": gray,
        "valid_page_indices": [0, 1, 2],
    }
    (root / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("new_root", type=Path, help="must not already exist")
    generate(cli.parse_args().new_root.resolve())
