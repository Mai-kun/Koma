"""Prepare versioned assets and exact bytes for offline RSA/SHA-256 signing."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import tomllib
import zipfile


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def prepare(candidate, out, revision, channel, tag, *, require_public=False):
    version = tomllib.loads(Path("Cargo.toml").read_text("utf8"))["package"]["version"]
    if not re.fullmatch("[0-9a-f]{40}", revision) or tag != "v" + version:
        raise ValueError("Expected the Cargo version tag and a full Git revision")
    if channel != ("preview" if "-" in version.partition("+")[0] else "stable"):
        raise ValueError("Release channel and version disagree")

    stem = f"Koma-{version}-windows-x64"
    setup = out / (stem + "-setup.exe")
    portable = out / (stem + "-portable.zip")
    out.mkdir(parents=True, exist_ok=False)
    for kind, asset in (("setup", setup), ("portable", portable)):
        name = f"Koma-windows-x64-{kind}-{revision[:7]}{asset.suffix}"
        shutil.copyfile(candidate / name, asset)
    notices = out / "THIRD-PARTY-NOTICES.txt"
    shutil.copyfile(candidate / "notices" / notices.name, notices)
    public = Path("packaging/windows/update-public.xml")
    pin = sha256(public)
    with zipfile.ZipFile(portable) as archive:
        info = json.loads(archive.read("Koma/BUILD-INFO.json"))
        if require_public and info.get("public_distribution") is not True:
            raise ValueError("Internal package cannot be uploaded")
        if (archive.testzip() or archive.comment != revision.encode()
                or info["revision"] != revision or info["version"] != version
                or info["update_public_sha256"] != pin or info["repository"] != "Mai-kun/Koma"
                or archive.read("Koma/KomaUpdate.exe").count(public.read_bytes()) != 1
                or info["target"] != "x86_64-pc-windows-msvc"
                or archive.read("Koma/" + notices.name) != notices.read_bytes()):
            raise ValueError("Portable metadata or notices do not match")
    if not 256 <= setup.stat().st_size <= 512 * 1024**2:
        raise ValueError("Invalid installer length")
    # Keep exactly the nine fields accepted by Trust.VerifyManifest.
    manifest = dict(repository="Mai-kun/Koma", version=version, channel=channel,
                    arch="x64", minimumBuild=19041, revision=revision, installer=setup.name,
                    size=setup.stat().st_size, sha256=sha256(setup))
    (out / "update-manifest.json").write_bytes(
        (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode())
    # Setup embeds the exact ZIP as its payload. Reject stale or substituted builds.
    if setup.read_bytes().count(portable.read_bytes()) != 1:
        raise ValueError("Installer and reviewed portable payload differ")
    notes = f"""Koma {version} · {channel} · {revision}

Windows x64, build 19041 or newer. Requires .NET Framework 4.8, Microsoft
VC++ v14 x64 runtime, Vulkan loader and OpenGL drivers. The per-user setup
supports upgrades. Windows requires consent for final default selection.
New installations check daily, download verified updates and install on
safe exit. Release candidates follow Preview. Change this in Settings.
The portable ZIP runs without installation. Video and compressed audio
export require separately supplied FFmpeg tools. See the notices and
BUILD-INFO.json inside the package for runtime details.

Installer size {setup.stat().st_size} bytes. Portable size {portable.stat().st_size} bytes.
Update public XML SHA-256 {pin}.
No Authenticode signature. SmartScreen or Smart App Control may warn or
block execution. Respect Windows security decisions. Do not bypass them.
Installer SHA-256 {manifest['sha256']}.
Required GitHub build provenance: Mai-kun/Koma/.github/workflows/release.yml
at refs/tags/v{version}, commit {revision}. See the first-install guide:
https://github.com/Mai-kun/Koma/blob/{revision}/docs/RELEASING.md#installer-provenance
Every update requires an RSA-signed manifest.
"""
    (out / "NOTES.md").write_bytes(notes.encode())
    sums = "".join(f"{sha256(p)}  {p.name}\n" for p in sorted(out.iterdir()))
    (out / "SHA256SUMS.txt").write_bytes(sums.encode())
    print(sums, "Review digest", sha256(out / "SHA256SUMS.txt"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("out", type=Path)
    parser.add_argument("revision")
    parser.add_argument("channel", choices=("stable", "preview"))
    parser.add_argument("tag")
    parser.add_argument("--require-public", action="store_true")
    prepare(**vars(parser.parse_args()))
