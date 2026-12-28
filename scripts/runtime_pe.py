"""Audit x64 PE imports against pinned offline packages and controlled build records."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import tarfile
import zipfile


def imports(data):
    """Return normal and delay imports for a PE32+ image, without loading it."""
    pe, = struct.unpack_from("<I", data, 0x3C)
    signature, machine, count, size, magic = struct.unpack_from("<4sHH12xH2xH", data, pe)
    if data[:2] != b"MZ" or (signature, machine, magic) != (b"PE\0\0", 0x8664, 0x20B):
        raise ValueError("Expected x64 PE32+ image")
    optional = pe + 24
    dirs, = struct.unpack_from("<I", data, optional + 108)
    if size < 112 + dirs * 8:
        raise ValueError("Truncated PE directories")
    sections = [struct.unpack_from("<III", data, optional + size + 40 * i + 12)
                for i in range(count)]

    def offset(rva, length):
        for start, raw_size, file_offset in sections:
            if start <= rva and rva + length <= start + raw_size:
                pos = file_offset + rva - start
                if pos + length <= len(data):
                    return pos
        raise ValueError(f"Unmapped RVA {rva:#x}")

    def directory(index, stride, field):
        names = set()
        if index >= dirs:
            return []
        rva, length = struct.unpack_from("<II", data, optional + 112 + index * 8)
        if not (rva or length):
            return []
        pos = offset(rva, length)
        for base in range(pos, pos + length - stride + 1, stride):
            if not any(data[base:base + stride]):
                return sorted(names)
            if index == 13 and data[base] != 1:
                raise ValueError("Unsupported VA-based delay descriptor")
            ref, = struct.unpack_from("<I", data, base + field)
            begin = offset(ref, 1)
            end = data.index(b"\0", begin, begin + 256)
            name = data[begin:end].decode("ascii").lower()
            if not re.fullmatch(r"[a-z0-9_+.-]+\.dll", name):
                raise ValueError(f"Unexpected DLL name {name!r}")
            names.add(name)
        raise ValueError("Unterminated PE import directory")

    return directory(1, 20, 12), directory(13, 32, 4)


# Deliberately independent of System32 contents on the developer's machine.
WINDOWS = {name + ".dll" for name in """
    advapi32 bcrypt bcryptprimitives cfgmgr32 combase comctl32 crypt32 d2d1
    dnsapi dwmapi dwrite gdi32 imm32 iphlpapi kernel32 mmdevapi msimg32 ncrypt
    ntdll ole32 oleaut32 opengl32 rpcrt4 secur32 shell32 shlwapi user32 userenv
    usp10 uxtheme version ws2_32
