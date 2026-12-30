"""Run an isolated Koma TIFF QA session or validate collected evidence (Windows)."""

import argparse
import base64
import html
import json
import os
import subprocess
from pathlib import Path

from tiff_fixtures import sha


CASES = (
    "Normal EN: open 01-pages.tif. Capture 1/3, 2/3 (green), 3/3 (portrait), "
    "then back 2/3 and 1/3 (red). Verify bounds and that page stays confirmed while busy.",
    "At page 2/3, use Copy. Verify clipboard image dimensions and pixel color; "
    "repeat on page 3/3 independently. Export p0.png, p1.png and p2.png with Save As.",
    "Open 05-proxy.tiff, select page 2/2 and export proxy-p1.png; must remain green and full size.",
    "Page controls hidden for 02-other.png and 03-single.tif; file navigation must stay file-based.",
    "Use 06-bad-second.tif: first page opens; attempt page 2/2, verify error and 1/2 red restored. "
    "If WIC rejects file on initial load, record that and use the replacement case for a failed switch.",
    "Use a separate disposable copy of 01-pages.tif outside input, open, then atomically replace "
    "its path with a copy of replacement.tif; selecting next must not relabel or replace the old view.",
    "Check malformed 07-invalid.tif rejects safely. Out-of-range and Gray16 exact precision require native tests.",
    "Rapidly request next page and then open 02-other.png, preferably from 05-proxy.tiff; "
    "prove the delayed result did not override the newer open. Repeat if timing unobserved.",
    "Try Save As onto source or existing output and verify rejection/identical SHA; also check "
    "editing and destructive actions are unavailable in all reachable menu/shortcut paths.",
    "RU and narrow/fractional scaling: capture controls at page 2/3, verify fit and visible labels. "
    "Use app settings for localization. Avoid changing system DPI.",
)


def check_png(path, expected):
    w, h, samples = expected
    coords = ";".join("Test-Pixel " + " ".join(map(str, point)) for point in samples)
    command = (
        "Add-Type -AssemblyName System.Drawing; "
        '$image = [Drawing.Bitmap]::new($env:KOMA_QA_IMAGE); try { '
        f"if ($image.Width -ne {w} -or $image.Height -ne {h}) "
        '{ throw "Incorrect image size: $($image.Width) x $($image.Height)" }; '
        "function Test-Pixel($x,$y,$r,$g,$b) { $p=$image.GetPixel($x,$y); "
        'if ($p.R -ne $r -or $p.G -ne $g -or $p.B -ne $b -or $p.A -ne 255) '
        '{ throw "Incorrect pixel at ($x,$y): $p" } }; '
        + coords + " } finally { $image.Dispose() }"
    )
    subprocess.run(
        ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", command],
        env=os.environ | {"KOMA_QA_IMAGE": str(path)}, check=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    actions = parser.add_mutually_exclusive_group(required=True)
    actions.add_argument("--launch", type=Path, metavar="KOMA_EXE")
    actions.add_argument("--verify", action="store_true")
    parser.add_argument("--scale")
    args = parser.parse_args()
    root = args.root.resolve(strict=True)
    manifest = json.loads((root / "manifest.json").read_text(encoding="utf-8"))
    for name, digest in manifest["sha256"].items():
        if sha(root / name) != digest:
            raise SystemExit(f"Fixture changed: {name}")
    if args.launch:
        env = os.environ | {"KOMA_HOME": str(root / "home")}
        if args.scale:
            env["SLINT_SCALE_FACTOR"] = args.scale
        else:
            env.pop("SLINT_SCALE_FACTOR", None)
        exe = args.launch.resolve(strict=True)
        for i, case in enumerate(CASES, 1):
            print(f"{i}. {case}", flush=True)
        subprocess.run([str(exe), str(root / "input" / "01-pages.tif")],
                       cwd=root, env=env, check=True)
        return
    results = []
    for name, expected in manifest["outputs"].items():
        output = root / "output" / name
        check_png(output, expected)
        results.append(f"{name}: dimensions, sampled RGBA and file SHA-256 verified ({sha(output)})")
    shots = sorted((root / "screenshots").glob("*.png"))
    report = (
        '<!doctype html><meta charset="utf-8"><title>Koma TIFF QA</title>'
        '<style>body{font:16px system-ui;max-width:1100px;margin:auto}img{max-width:100%}</style>'
        "<h1>Koma TIFF QA</h1><p>Fixture source SHA-256 unchanged. "
        "Manual scenarios are not automatically graded.</p><ul>"
        + "".join(f"<li>{html.escape(x)}</li>" for x in results)
        + "</ul><h2>Manual scenarios</h2><ol>"
        + "".join(f"<li>{html.escape(x)}</li>" for x in CASES)
        + "</ol><h2>Collected screenshots</h2>"
        + ("".join(
            f'<figure><img src="data:image/png;base64,{base64.b64encode(p.read_bytes()).decode("ascii")}">'
            f"<figcaption>{html.escape(p.name)}</figcaption></figure>" for p in shots
        ) or "<p>No screenshot evidence collected.</p>")
    )
    (root / "report.html").write_text(report, encoding="utf-8")
    print(f"PASS: source hashes and {len(results)} selected-page PNG exports. {root / 'report.html'}")


if __name__ == "__main__":
    main()
