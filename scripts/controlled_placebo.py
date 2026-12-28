"""Build Koma's Windows OpenGL + LittleCMS libplacebo DLL in a staged LLVM prefix."""

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import venv

from runtime_pe import imports
from setup_msvc import definition, package, store


ROOT = Path(__file__).resolve().parent
LOCK = ROOT / "placebo-sources.json"
ENABLED = ("opengl", "gl-proc-addr", "lcms", "dovi")
DISABLED = ("d3d11", "vulkan", "vk-proc-addr", "shaderc", "glslang", "libdovi", "unwind", "xxhash")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def unpack(cache, work, row):
    name = row["url"].rsplit("/", 1)[1]
    saved = ROOT.parent / "target/final/msys/artifacts"
    if not (cache / name).exists() and (saved / name).is_file():
        store(cache, name, package(saved, row["url"], row["sha256"]).read_bytes())
    with tarfile.open(package(cache, row["url"], row["sha256"]), "r:zst") as archive:
        data = archive.extractfile(row["member"]).read()
    if hashlib.sha256(data).hexdigest() != row["member_sha256"]:
        raise ValueError(f"Bad upstream archive in {name}")
    with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as source:
        source.extractall(work, filter="data")
        return work / source.getnames()[0]


def prepare(prefix, work, lock):
    cache = prefix / "packages"
    cache.mkdir(exist_ok=True)
    roots = {name: unpack(cache, work, row) for name, row in lock["sources"].items()}
    # Even the disabled Vulkan backend compiles stubs against vulkan.h.
    # libc++ may need the fast_float fallback in src/convert.cc.
    source = roots["libplacebo"]
    for key, subdir in (("fast_float", "fast_float"), ("Vulkan", "Vulkan-Headers")):
        shutil.copytree(roots[key] / "include", source / "3rdparty" / subdir / "include")

    abi = f"cp3{sys.version_info.minor}"
    wheels = [package(cache, **row) for row in lock["wheels"]
              if "-cp3" not in row["url"] or f"-{abi}-{abi}-" in row["url"]]
    tools = work / "tools"
    venv.EnvBuilder(with_pip=True).create(tools)
    python = tools / "Scripts/python.exe"
    subprocess.run([python, "-I", "-m", "pip", "--isolated", "--disable-pip-version-check",
                    "install", "--no-index", "--no-cache-dir", "--no-deps", *wheels], check=True)
    return roots, tools, [wheel.name for wheel in wheels]


def isolate_lcms(prefix, work, expected):
    # Do not let the original UCRT64 libplacebo headers leak into this build.
    # Only use the dynamic LittleCMS import library, without its optional plugin.
    lcms = work / "lcms"
    hashes = {}
    for name, sha256 in expected.items():
        data = (prefix / "ucrt64" / name).read_bytes()
        hashes[name] = hashlib.sha256(data).hexdigest()
        if hashes[name] != sha256:
            raise ValueError(f"Unverified LittleCMS input {name}")
        store(lcms, name, data)
    (lcms / "lcms2.pc").write_text(
        "Name: lcms2\nDescription: LittleCMS 2\nVersion: 2.20\n"
        'Libs: "${pcfiledir}/lib/liblcms2.dll.a"\nCflags: -I"${pcfiledir}/include"\n',
        encoding="utf-8")
    return hashes


