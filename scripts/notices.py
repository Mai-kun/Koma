"""Collect internal Windows candidate notices from the exact local inputs.

Run after Cargo has built the application. No downloads or build commands.
The caller supplies the verified PE inventory produced by runtime_pe.py.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess
import tarfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[1]
TARGET = "x86_64-pc-windows-msvc"
NOTICES = ROOT / "packaging/licenses"
SOURCES = tomllib.loads((NOTICES / "sources.toml").read_text("utf-8"))


def pinned_texts(entries, upstream=""):
    """Keep provenance even when several workspaces ship byte-identical notices."""
    for path, digest in entries.items():
        if not re.fullmatch("[a-f0-9]{64}", digest):
            raise ValueError(f"Invalid notice digest for {path}")
        data = (NOTICES / f"{digest}.txt").read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise ValueError(f"Notice digest mismatch for {path}")
        if path.startswith("https://"):
            label = f"License reference {path}" if upstream else path
        else:
            label = f"{upstream}/{path}"
        yield label, data


def supplemental_crate_texts(name, version, directory):
    source = SOURCES["crates"].get(f"{name}@{version}")
    if source is None:
        return []
    revision = json.loads((directory / ".cargo_vcs_info.json").read_bytes())["git"]["sha1"]
    if revision != source["revision"]:
        raise ValueError(f"Unreviewed source revision for {name} {version}")
    upstream = f"https://raw.githubusercontent.com/{source['repository']}/{revision}"
    texts = list(pinned_texts(source["texts"], upstream))
    if name in ("gl_generator", "khronos_api", "zune-inflate"):
        filename = "lib.rs" if name == "gl_generator" else "src/lib.rs"
        header = (directory / filename).read_bytes().replace(b"\r\n", b"\n").partition(b"\n\n")[0]
        if b"Copyright" not in header or len(header) > 1024:
            raise ValueError(f"Unexpected license header for {name}")
        texts.append((filename + " notice", header + b"\n"))
    return texts


def cargo(*args):
    return subprocess.check_output(
        ["cargo", *args, "--locked", "--offline"], cwd=ROOT, encoding="utf-8"
    )


def tree(edges, flags):
    lines = cargo("tree", "--prefix", "none", "--target", TARGET, "-e", edges, *flags)
    return set(re.findall(r"^([\w-]+) v(\S+)", lines, re.MULTILINE))


def rust_inputs(system=False):
    # Metadata alone can also resolve inactive optional crates (e.g. Skia).
    flags = ["--no-default-features", "--features", "windows-system-codecs"] if system else []
    all_crates = tree("normal,build", flags)
    if system and any(name == "symphonia-codec-aac" for name, _ in all_crates):
        raise ValueError("Bundled AAC is forbidden in the Windows system profile")
    runtime = tree("normal,no-proc-macro", flags)
    metadata = json.loads(cargo("metadata", "--format-version", "1",
                                "--filter-platform", TARGET, *flags))
    root = metadata["resolve"]["root"]
    direct = next(n["dependencies"] for n in metadata["resolve"]["nodes"] if n["id"] == root)
    lock = tomllib.loads((ROOT / "Cargo.lock").read_text("utf-8"))
    checksums = {(p["name"], p["version"]): p["checksum"]
                 for p in lock["package"] if "checksum" in p}
    for package in metadata["packages"]:
        key = package["name"], package["version"]
        if key not in all_crates:
            continue
        all_crates.remove(key)
        if package["id"] == root:
            continue
        directory = Path(package["manifest_path"]).parent
        texts = []
        for path in sorted(directory.iterdir()):
            if not re.match("licen[cs]e|copying|notice|copyright|unlicense", path.name, re.I):
                continue
            for entry in sorted(path.rglob("*")) if path.is_dir() else [path]:
                if entry.is_file() and entry.resolve().is_relative_to(directory.resolve()):
                    texts.append((entry.relative_to(directory).as_posix(), entry.read_bytes()))
        if directory.resolve() == ROOT / "patches/winit":
            source = "patches/winit (modified Wayland drag and drop)"
            digest = None
        else:
            if package["source"] != "registry+https://github.com/rust-lang/crates.io-index":
                raise ValueError(f"Unreviewed Rust package source for {key}")
            source = f"https://crates.io/crates/{key[0]}/{key[1]}"
            digest = checksums[key]
            texts.extend(supplemental_crate_texts(*key, directory))
        role = "runtime graph" if key in runtime else "build or proc macro"
        relation = "direct" if package["id"] in direct else "transitive"
        yield dict(name=key[0], version=key[1], role=f"{role}, {relation}",
                   license=package["license"], source=source, digest=digest, texts=texts)
    if all_crates:
        raise ValueError(f"Cargo metadata missing {sorted(all_crates)}")


def native_inputs(files, cache, prefix=None, system=False):
    codecs = json.loads((ROOT / "scripts/codec-sources.json").read_bytes())
    archives = {}
    for item in files:
        if item["source"] is not None:
            archives.setdefault(item["archive"], []).append(item)
    for filename, dlls in sorted(archives.items()):
        archive = cache / filename
        first = dlls[0]
        if archive.name != filename:
            raise ValueError("Invalid archive basename")
        with archive.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != first["archive_sha256"]:
                raise ValueError(f"Unexpected digest for {filename}")
        if re.fullmatch("[0-9a-f]{40}", filename):
            version = filename
            license_name = "GPL-3.0-only" if system else "LGPL-2.1-or-later"
            with tarfile.open(archive, "r:gz") as package:
                texts = [(name, package.extractfile(f"FFmpeg-{filename}/{name}").read())
                         for name in ("COPYING.LGPLv2.1", "LICENSE.md")]
                if system:
                    texts.append(("COPYING.GPLv3", package.extractfile(f"FFmpeg-{filename}/COPYING.GPLv3").read()))
            if any(row["name"].startswith("tools/") for row in dlls):
                headers, = [v for v in codecs.values() if v["pkgbase"] == "mingw-w64-ffnvcodec-headers"]
                path = cache / headers["binary_url"].split("/")[-1]
                if hashlib.sha256(path.read_bytes()).hexdigest() != headers["binary_sha256"]:
                    raise ValueError("Unexpected NVENC headers")
                with tarfile.open(path, "r:zst") as package:
                    for name in headers["binary_notices"]:
                        texts.append((name, package.extractfile(name).read()))
        elif filename.endswith(".src.tar.zst") and filename.startswith("mingw-w64-libplacebo-"):
            version = filename.removeprefix("mingw-w64-libplacebo-").removesuffix(".src.tar.zst")
            license_name = "LGPL-2.1-or-later"
            folder = prefix / "placebo/share/licenses"
            texts = [(path.relative_to(folder).as_posix(), path.read_bytes())
                     for path in sorted(folder.rglob("*")) if path.is_file()]
            if not any(k.startswith("libplacebo/") for k, _ in texts):
                raise ValueError("Renderer notices missing")
        elif archive.suffix == ".zip":
            with zipfile.ZipFile(archive) as package:
                text, = [p for p in package.namelist() if p.endswith("/LICENSE.txt")]
                texts = [(text.split("/")[-1], package.read(text))]
            version = first["url"].split("ffmpeg-")[-1].split("-win64")[0]
            license_name = "LGPL-3.0-or-later (FFmpeg only, embedded libraries under review)"
        else:
            with tarfile.open(archive, "r:zst") as package:
                info = package.extractfile(".PKGINFO").read().decode()
                version = re.search(r"^pkgver = (.+)$", info, re.M)[1]
                license_name = ", ".join(re.findall(r"^license = (.+)$", info, re.M))
                texts = []
                for entry in package:
                    if not entry.isfile():
                        continue
                    if entry.name.startswith("ucrt64/share/licenses/"):
                        texts.append((entry.name.removeprefix("ucrt64/share/licenses/"),
                                      package.extractfile(entry).read()))
                    elif entry.name in ("ucrt64/include/ass/ass.h", "ucrt64/include/ass/ass_types.h"):
                        # libass package lacks share/licenses. Keep its header notices.
                        header = package.extractfile(entry).read()
                        texts.append((entry.name + " notice", header[:header.index(b"*/") + 2]))
        if filename in codecs:
            row = codecs[filename]
            license_name = row["license"]
            texts.extend(pinned_texts(row.get("upstream_notices", {}), row["source_url"]))
        if re.fullmatch("[0-9a-f]{40}", filename) or filename.endswith(".src.tar.zst"):
            texts.extend(pinned_texts(json.loads((ROOT / "scripts/runtime-notices.json").read_bytes()),
                                      "LLVM-MinGW runtime sources"))
        product = "ffmpeg" if archive.suffix == ".zip" else first["name"].removeprefix("tools/")
        texts.extend(pinned_texts(SOURCES["native"].get(f"{product}@{version}", {})))
        for dll in dlls:
            yield dict(name=dll["name"], version=version, role="shipped native image, package terms",
                       license=license_name, source=f"{first['url']} (cache {filename})",
                       digest=dll["sha256"], texts=texts)


def collect(out, prefix, pe, cache=None):
    inventory = json.loads(pe.read_text("utf-8-sig"))
    system = inventory.get("codec_profile") == "system"
    components = []
    lines = [
        "Koma | Third-party software",
        "Third-party declarations from Cargo and native packages. Upstream terms retained.",
        "Slint 1.18.1 uses the GPL-3.0-only alternative in this application.",
        "SHA-256 in sbom.json identifies each registry archive or individual DLL.",
        "Text references below use the SHA-256 of the supplied file in licenses/.",
        "License reference denotes a publisher's standard text, separate from upstream notices.",
        "Items for review include embedded libraries, attribution, source delivery,",
        "Slint terms, third-party icons, toolchain runtimes and patents.",
        ("Koma contributors modified FFmpeg on 2026-12-28 to add Media Foundation adapters. "
         "Combined build GPL-3.0-only. "
         "Original upstream licenses retained. https://ffmpeg.org/" if system else
         "Koma uses libraries from FFmpeg under the GNU LGPL. https://ffmpeg.org/"),
        "This software is based in part on the work of the Independent JPEG Group.",
        "For source, patches and rebuild instructions see the matching source ZIP.",
        "",
    ]
    folder = out / "licenses"
    folder.mkdir(parents=True, exist_ok=False)
    files = inventory["files"] + [dict(row, name="tools/" + row["name"])
                                  for row in inventory.get("tools", {}).get("files", [])]
    native = native_inputs(files, cache or prefix / "packages", prefix, system)
    for package in [*rust_inputs(system), *native]:
        name, version = package["name"], package["version"]
        license_name = package["license"] or "NOASSERTION"
        component = dict(type="library", name=name, version=version,
                         licenses=[{"license": {"name": license_name}}],
                         properties=[{"name": "koma:scope", "value": package["role"]},
                                     {"name": "koma:source", "value": package["source"]}])
        if package["digest"]:
            component["hashes"] = [{"alg": "SHA-256", "content": package["digest"]}]
        components.append(component)
        lines += [f"{name} {version} ({package['role']})", package["source"], license_name]
        if not package["texts"]:
            lines.append("REVIEW REQUIRED - no packaged root license text found")
        for label, data in package["texts"]:
            filename = hashlib.sha256(data).hexdigest() + ".txt"
            reference = f"{label} -> licenses/{filename}"
            component["properties"].append({"name": "koma:notice", "value": reference})
            dest = folder / filename
            if not dest.exists():
                dest.write_bytes(data)
            lines.append(f"  {reference}")
        lines.append("")
    sbom = dict(bomFormat="CycloneDX", specVersion="1.5", version=1, components=components)
    (out / "sbom.json").write_text(json.dumps(sbom, indent=2) + "\n", encoding="utf-8", newline="\n")
    (out / "THIRD-PARTY-NOTICES.txt").write_text("\n".join(lines), encoding="utf-8", newline="\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("pe", type=Path)
    parser.add_argument("--cache", type=Path)
    collect(**vars(parser.parse_args()))
