"""Build unsigned Windows x64 internal candidates from the audited MSVC release."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
import tomllib
import zipfile

from runtime_pe import inventory


ROOT = Path(__file__).resolve().parents[1]
README = """Koma for Windows x64
Unsigned internal test candidate. Public distribution is blocked.

Extract the entire ZIP into a new trusted folder. Keep all DLLs beside
Koma.exe. Open Koma.exe and press O to select a file, or drop a local
file onto the window. Press C to open Settings. Under General, choose Default Apps and confirm
the desired file types in Windows. Setup registers selected groups.

New installed profiles check GitHub daily, download verified updates and
install at safe exit. RC builds use Preview. Choose Manual or Notify in
Settings to opt out. Installation requires the installed version.
Use disposable copies when testing edits.

Requires a working OpenGL driver, Vulkan loader and Microsoft Visual C++
v14 x64 runtime. Preferences and session data use your Windows profile.
Removing the extracted folder leaves that profile and your media intact.

Video and compressed audio export need separate trusted command-line tools.
Install FFmpeg and FFprobe together using a trusted distribution that
adds them to PATH, then restart Koma. Alternatively use KOMA_TOOLS_DIR
with an absolute path. Keep extra files outside the installation folder.
Playback uses the included DLLs. No external tools are downloaded automatically.

Use the separate Koma setup executable for per-user installation and
updates. Windows requires your consent to change default applications.
Keep personal files outside the installation directory.

Koma-owned code and original assets are licensed under GPL-3.0-only.
See LICENSE.txt and THIRD-PARTY-NOTICES.txt. No warranty is provided.
"""


def digest(data):
    return hashlib.sha256(data).hexdigest()


def extensions():
    source = (ROOT / "src/router.rs").read_text("utf8")
    values = set()
    for kind in ("IMAGE", "AUDIO", "VIDEO"):
        block = re.search(rf"const {kind}_EXTS:.*?= &\[(.*?)\];", source, re.S)
        if not block or not (items := re.findall(r'"([a-z0-9]+)"', block[1])):
            raise ValueError(f"Cannot read {kind} extensions")
        values.update(f"{kind.lower()}:{item}" for item in items)
    return ("\n".join(sorted(values)) + "\n").encode()


def runtime(args):
    pe = inventory(args.exe, args.prefix, args.cache)
    if pe != json.loads(args.pe.read_bytes()):
        raise ValueError("PE inventory changed since audit")
    files = {}
    for item in pe["files"]:
        dll = item["source"]
        name = item["name"] if dll else "Koma.exe"
        data = (args.prefix / dll if dll else args.exe).read_bytes()
        if digest(data) != item["sha256"]:
            raise ValueError(f"Runtime changed since audit: {name}")
        files[name] = data

    for name in ("THIRD-PARTY-NOTICES.txt", "sbom.json"):
        files[name] = (args.notices / name).read_bytes()
    components = json.loads(files["sbom.json"])["components"]
    hashes = {(c["name"], h["content"]) for c in components
              for h in c.get("hashes", []) if h["alg"] == "SHA-256"}
    if any((f["name"], f["sha256"]) not in hashes for f in pe["files"] if f["source"]):
        raise ValueError("SBOM does not cover the staged DLLs")
    references = set(re.findall(r" -> licenses/([0-9a-f]{64})\.txt$",
                                files["THIRD-PARTY-NOTICES.txt"].decode(), re.M))
    if not references:
        raise ValueError("Missing license references")
    for key in references:
        name = f"licenses/{key}.txt"
        data = (args.notices / name).read_bytes()
        if digest(data) != key:
            raise ValueError(f"Incorrect license digest: {key}")
        files[name] = data

    package = tomllib.loads((ROOT / "Cargo.toml").read_text("utf8"))["package"]
    key = (ROOT / "packaging/windows/update-public.xml").read_bytes()
    if args.trust_sha256 != digest(key) or args.updater.read_bytes().count(key) != 1:
        raise ValueError("Update helper does not contain the approved trust anchor")
    info = dict(update_public_sha256=digest(key), repository="Mai-kun/Koma", product="Koma", id="org.koma.Koma", version=package["version"],
                revision=args.revision, target="x86_64-pc-windows-msvc", profile="release",
                signed=False, public_distribution=False, bundled_cli=False, runtime=pe)
    files["BUILD-INFO.json"] = (json.dumps(info, indent=2, sort_keys=True) + "\n").encode()
    files["LICENSE.txt"] = (ROOT / "LICENSE").read_bytes()
    files["README.txt"] = README.encode()
    files["KomaUpdate.exe"] = args.updater.read_bytes()
    files["extensions.txt"] = extensions()
    files["MANIFEST.sha256"] = "".join(
        f"{digest(files[name])}  {name}\n" for name in sorted(files)
    ).encode()
    return {"Koma/" + name: data for name, data in files.items()}


def archive(path, files, revision):
    # Explicit ZipInfo fixes timestamps and avoids leaking source file attributes.
    with zipfile.ZipFile(path, "x") as z:
        z.comment = revision.encode()
        for name in sorted(files):
            z.writestr(zipfile.ZipInfo(name), files[name], zipfile.ZIP_DEFLATED, 1)
    with zipfile.ZipFile(path) as z:
        if z.namelist() != sorted(files) or z.comment != revision.encode():
            raise ValueError("Archive index mismatch")
        for name, data in files.items():
            if digest(z.read(name)) != digest(data):
                raise ValueError(f"Bad archive entry: {name}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("out", "prefix", "pe", "notices"):
        parser.add_argument(name, type=Path)
    parser.add_argument("revision")
    parser.add_argument("--exe", type=Path, default=ROOT / "target/release/media-player.exe")
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--trust-sha256", required=True)
    parser.add_argument("--updater", type=Path, required=True)
    args = parser.parse_args()
    if not re.fullmatch("[a-f0-9]{40}", args.revision):
        parser.error("Provide the full production commit ID")
    files = runtime(args)
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.out) as tmp:
        path = Path(tmp) / f"Koma-windows-x64-portable-{args.revision[:7]}.zip"
        archive(path, files, args.revision)
        for path in sorted(Path(tmp).iterdir()):
            os.link(path, args.out / path.name)  # Exclusive publication on local NTFS.
            with path.open("rb") as stream:
                print(hashlib.file_digest(stream, "sha256").hexdigest(), path.name,
                      path.stat().st_size)


if __name__ == "__main__":
    main()
