"""Build a separate Windows source ZIP from an audited controlled candidate."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import zipfile

from controlled_native import features
import notices
import runtime_pe
from setup_msvc import package


ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"
README = """Koma Windows x64 source kit

Check MANIFEST.sha256 from the extracted directory. The ZIP comment and
sources.json identify the Git commit. Extract Koma.tar into a short path.
Koma/ includes the application, patched winit, UI, assets, license texts,
Cargo.lock, Windows installer and updater, native recipes and package pins.
See Koma/BUILDING.md and Koma/docs/DISTRIBUTION.md for the build sequence.

Use the x86_64-pc-windows-msvc Rust target, VS C++ x64 tools and Windows SDK,
.NET Framework 4.8, Git for Windows, PowerShell 7, Python x64 and Clang headers
as described there. The build downloads separate compiler and host tools.
For Cargo, rust/ contains original .crate archives for the active Windows
dependency graph including proc macros and build scripts. Compare checksums
with Cargo.lock and place the archives in the crates.io subdirectory of
CARGO_HOME/registry/cache before running cargo build --locked --release in
the staged environment. For codec_profile system use -ProfileName system in
build_controlled.ps1 and add --no-default-features --features windows-system-codecs
to Cargo. Koma.tar includes scripts/system_codecs.py and scripts/mf which register
and implement the Windows adapters added to FFmpeg by Koma contributors on
2026-12-28 for the modified GPL build. Cargo may need index
metadata or other target entries.

Copy native/ files to the new prefix's packages directory to seed its cache.
For the GitHub snapshots named by 40 hex digits remove the added .tar.gz suffix.
controlled_native.py stages inputs pinned in controlled-packages.json and
msvc-packages.json. controlled_ffmpeg.sh builds playback and tools separately.
See build/ for the two configure argument lists and generated configuration
headers. controlled_placebo.py builds the GL renderer with the supplied
libplacebo, fast_float and Vulkan header sources. The glad2 wheel contains
the Python generator, templates and API data. placebo-sources.json pins
build tools and the LLVM-MinGW scripts, MinGW-w64 and LLVM source trees
for linked compiler runtimes (compiler-rt, libc++, libc++abi and libunwind).
Refer to the LLVM-MinGW build scripts for the x86_64 UCRT toolchain.