""".split()}
PREREQUISITES = {
    "vcruntime140.dll": "Microsoft Visual C++ v14 x64 runtime",
    "vulkan-1.dll": "x64 Vulkan loader (graphics driver runtime)",
}


UCRT = "https://repo.msys2.org/mingw/ucrt64/"
PLACEBO = "ucrt64/bin/libplacebo-387.dll"
PLAYBACK = {"avcodec-62.dll", "avformat-62.dll", "avutil-60.dll", "swscale-9.dll",
            "swresample-6.dll"}
TOOLS = PLAYBACK | {"avdevice-62.dll", "avfilter-11.dll", "ffmpeg.exe", "ffprobe.exe"}
BUILT = ({PLACEBO} | {"ffmpeg/bin/" + name for name in PLAYBACK}
         | {"tools/bin/" + name for name in TOOLS})


def pins(name):
    return json.loads(Path(__file__).with_name(name).read_text("utf8"))


def direct(path):
    # The prefix and any caller-specified cache are resolved once at entry.
    # Even a redirect *inside* the prefix could substitute playback for CLI DLLs.
    if path.resolve() != path:
        raise ValueError(f"Redirected staged path: {path.name}")
    return path


def controlled_build(prefix):
    marker = direct(prefix / "controlled.json")
    if not marker.exists():
        return None
    from controlled_native import features, recipe_digest

    record = json.loads(marker.read_bytes())
    profile = record.get("codec_profile", "development") if isinstance(record, dict) else None
    if profile not in ("system", "development") or record.get("recipe_sha256") != recipe_digest(profile):
        raise ValueError("Controlled native recipe changed")
    built = record.get("built")
    if not isinstance(built, dict) or not built.keys() <= BUILT:
        raise ValueError("Invalid controlled build paths")
    if profile == "system":
        for mode in ("playback", "tools"):
            if features(prefix / ("build-" + mode), mode, profile) != record["profiles"][mode]["enabled"]:
                raise ValueError(f"{mode} native feature inventory changed")
    return built


def verify_archives(files, cache, built=None):
    """Verify the staged bytes themselves, including MSYS2 tar hard links."""
    lock = pins("msvc-packages.json")
    cache = cache.resolve()
    # A UCRT DLL can belong to both closures. Check both readings of its
    # bytes against the same archive member, scanning the packages only once.
    pending = {}
    for item in files:
        if item["source"]:
            pending.setdefault(item["source"], []).append(item)

    def check_archive(name, digest):
        path = direct(cache / name)
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError(f"Bad archive digest for {name}")
        return path

    def attach(key, expected, name, digest, url):
        for item in pending.pop(key):
            if expected != item["sha256"]:
                raise ValueError(f"Staged file {key} differs from expected build of {name}")
            item.update(archive=name, archive_sha256=digest, url=url)

    packages = {UCRT + name: digest for name, digest in lock["ucrt64"].items()}
    if built is None:
        ff = lock["ffmpeg"]
        name = ff["url"].rsplit("/", 1)[1]
        digest = ff["sha256"]
        if not (cache / name).exists():
            name, digest = ff["cache_alias"], ff["cache_sha256"]
        with zipfile.ZipFile(check_archive(name, digest)) as archive:
            for member in archive.infolist():
                key = "ffmpeg/" + member.filename.partition("/")[2]
                if key in pending:
                    attach(key, hashlib.sha256(archive.read(member)).hexdigest(), name, digest, ff["url"])
    else:
        controlled = pins("controlled-packages.json")
        packages.update({row["url"]: row["sha256"] for name, row in controlled.items()
                         if row["url"].startswith(UCRT) and
                         (name not in {"openh264", "kvazaar"} or
                          any(name in key.lower() for key in pending))})
        # Source archives contain no PE bytes. Bind each locally built image to
        # its own recorded hash and verify the corresponding pinned source.
        for source, keys in (
            (controlled["ffmpeg"], (pending.keys() & BUILT) - {PLACEBO}),
            (pins("placebo-sources.json")["sources"]["libplacebo"], pending.keys() & {PLACEBO}),
        ):
            if not keys:
                continue
            name = source["url"].rsplit("/", 1)[1]
            check_archive(name, source["sha256"])
            for key in keys:
                attach(key, built.get(key), name, source["sha256"], source["url"])

    for url, digest in packages.items():
        name = url.rsplit("/", 1)[1]
        if built is not None and name.startswith("mingw-w64-ucrt-x86_64-libplacebo-"):
            continue
        with tarfile.open(check_archive(name, digest), "r:zst") as archive:
            for entry in archive:
                if entry.name in pending and (entry.isfile() or entry.islnk()):
                    with archive.extractfile(entry) as stream:
                        attach(entry.name, hashlib.file_digest(stream, "sha256").hexdigest(),
                               name, digest, url)
    if pending:
        raise ValueError(f"DLLs not in pinned archives: {sorted(pending)}")


def _closure(exe, prefix):
    """Resolve only from the two pinned DLL directories. No PATH or CWD fallback."""
    staged = {}
    native = "ffmpeg/bin" if exe is not None else "tools/bin"
    for directory in (native, "ucrt64/bin"):
        for path in direct(prefix / directory).iterdir():
            name = path.name.lower()
            if not name.endswith(".dll"):
                continue
            if name in staged:
                raise ValueError(f"Ambiguous DLL {name}")
            staged[name] = path

    todo = [exe] if exe is not None else [prefix / native / "ffprobe.exe",
                                         prefix / native / "ffmpeg.exe"]
    files = {}
    system = set()
    while todo:
        path = todo.pop()
        if path.name in files:
            continue
        if path != exe:
            direct(path)
        data = path.read_bytes()
        normal, delay = imports(data)
        files[path.name] = dict(
            name=path.name, source=None if path == exe else path.relative_to(prefix).as_posix(),
            sha256=hashlib.sha256(data).hexdigest(), bytes=len(data),
            imports=normal, delay_imports=delay)
        for name in normal + delay:
            if name in WINDOWS or name in PREREQUISITES or name.startswith("api-ms-win-"):
                system.add(name)
            elif name in staged:
                todo.append(staged[name])
            else:
                raise ValueError(f"Unresolved dependency {name} of {path.name}")

    return dict(architecture="x86_64", files=list(files.values()), system=sorted(system),
                prerequisites={k: v for k, v in PREREQUISITES.items() if k in system})


def inventory(exe: Path, prefix: Path, cache: Path | None = None, *, include_tools=False):
    prefix = prefix.resolve()
    built = controlled_build(prefix)
    result = _closure(exe, prefix)
    files = result["files"]
    if built is not None and include_tools:
        result["tools"] = _closure(None, prefix)
        files = files + result["tools"]["files"]
    verify_archives(files, cache or direct(prefix / "packages"), built)
    if built is not None:
        profile = json.loads((prefix / "controlled.json").read_bytes()).get("codec_profile", "development")
        if profile == "system":
            if "Koma-MF-v1".encode("utf-16le") not in exe.read_bytes():
                raise ValueError("Expected Windows system codec application build")
            if any("openh264" in i["name"].lower() or "kvazaar" in i["name"].lower()
                   for i in files):
                raise ValueError("Unapproved codec DLL in system profile")
            result["codec_profile"] = profile
    return result


def tools_inventory(prefix: Path, cache: Path | None = None):
    prefix = prefix.resolve()
    built = controlled_build(prefix)
    if built is None:
        raise ValueError("CLI tools require a controlled build")
    result = _closure(None, prefix)
    verify_archives(result["files"], cache or direct(prefix / "packages"), built)
    return result


def combined_inventory(exe: Path, prefix: Path, cache: Path | None = None):
    return inventory(exe, prefix, cache, include_tools=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    text = json.dumps(combined_inventory(args.exe, args.prefix, args.cache), indent=2)
    if args.output:
        with args.output.open("x", encoding="utf8", newline="\n") as out:
            print(text, file=out)
    else:
        print(text)
