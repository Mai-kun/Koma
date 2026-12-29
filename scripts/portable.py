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

from runtime_pe import combined_inventory, direct


ROOT = Path(__file__).resolve().parents[1]
README = """Koma for Windows x64
{status}

Extract the entire ZIP into a new trusted folder. Keep all files in their
original directories. Open Koma.exe and press O to select a file, or drop a local
file onto the window. Press C to open Settings. In the installed application,
open General, select File formats and apply your choice. Confirm the default
for each extension in Windows. Portable copies cannot change registration.

New installed profiles check GitHub daily, download verified updates and
install on safe exit. Choose manual checks or notifications only in Settings
to opt out of automatic downloads. Portable copies require manual updates.
Use disposable copies when testing edits.

Requires a working OpenGL driver{vulkan} and Microsoft Visual C++
v14 x64 runtime. Preferences and session data use your Windows profile.
Removing the extracted folder leaves that profile and your media intact.

{export}
Playback uses the DLLs beside Koma.exe. No external tools are downloaded automatically.

Use the separate Koma setup executable for per-user installation and
updates. Windows requires your consent to change default applications.
Keep personal files outside the installation directory.

Koma-owned code and original assets are licensed under GPL-3.0-only.
See LICENSE.txt and THIRD-PARTY-NOTICES.txt. No warranty is provided.
"""

BUNDLED = """Video and compressed audio export use FFmpeg and FFprobe in tools/.
Keep their private DLLs in tools/ and separate from the playback DLLs."""
EXTERNAL = """Video and compressed audio export need separate trusted command-line tools.
Install FFmpeg and FFprobe together using a trusted distribution that
adds them to PATH, then restart Koma. Alternatively use KOMA_TOOLS_DIR
with an absolute path. Keep extra files outside the installation folder."""
CLI = {"ffmpeg.exe", "ffprobe.exe"}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def extensions():
    source = (ROOT / "src/router.rs").read_text("utf8")
    values = set()
    for kind in ("IMAGE", "AUDIO", "VIDEO"):
        block = re.search(rf"const {kind}_EXTS:.*?= &\[(.*?)\];", source, re.S)
        # WIC-only formats are part of the Windows package inventory.
        if not block or not re.fullmatch(r'(?:\s*"[a-z0-9]+"\s*,)+\s*', block[1].replace('#[cfg(windows)]', '')):
            raise ValueError(f"Cannot read {kind} extensions")
        for item in re.findall(r'"([a-z0-9]+)"', block[1]):
            if any(row.endswith(":" + item) for row in values):
                raise ValueError(f"Duplicate media extension {item}")
            values.add(f"{kind.lower()}:{item}")
    return ("\n".join(sorted(values)) + "\n").encode()


def images(pe, exe, prefix):
    """Keep the CLI and playback DLLs in independent loader directories."""
    files = {}
    names = set()
    prefix = prefix.resolve()
    for folder, items in (("", pe["files"]), ("tools/", pe.get("tools", {}).get("files", []))):
        for item in items:
            name, source = item["name"], item["source"]
            if source is None and not folder and name == exe.name:
                target, path = "Koma.exe", exe
            else:
                directory = "tools/bin/" if folder else "ffmpeg/bin/"
                if folder and name in CLI:
                    allowed = {directory + name}
                elif (re.fullmatch(r"[a-z0-9_-][a-z0-9_+.-]{0,100}\.dll", name, re.I | re.ASCII)
                      and not re.match(r"(con|prn|aux|nul|com[0-9]|lpt[0-9])\.", name, re.I)):
                    allowed = {directory + name, "ucrt64/bin/" + name}
                else:
                    raise ValueError(f"Invalid runtime name: {name}")
                if source not in allowed:
                    raise ValueError(f"Invalid source for {folder}{name}")
                target, path = folder + name, direct(prefix / source)
            if target.lower() in names:
                raise ValueError(f"Duplicate runtime path: {target}")
            names.add(target.lower())
            data = path.read_bytes()
            if digest(data) != item["sha256"]:
                raise ValueError(f"Runtime changed since audit: {target}")
            files[target] = data
    if "Koma.exe" not in files or ("tools" in pe and any("tools/" + name not in files for name in CLI)):
        raise ValueError("Missing audited executable")
    return files


def public_candidate(revision, version):
    if not os.getenv("KOMA_CLEARED_REVISION"):
        return False
    expected = dict(GITHUB_REPOSITORY="Mai-kun/Koma", GITHUB_REF="refs/tags/v" + version,
                    GITHUB_REF_PROTECTED="true", GITHUB_ACTIONS="true", GITHUB_SHA=revision,
                    KOMA_CLEARED_REVISION=revision)
    if any(os.getenv(key) != value for key, value in expected.items()):
        raise ValueError("Public distribution clearance is not for this protected build")
    return True


def runtime(args):
    pe = combined_inventory(args.exe, args.prefix, args.cache)
    if pe != json.loads(args.pe.read_bytes()):
        raise ValueError("PE inventory changed since audit")
    if os.getenv("KOMA_CLEARED_REVISION") and pe.get("codec_profile") != "system":
        raise ValueError("Public builds require the Windows system codec profile")
    files = images(pe, args.exe, args.prefix)
    native = {(name, digest(data)) for name, data in files.items() if name != "Koma.exe"}

    for name in ("THIRD-PARTY-NOTICES.txt", "sbom.json"):
        files[name] = (args.notices / name).read_bytes()
    components = json.loads(files["sbom.json"])["components"]
    hashes = {(c["name"], h["content"]) for c in components
              for h in c.get("hashes", []) if h["alg"] == "SHA-256"}
    notices = files["THIRD-PARTY-NOTICES.txt"].decode()
    declared = {line.partition(" ")[0] for line in notices.splitlines()}
    if native - hashes or any(name not in declared for name, _ in native):
        raise ValueError("Missing runtime binary in SBOM or notices")
    references = set(re.findall(r" -> licenses/([0-9a-f]{64})\.txt$", notices, re.M))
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
    updater = args.updater.read_bytes()
    if args.trust_sha256 != digest(key) or updater.count(key) != 1:
        raise ValueError("Update helper does not contain the approved trust anchor")
    info = dict(update_public_sha256=digest(key), repository="Mai-kun/Koma", product="Koma", id="org.koma.Koma", version=package["version"],
                revision=args.revision, target="x86_64-pc-windows-msvc", profile="release",
                signed=False, public_distribution=public_candidate(args.revision, package['version']), bundled_cli="tools" in pe, runtime=pe)
    files["BUILD-INFO.json"] = (json.dumps(info, indent=2, sort_keys=True) + "\n").encode()
    files["LICENSE.txt"] = (ROOT / "LICENSE").read_bytes()
    vulkan = any("vulkan-1.dll" in group["prerequisites"] for group in
                 [pe] + ([pe["tools"]] if "tools" in pe else []))
    status = ("Unsigned Windows build. Verify the installer attestation before installing."
              if info["public_distribution"] else "Internal test candidate. Public distribution is blocked.")
    export = BUNDLED if "tools" in pe else EXTERNAL
    if pe.get("codec_profile") == "system":
        export += """
H.264 (8-bit), HEVC and AAC use installed Windows codecs. Windows N needs
Media Feature Pack. HEVC requires a compatible decoder. Hi10P is unsupported.
Export availability depends on the installed encoders and graphics driver."""
    files["README.txt"] = README.format(status=status, vulkan=", Vulkan loader" if vulkan else "",
                                        export=export).encode()
    files["KomaUpdate.exe"] = updater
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