For MSYS2 packages, sources.json maps each used binary archive to its exact
source bundle. Each .src.tar.zst contains PKGBUILD, upstream inputs and any
patches. Verify detached signatures against the pinned MSYS2 signer using a
trusted MSYS2 keyring. See build/msys/ for the binary package metadata and
installed dependency versions. To modify one, unpack its source bundle and
run makepkg-mingw in a UCRT64 shell with the indicated build dependencies.
After rebuilding, update the corresponding local pins before staging changes.
Keep playback DLLs and export programs in separate directories. See pe.json
for the audited outputs and notices/ for attribution and component licenses.
The kit does not assert bit-identical recompilation or release approval.
"""


def pins(name):
    return json.loads((SCRIPTS / name).read_bytes())


def basename(url):
    return url.rsplit("/", 1)[1]


def checksum(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def require_digest(actual, expected, label):
    if actual != expected:
        raise ValueError(f"SHA-256 mismatch for {label}")


def resolve(url, digest, caches, offline):
    name = basename(url)
    if not re.fullmatch(r"[a-zA-Z0-9_+~%.-]+", name) or name in (".", ".."):
        raise ValueError(f"Unsafe archive name {name}")
    for folder in caches:
        path = folder / name
        if path.is_file():
            require_digest(checksum(path), digest, name)
            return path
    if offline:
        raise FileNotFoundError(f"Missing offline source {name}")
    return package(caches[0], url, digest)


def metadata(path, expected):
    """Read only matching files, without extracting any tar member to disk."""
    contents = {}
    with tarfile.open(path, "r|zst") as archive:
        for entry in archive:
            if entry.isfile() and entry.name in expected:
                data = archive.extractfile(entry).read()
                require_digest(hashlib.sha256(data).hexdigest(), expected[entry.name], entry.name)
                contents[entry.name] = data
                if contents.keys() == expected.keys():
                    return contents
    raise ValueError(f"Incomplete package metadata in {path.name}")


def binary_metadata(path, row):
    require_digest(checksum(path), row["binary_sha256"], path.name)
    files = metadata(path, {".BUILDINFO": row["buildinfo_sha256"],
                            ".PKGINFO": row["pkginfo_sha256"]})
    for field, value in (("pkgbuild_sha256sum", row["pkgbuild_sha256"]),
                         ("pkgbase", row["pkgbase"]), ("pkgver", row["pkgver"])):
        if re.findall(rf"^{field} = (.+)$", files[".BUILDINFO"].decode(), re.M) != [value]:
            raise ValueError(f"Unexpected {field} in {path.name}")
    return files


def select_packages(pe, controlled, placebo):
    records = pins("ucrt-sources.json") | pins("codec-sources.json")
    local = {basename(r["url"]): r["sha256"]
             for r in (controlled["ffmpeg"], placebo["sources"]["libplacebo"])}
    used = {}
    seen = set()
    for item in pe["files"] + pe.get("tools", {}).get("files", []):
        if item["source"] is None:
            continue
        name = item["archive"]
        if name in local:
            expected = local[name]
            seen.add(name)
        elif name in records:
            used[name] = records[name]
            expected = records[name]["binary_sha256"]
        else:
            raise ValueError(f"No source mapping for {name}")
        require_digest(item["archive_sha256"], expected, name)
    if seen != local.keys():
        raise ValueError("Missing controlled FFmpeg or libplacebo")
    if "tools" in pe:
        # NVENC uses the header-only SDK even though it has no private DLL.
        headers = controlled["ffnvcodec-headers"]
        name = basename(headers["url"])
        used[name] = records[name]
        require_digest(used[name]["binary_sha256"], headers["sha256"], name)
    return used


def generated(path):
    data = path.read_bytes()
    if not data or re.search(rb"(?i)(?<![a-z])[a-z]:[\\/]|\\\\\\\\|/(?:[a-z]|home|users|mnt)/", data):
        raise ValueError(f"Empty or machine-local build record {path.name}")
    return data


def receipts(files, prefix, pe):
    for filename in ("controlled.json", "placebo/build.json"):
        files["build/" + filename] = generated(prefix / filename)
    record = json.loads(files["build/controlled.json"])
    build = json.loads(files["build/placebo/build.json"])
    require_digest(build["sha256"], record["built"][runtime_pe.PLACEBO], "libplacebo")
    require_digest(build["manifest_sha256"], checksum(SCRIPTS / "placebo-sources.json"), "manifest")
    require_digest(build["script_sha256"], checksum(SCRIPTS / "controlled_placebo.py"), "script")
    # Keep the byte-identical input as well as the LF-normalized Git archive.
    files["build/placebo/controlled_placebo.py"] = (SCRIPTS / "controlled_placebo.py").read_bytes()
    for mode in ("playback", "tools") if "tools" in pe else ("playback",):
        directory = prefix / f"build-{mode}"
        for name in ("configure.args", "config.h", "config_components.h"):
            files[f"build/{mode}/{name}"] = generated(directory / name)
        profile = record["profiles"][mode]
        args = files[f"build/{mode}/configure.args"].decode().splitlines()
        if args != profile["configure"] or features(directory, mode, pe.get("codec_profile", "development")) != profile["enabled"]:
            raise ValueError(f"Stale {mode} FFmpeg configuration")


def native(files, prefix, pe, caches, offline):
    controlled = pins("controlled-packages.json")
    placebo = pins("placebo-sources.json")
    used = select_packages(pe, controlled, placebo)
    receipts(files, prefix, pe)
    sources = {}
    for name, row in used.items():
        entries = binary_metadata(prefix / "packages" / name, row)
        for key, data in entries.items():
            files[f"build/msys/{name}{key}"] = data
        url = row["source_url"]
        if url in sources:
            continue  # Split packages, e.g. libgcc and libstdc++.
        source = resolve(url, row["source_sha256"], caches, offline)
        metadata(source, {row["pkgbase"] + "/PKGBUILD": row["pkgbuild_sha256"],
                          row["pkgbase"] + "/.SRCINFO": row["srcinfo_sha256"]})
        sources[url] = row["source_sha256"]
        files["native/" + source.name] = source, row["source_sha256"]
        signature = resolve(url + ".sig", row["signature_sha256"], caches, offline)
        files["native/" + signature.name] = signature, row["signature_sha256"]

    glad, = [r for r in placebo["wheels"] if basename(r["url"]).startswith("glad2-")]
    for row in (controlled["ffmpeg"], *placebo["sources"].values(), glad,
                *placebo["runtime_sources"]):
        path = resolve(row["url"], row["sha256"], caches, offline)
        suffix = ".tar.gz" if re.fullmatch("[0-9a-f]{40}", path.name) else ""
        files["native/" + path.name + suffix] = path, row["sha256"]
        sources[row["url"]] = row["sha256"]
    return dict(packages=used, archives=sources)


def rust(files, cache, offline, system=False):
    home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    caches = [cache, *sorted((home / "registry/cache").glob("index.crates.io-*"))]
    crates = {}
    for row in notices.rust_inputs(system):
        if row["digest"] is None:  # Patched winit is tracked by Koma.
            continue
        name = row["name"]
        filename = f"{name}-{row['version']}.crate"
        url = f"https://static.crates.io/crates/{name}/{filename}"
        path = resolve(url, row["digest"], caches, offline)
        files["rust/" + filename] = path, row["digest"]
        crates[filename] = row["digest"]
    return crates


def licenses(files, folder, pe):
    text = generated(folder / "THIRD-PARTY-NOTICES.txt")
    sbom = generated(folder / "sbom.json")
    hashes = {h["content"] for c in json.loads(sbom)["components"]
              for h in c.get("hashes", []) if h["alg"] == "SHA-256"}
    for item in pe["files"] + pe.get("tools", {}).get("files", []):
        if item["source"] and item["sha256"] not in hashes:
            raise ValueError(f"Missing SBOM digest for {item['name']}")
    refs = set(re.findall(r" -> licenses/([0-9a-f]{64})\.txt\s*$", text.decode(), re.M))
    if not refs:
        raise ValueError("No license texts referenced")
    for digest in refs:
        name = f"licenses/{digest}.txt"
        data = (folder / name).read_bytes()
        require_digest(hashlib.sha256(data).hexdigest(), digest, name)
        files["notices/" + name] = data
    files["notices/THIRD-PARTY-NOTICES.txt"] = text
    files["notices/sbom.json"] = sbom


def archive(path, files, revision):
    manifest = []
    with zipfile.ZipFile(path, "x") as output:
        output.comment = revision.encode()
        for name, value in sorted(files.items()):
            entry = zipfile.ZipInfo(name)
            expected = None
            if isinstance(value, tuple):
                value, expected = value
            if isinstance(value, bytes) or name == "Koma.tar":
                entry.compress_type = zipfile.ZIP_DEFLATED
            digest = hashlib.sha256()
            with (io.BytesIO(value) if isinstance(value, bytes) else value.open("rb")) as source:
                with output.open(entry, "w") as dest:
                    while chunk := source.read(1024 * 1024):
                        digest.update(chunk)
                        dest.write(chunk)
            if expected is not None:
                require_digest(digest.hexdigest(), expected, name)
            manifest.append(f"{digest.hexdigest()}  {name}\n")
        output.writestr(zipfile.ZipInfo("MANIFEST.sha256"), "".join(manifest).encode())
    with zipfile.ZipFile(path) as check:
        if check.testzip() is not None or check.comment != revision.encode():
            raise ValueError("Source archive verification failed")


def collect(out, prefix, pe, exe, commit=None, cache=None, offline=False, notices_dir=None):
    if out.exists():
        raise FileExistsError(out)
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if commit is not None and revision != commit:
        raise ValueError("Use the full checkout revision")
    subprocess.run(["git", "diff", "--exit-code", "--quiet", revision], cwd=ROOT, check=True)
    inventory = runtime_pe.combined_inventory(exe, prefix)
    pe_bytes = generated(pe)
    if inventory != json.loads(pe_bytes) or not (prefix / "controlled.json").is_file():
        raise ValueError("Expected the audited controlled PE inventory")
    files = {"README.txt": README.encode(), "pe.json": pe_bytes}
    licenses(files, notices_dir or pe.parent / "notices", inventory)
    cache = cache or prefix / "packages"
    caches = [cache, prefix / "packages", ROOT / "target/final/msys/artifacts",
              ROOT / "target/final/msys/metadata", ROOT / "target/controlled/codec-src"]
    index = dict(revision=revision, target=notices.TARGET,
                 native=native(files, prefix, inventory, caches, offline),
                 crates=rust(files, cache, offline, inventory.get("codec_profile") == "system"))
    files["sources.json"] = (json.dumps(index, indent=2, sort_keys=True) + "\n").encode()
    with tempfile.TemporaryDirectory(dir=out.parent) as tmp:
        git_tar = Path(tmp) / "Koma.tar"
        subprocess.run(["git", "-c", "core.autocrlf=false", "archive", "--format=tar", "--prefix=Koma/",
                        "--output", str(git_tar.resolve()), revision], cwd=ROOT, check=True)
        with tarfile.open(git_tar, "r:") as tree:
            if tree.pax_headers.get("comment") != revision:
                raise ValueError("Unexpected Git source archive revision")
            adapters = ("scripts/system_codecs.py", "scripts/mf/koma_mf.h", "scripts/mf/koma_mf.c",
                        "scripts/mf/koma_audio.c", "scripts/mf/koma_video.c")
            if inventory.get("codec_profile") != "system":
                adapters = ()
            for name in (*adapters, "Cargo.lock", "LICENSE", "patches/winit/Cargo.toml",
                         "scripts/controlled_native.py", "scripts/controlled_ffmpeg.sh",
                         "scripts/controlled_placebo.py", "scripts/placebo-sources.json",
                         "scripts/controlled-packages.json", "scripts/msvc-packages.json",
                         "scripts/ucrt-sources.json", "scripts/codec-sources.json"):
                archived = tree.extractfile("Koma/" + name).read()
                if archived.replace(b"\r\n", b"\n") != (ROOT / name).read_bytes().replace(b"\r\n", b"\n"):
                    raise ValueError(f"Git source differs from staged inputs for {name}")
        files["Koma.tar"] = git_tar
        staged = Path(tmp) / "source.zip"
        archive(staged, files, revision)
        os.link(staged, out)  # Atomic, exclusive, no partial output on failure.
    print(f"{checksum(out)}  {out.name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("pe", type=Path)
    parser.add_argument("--exe", type=Path, default=ROOT / "target/release/media-player.exe")
    parser.add_argument("--commit")
    parser.add_argument("--cache", type=Path, help="Additional source cache and download destination")
    parser.add_argument("--offline", action="store_true")
    parser.add_argument("--notices", dest="notices_dir", type=Path)
    collect(**vars(parser.parse_args()))