def build(prefix, work, roots, tools, wheels, lock):
    lcms = isolate_lcms(prefix, work, lock["lcms2"])
    llvm = prefix / "llvm/bin"
    scripts = tools / "Scripts"
    env = os.environ.copy()
    for key in ("CFLAGS", "CXXFLAGS", "CPPFLAGS", "LDFLAGS", "CPATH", "INCLUDE", "LIB",
                "LIBRARY_PATH", "PYTHONPATH", "PYTHONHOME", "PKG_CONFIG_PATH",
                "PKG_CONFIG_SYSROOT_DIR", "CC_LD", "CXX_LD", "DESTDIR"):
        env.pop(key, None)
    env.update(PATH=os.pathsep.join(map(str, (scripts, llvm, Path(os.environ["SystemRoot"]) / "System32"))),
               CC="clang", CXX="clang++", AR="llvm-ar", WINDRES="windres", STRIP="llvm-strip",
               PKG_CONFIG=f'"{(tools / "Lib/site-packages/pkgconf/.bin/pkgconf.exe").as_posix()}"',
               PKG_CONFIG_LIBDIR=str(work / "lcms"), PYTHONNOUSERSITE="1",
               SOURCE_DATE_EPOCH="1793007852")
    options = [
        "--wrap-mode=nodownload", "--default-library=shared", "--buildtype=release",
        "-Ddemos=false", "-Dtests=false", "-Db_ndebug=true",
        "-Dcpp_link_args=-static-libstdc++ -static-libgcc -Wl,--no-insert-timestamp",
        *(f"-D{key}=enabled" for key in ENABLED),
        *(f"-D{key}=disabled" for key in DISABLED),
    ]
    install = work / "install"
    meson = scripts / "meson.exe"
    subprocess.run([meson, "setup", "build", roots["libplacebo"], "--prefix", install, *options],
                   check=True, cwd=work, env=env)
    subprocess.run([scripts / "ninja.exe", "-C", "build", "install"], check=True, cwd=work, env=env)

    dll = install / "bin/libplacebo-387.dll"
    normal, delayed = imports(dll.read_bytes())
    dependencies = set(normal + delayed)
    forbidden = {"libdovi.dll", "libshaderc_shared.dll", "libspirv-cross-c-shared.dll", "vulkan-1.dll"}
    if "liblcms2-2.dll" not in dependencies or forbidden & dependencies:
        raise ValueError(f"Unexpected libplacebo imports {sorted(dependencies)}")
    if "    pl_log_create_387\n" not in definition(dll):
        raise ValueError("Missing versioned libplacebo constructor")
    config = (install / "include/libplacebo/config.h").read_text()
    for key in ENABLED + DISABLED:
        flag = "PL_HAVE_" + key.upper().replace("-", "_")
        if (f"#define {flag} 1" in config) != (key in ENABLED):
            raise ValueError(f"Unexpected feature {flag}")

    notices = install / "share/licenses"
    glad_license = tools / "Lib/site-packages/glad2-2.0.8.dist-info/LICENSE"
    store(notices / "glad2", "LICENSE", glad_license.read_bytes())
    for key, root in roots.items():
        for path in root.glob("LICENSE*"):
            if path.is_file():
                store(notices / key, path.name, path.read_bytes())
            else:
                shutil.copytree(path, notices / key / path.name)
    result = dict(sha256=digest(dll), imports=normal, delay_imports=delayed, options=options,
                  wheels=wheels, lcms2=lcms, manifest_sha256=digest(LOCK), script_sha256=digest(Path(__file__)))
    (install / "build.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    install.rename(prefix / "placebo")
    print(json.dumps(result, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("--prepare-only", action="store_true", help="Verify sources and prepare tools only")
    parser.add_argument("--runtime-sources", action="store_true", help="Also retain compiler runtime sources")
    args = parser.parse_args()
    if sys.platform != "win32" or sys.version_info[:2] not in ((3, 14), (3, 15)):
        parser.error("Use Windows x64 CPython 3.14 or 3.15")
    prefix = args.prefix.resolve()
    if not args.prepare_only and (prefix / "placebo").exists():
        parser.error("Use a fresh output directory for libplacebo")
    lock = json.loads(LOCK.read_text(encoding="utf-8"))
    base = prefix / "placebo-work"
    base.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(dir=base))
    print(f"Working in {work}", flush=True)
    roots, tools, wheels = prepare(prefix, work, lock)
    if args.runtime_sources:
        for row in lock["runtime_sources"]:
            package(prefix / "packages", **row)
    if not args.prepare_only:
        build(prefix, work, roots, tools, wheels, lock)


if __name__ == "__main__":
    main()
