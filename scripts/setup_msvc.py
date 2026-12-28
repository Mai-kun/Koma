"""Stage pinned Windows x64 development DLLs and headers without installing tools."""

import argparse
import hashlib
import json
from pathlib import Path
import struct
import sys
import tarfile
import tempfile
import urllib.request
import zipfile


def store(root, name, data):
    dest = root / name
    if ".." in Path(name).parts or ":" in str(name) or not dest.resolve().is_relative_to(root.resolve()):
        raise ValueError(f"Unsafe output path: {name}")
    if dest.is_file() and dest.read_bytes() == data:
        return
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=dest.parent, delete_on_close=False) as tmp:
        tmp.write(data)
        tmp.close()
        Path(tmp.name).replace(dest)


def package(cache, url, sha256, cache_alias=None, cache_sha256=None):
    name = url.rsplit("/", 1)[1]
    # The same FFmpeg build was published with two different ZIP root names.
    if cache_alias and not (cache / name).exists() and (cache / cache_alias).exists():
        name, sha256 = cache_alias, cache_sha256
    path = cache / name
    if path.exists():
        with path.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if digest != sha256:
            raise ValueError(f"SHA-256 mismatch in cached {path}")
    else:
        print(f"Downloading {name}", flush=True)
        with urllib.request.urlopen(url, timeout=120) as response:
            data = response.read()
        if hashlib.sha256(data).hexdigest() != sha256:
            raise ValueError(f"SHA-256 mismatch for {url}")
        store(cache, name, data)
    return path


def stage_clang(prefix, cache, headers):
    if not all((headers / h).is_file() for h in ("stddef.h", "stdarg.h", "stdbool.h")):
        raise ValueError(f"Expected Clang 18 builtin include directory at {headers}")
    if prefix.resolve().is_relative_to(headers.resolve()):
        raise ValueError("Choose a prefix outside the Clang include directory")
    lock = json.loads(Path(__file__).with_name("msvc-packages.json").read_text("utf8"))
    with zipfile.ZipFile(package(cache, **lock["libclang"])) as archive:
        store(prefix, "libclang.dll", archive.read("libclang-18.1.1.data/platlib/clang/native/libclang.dll"))
    for header in headers.rglob("*"):
        if header.is_file():
            store(prefix, Path("clang-headers") / header.relative_to(headers), header.read_bytes())


def stage(prefix, cache, headers):
    lock = json.loads(Path(__file__).with_name("msvc-packages.json").read_text("utf-8"))
    with zipfile.ZipFile(package(cache, **lock["ffmpeg"])) as archive:
        for item in archive.infolist():
            path = item.filename.partition("/")[2]
            if not item.is_dir() and path.startswith(("bin/", "lib/", "include/")):
                store(prefix, "ffmpeg/" + path, archive.read(item))
    stage_clang(prefix, cache, headers)
    for name, digest in lock["ucrt64"].items():
        package_file = package(cache, "https://repo.msys2.org/mingw/ucrt64/" + name, digest)
        with tarfile.open(package_file, "r:zst") as archive:
            for item in archive:
                path = Path(item.name)
                dll = path.parent == Path("ucrt64/bin") and path.suffix == ".dll"
                header = item.name.startswith(("ucrt64/include/libplacebo/", "ucrt64/include/ass/"))
                # zlib-ng ships zlib1.dll as a hard link to libz-1.dll.
                # Materialize its bytes without creating links on the host.
                if (item.isfile() or item.islnk()) and (dll or header):
                    with archive.extractfile(item) as stream:
                        store(prefix, path, stream.read())


def definition(dll):
    """Read the PE32+ export directory. MSVC imports globals as DATA."""
    data = dll.read_bytes()

    def unpack(fmt, offset):
        return struct.unpack_from("<" + fmt, data, offset)

    pe, = unpack("I", 0x3C)
    signature, machine, count, size, magic = unpack("4sHH12xH2xH", pe)
    if (signature, machine, magic) != (b"PE\0\0", 0x8664, 0x20B):
        raise ValueError(f"Expected an x64 PE32+ DLL: {dll}")
    optional = pe + 24
    sections = [unpack("8xIIII12xI", optional + size + 40 * i) for i in range(count)]

    def locate(rva):
        for length, start, raw_size, file_offset, flags in sections:
            if start <= rva < start + max(length, raw_size):
                return file_offset + rva - start, flags
        raise ValueError(f"Unmapped RVA {rva:#x} in {dll}")

    export, length = unpack("II", optional + 112)
    n, functions, names, ordinals = unpack("24xIIII", locate(export)[0])
    addresses = unpack(f"{n}I", locate(names)[0])
    indices = unpack(f"{n}H", locate(ordinals)[0])
    lines = [f"LIBRARY {dll.name}", "EXPORTS"]
    for address, index in zip(addresses, indices):
        start = locate(address)[0]
        name = data[start:data.index(b"\0", start)].decode("ascii")
        rva, = unpack("I", locate(functions)[0] + index * 4)
        if export <= rva < export + length:
            raise ValueError(f"Unexpected forwarded export {name}")
        executable = locate(rva)[1] & 0x20000000  # IMAGE_SCN_MEM_EXECUTE
        lines.append(f"    {name}" + ("" if executable else " DATA"))
    return "\n".join(lines) + "\n"


def write_definitions(root):
    for name, dll in [("placebo", "libplacebo-387.dll"), ("ass", "libass-9.dll")]:
        contents = definition(root / "bin" / dll)
        store(root, f"lib/{name}.def", contents.encode("ascii"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("--cache", type=Path, help="archive cache (default PREFIX/packages)")
    parser.add_argument("--clang-headers", type=Path, help="LLVM 18 lib/clang/18/include directory")
    parser.add_argument("--defs-only", action="store_true", help="reuse previously staged DLLs")
    args = parser.parse_args()
    if not args.defs_only:
        if sys.version_info < (3, 14) or not args.clang_headers:
            parser.error("Staging requires Python 3.14+ with zstd and --clang-headers")
        stage(args.prefix, args.cache or args.prefix / "packages", args.clang_headers)
    write_definitions(args.prefix / "ucrt64")
    if sys.platform == "win32" and not args.defs_only:
        import ctypes
        import os

        with (os.add_dll_directory(str((args.prefix / "ucrt64/bin").resolve())),
              os.add_dll_directory(str((args.prefix / "ffmpeg/bin").resolve()))):
            for dll in ("libass-9.dll", "libplacebo-387.dll", "avcodec-62.dll",
                        "avformat-62.dll", "avdevice-62.dll", "avfilter-11.dll",
                        "avutil-60.dll", "swscale-9.dll", "swresample-6.dll"):
                ctypes.CDLL(dll)


if __name__ == "__main__":
    main()
