"""Audit x64 PE imports and check runtime DLLs against offline setup_msvc archives."""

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


def verify_archives(files, cache):
    """Verify the staged bytes themselves, including MSYS2 tar hard links."""
    lock = json.loads(Path(__file__).with_name("msvc-packages.json").read_text("utf8"))
    pending = {item["source"]: item for item in files if item["source"]}

    def check_archive(name, digest):
        path = cache / name
        with path.open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError(f"Bad archive digest for {name}")
        return path

    def attach(key, data, name, digest, url):
        item = pending.pop(key)
        if hashlib.sha256(data).hexdigest() != item["sha256"]:
            raise ValueError(f"Staged file {key} differs from {name}")
        item.update(archive=name, archive_sha256=digest, url=url)

    ff = lock["ffmpeg"]
    name = ff["url"].rsplit("/", 1)[1]
    digest = ff["sha256"]
    if not (cache / name).exists():
        name, digest = ff["cache_alias"], ff["cache_sha256"]
    with zipfile.ZipFile(check_archive(name, digest)) as archive:
        for member in archive.infolist():
            key = "ffmpeg/" + member.filename.partition("/")[2]
            if key in pending:
                attach(key, archive.read(member), name, digest, ff["url"])
    for name, digest in lock["ucrt64"].items():
        url = "https://repo.msys2.org/mingw/ucrt64/" + name
        with tarfile.open(check_archive(name, digest), "r:zst") as archive:
            for entry in archive:
                if entry.name in pending and (entry.isfile() or entry.islnk()):
                    with archive.extractfile(entry) as stream:
                        attach(entry.name, stream.read(), name, digest, url)
    if pending:
        raise ValueError(f"DLLs not in pinned archives: {sorted(pending)}")


def inventory(exe: Path, prefix: Path, cache: Path | None = None):
    """Resolve only from the two pinned DLL directories. No PATH or CWD fallback."""
    staged = {}
    for directory in ("ffmpeg/bin", "ucrt64/bin"):
        for path in (prefix / directory).iterdir():
            name = path.name.lower()
            if not name.endswith(".dll"):
                continue
            if name in staged:
                raise ValueError(f"Ambiguous DLL {name}")
            staged[name] = path

    todo = [exe]
    files = {}
    system = set()
    while todo:
        path = todo.pop()
        if path.name in files:
            continue
        if path != exe and not path.resolve().is_relative_to(prefix.resolve()):
            raise ValueError(f"Staged DLL outside prefix: {path.name}")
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

    result = list(files.values())
    verify_archives(result, cache or prefix / "packages")
    return dict(architecture="x86_64", files=result, system=sorted(system),
                prerequisites={k: v for k, v in PREREQUISITES.items() if k in system})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    text = json.dumps(inventory(args.exe, args.prefix, args.cache), indent=2)
    if args.output:
        with args.output.open("x", encoding="utf8", newline="\n") as out:
            print(text, file=out)
    else:
        print(text)
