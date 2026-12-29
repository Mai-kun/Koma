"""Prepare versioned assets and exact bytes for offline RSA/SHA-256 signing."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import tomllib
import tarfile
import zipfile


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def check_sources(path, info, portable):
    with zipfile.ZipFile(path) as source:
        index = json.loads(source.read("sources.json"))
        if (source.comment != info["revision"].encode() or index["revision"] != info["revision"]
                or index["target"] != info["target"] or json.loads(source.read("pe.json")) != info["runtime"]
                or not source.getinfo("Koma.tar").file_size):
            raise ValueError("Mismatched corresponding source")
        for name in ("THIRD-PARTY-NOTICES.txt", "sbom.json"):
            if source.read("notices/" + name) != portable.read("Koma/" + name):
                raise ValueError("Mismatched source notices")
        entries = source.namelist()
        if len(set(entries)) != len(entries):
            raise ValueError("Duplicate corresponding source entry")
        with source.open("Koma.tar") as stream, tarfile.open(fileobj=stream, mode="r|") as tree:
            if tree.pax_headers.get("comment") != info["revision"]:
                raise ValueError("Source tar revision mismatch")
        if not index.get("crates") or not index.get("native", {}).get("archives"):
            raise ValueError("Missing source inputs")
        required = {"rust/" + name: digest for name, digest in index["crates"].items()}
        for url, digest in index["native"]["archives"].items():
            name = url.rsplit("/", 1)[1]
            required["native/" + name + (".tar.gz" if re.fullmatch("[0-9a-f]{40}", name) else "")] = digest
        if not required.keys() <= set(entries):
            raise ValueError("Missing indexed source archive")
        expected = []
        for name in sorted(set(entries) - {"MANIFEST.sha256"}):
            with source.open(name) as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
                if digest != required.get(name, digest):
                    raise ValueError(f"Incorrect source digest for {name}")
                expected.append(f"{digest}  {name}\n")
        if source.read("MANIFEST.sha256") != "".join(expected).encode():
            raise ValueError("Source manifest mismatch")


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
        if require_public and info["runtime"].get("codec_profile") != "system":
            raise ValueError("Public package requires the system codec profile")
        if (archive.testzip() or archive.comment != revision.encode()
                or info["revision"] != revision or info["version"] != version
                or info["update_public_sha256"] != pin or info["repository"] != "Mai-kun/Koma"
                or archive.read("Koma/KomaUpdate.exe").count(public.read_bytes()) != 1
                or info["target"] != "x86_64-pc-windows-msvc"
                or archive.read("Koma/" + notices.name) != notices.read_bytes()):
            raise ValueError("Portable metadata or notices do not match")
        source = out / (stem + "-source.zip")
        shutil.copyfile(candidate / "koma-source.zip", source)
        check_sources(source, info, archive)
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
    system = info["runtime"].get("codec_profile") == "system"
    codecs = ("Windows N requires Media Feature Pack. H.264 (8-bit), HEVC and AAC use installed "
              "Windows codecs. HEVC may be unavailable. Hi10P is unsupported. Export options "
              "depend on installed encoders and graphics drivers." if system else "")
    notes = f"""Koma {version} · {channel} · {revision}

Koma is an actively developed 0.x application. Performance and long-session
reliability qualification remain open. Regular updates use numeric versions.
Press C for Settings. Select file types by family or extension, then choose
the default in Windows Settings. New formats are opt-in during upgrades.
The player adds animated images, additional still and media formats, and
playback and editing fixes. TIFF, HEIF and AVIF use installed Windows decoders.
Choose Update and Restart in Koma 0.1.4 after the verified download is ready,
or close normally for automatic installation under the default policy.
The app interface is in Russian. Setup supports English and Russian.
Existing installations receive the update according to their saved policy.

Windows x64, build 19041 or newer. Requires .NET Framework 4.8, Microsoft
VC++ v14 x64 runtime and OpenGL drivers. The per-user setup
supports upgrades. Windows requires consent for final default selection.
New installations check daily, download verified updates and install on
safe exit. Choose manual checks or notifications only in Settings to opt out.
The portable ZIP runs without installation. The tools folder contains\nFFmpeg and FFprobe for local export. See the notices and
BUILD-INFO.json inside the package for runtime details.
{codecs}

Installer size {setup.stat().st_size} bytes. Portable size {portable.stat().st_size} bytes.
Update public XML SHA-256 {pin}.
No Authenticode signature. SmartScreen or Smart App Control may warn or
block execution. Respect Windows security decisions. Do not bypass them.
Installer SHA-256 {manifest['sha256']}.
Required GitHub build provenance: Mai-kun/Koma/.github/workflows/release.yml
at refs/tags/v{version}, commit {revision}. See the first-install guide:
https://github.com/Mai-kun/Koma/blob/{revision}/docs/RELEASING.md#installer-provenance
Every update requires an RSA-signed manifest. Source and build instructions\nare in {source.name}.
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
