"""Assemble the x64 UCRT build inputs. The application remains x86_64-pc-windows-msvc."""
import argparse
import hashlib
import json
import re
from pathlib import Path
import tarfile
import zipfile

from setup_msvc import package, store

ROOT = Path(__file__).parent
LOCK = json.loads((ROOT / "controlled-packages.json").read_text())
HOST = {"make", "pkgconf", "nasm"}


def checksum(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def stage(prefix, profile="development"):
    cache = prefix / "packages"
    cache.mkdir(parents=True, exist_ok=True)
    excluded = {"openh264", "kvazaar"} if profile == "system" else set()
    inputs = {k: package(cache, row["url"], row["sha256"])
              for k, row in LOCK.items() if k not in excluded}
    with zipfile.ZipFile(inputs.pop("llvm")) as archive:
        for i in archive.infolist():
            if not i.is_dir():
                store(prefix / "llvm", i.filename.split("/", 1)[1], archive.read(i))
    source = prefix / "source"
    if source.exists():
        raise ValueError("Use a fresh source directory")
    with tarfile.open(inputs.pop("ffmpeg"), "r:gz") as archive:
        archive.extractall(source, filter="data")
    if profile == "system":
        import system_codecs
        system_codecs.install(next(source.glob("FFmpeg-*")))
    ucrt = json.loads((ROOT / "msvc-packages.json").read_text())["ucrt64"]
    for filename, digest in ucrt.items():
        inputs[filename] = package(cache, "https://repo.msys2.org/mingw/ucrt64/" + filename, digest)
    for name, path in inputs.items():
        with tarfile.open(path, "r:zst") as archive:
            for entry in archive:
                if not (entry.isfile() or entry.islnk()):
                    continue
                member = entry.name
                if name in HOST:
                    if not member.startswith("usr/bin/"):
                        continue
                elif not (member.startswith("ucrt64/include/") or
                          member.startswith("ucrt64/lib/") and member.endswith((".dll.a", ".pc")) or
                          member.startswith("ucrt64/bin/") and member.endswith(".dll")):
                    continue
                data = archive.extractfile(entry).read()
                if member.endswith(".pc"):
                    data = data.replace(b"prefix=/ucrt64", b"prefix=${pcfiledir}/../..")
                store(prefix, member, data)
    print("Staged verified native build inputs")


def recipe_digest(profile="development"):
    digest = hashlib.sha256()
    for name in ("controlled_native.py", "controlled_ffmpeg.sh", "controlled_placebo.py",
                 "controlled-packages.json", "placebo-sources.json", "msvc-packages.json",
                 "setup_msvc.py", "build_controlled.ps1"):
        digest.update(name.encode() + b"\0")
        digest.update((ROOT / name).read_bytes().replace(b"\r\n", b"\n"))
    if profile == "system":
        for path in [ROOT / "system_codecs.py", *sorted((ROOT / "mf").glob("koma_*"))]:
            digest.update(path.name.encode() + b"\0" + path.read_bytes().replace(b"\r\n", b"\n"))
    return digest.hexdigest()


def features(build, mode, profile="development"):
    result = set()
    for name in ("config.h", "config_components.h"):
        text = (build / name).read_text(encoding="utf-8")
        result.update(re.findall(r"^#define CONFIG_(\w+) 1$", text, re.M))
    license_id = "GPL version 3 or later" if profile == "system" else "LGPL version 2.1 or later"
    if f'#define FFMPEG_LICENSE "{license_id}"' not in (build / "config.h").read_text():
        raise ValueError("Unexpected FFmpeg license")
    need = {"SHARED", "LIBDAV1D_DECODER", "H264_DECODER", "HEVC_DECODER", "AAC_DECODER",
            "SUBRIP_DECODER", "MOVTEXT_DECODER", "ZLIB", "SWSCALE", "SWRESAMPLE"}
    for codec in ("H264", "HEVC", "AV1", "VP9"):
        need.update({codec + "_D3D11VA_HWACCEL", codec + "_D3D11VA2_HWACCEL"})
    banned = {"NONFREE", "NETWORK", "GPL", "AUTODETECT", "STATIC"}
    if mode == "playback":
        need.add("YUV4MPEGPIPE_DEMUXER")
        banned.update({"AVDEVICE", "AVFILTER", "FFMPEG", "FFPROBE"})
        banned.update(k for k in result if k.endswith(("_ENCODER", "_MUXER")))
    elif mode == "tools":
        need.update({"FFMPEG", "FFPROBE", "WRAPPED_AVFRAME_DECODER", "PCM_S16LE_MUXER",
                     "FD_PROTOCOL", "PIPE_PROTOCOL", "LIBOPENH264_ENCODER",
                     "LIBKVAZAAR_ENCODER", "LIBVPX_VP9_ENCODER", "LIBAOM_AV1_ENCODER",
                     "LIBMP3LAME_ENCODER", "LIBOPUS_ENCODER", "AAC_ENCODER", "FLAC_ENCODER",
                     "H264_NVENC_ENCODER", "HEVC_NVENC_ENCODER", "AV1_NVENC_ENCODER",
                     "SUBTITLES_FILTER", "LUTRGB_FILTER", "GEQ_FILTER", "MP4_MUXER",
                     "MATROSKA_MUXER", "WEBM_MUXER"})
    else:
        raise ValueError("Invalid FFmpeg profile")
    if profile == "system":
        need.update({"MEDIAFOUNDATION", "GPL", "VERSION3", "H264_MP4TOANNEXB_BSF",
                     "HEVC_MP4TOANNEXB_BSF"})
        banned.remove("GPL")
        for codec in ("H264", "HEVC", "AAC"):
            need.add(codec + "_KOMA_DECODER")
            if mode == "tools":
                need.add(codec + "_MF_ENCODER")
        excluded = {"LIBOPENH264", "LIBKVAZAAR", "LIBOPENH264_ENCODER", "LIBKVAZAAR_ENCODER",
                    "AAC_ENCODER", "AAC_DECODER", "AAC_LATM_DECODER", "AAC_FIXED_DECODER",
                    "H264_DECODER", "HEVC_DECODER"}
        for codec in ("H264", "HEVC"):
            excluded.update({codec + "_D3D11VA_HWACCEL", codec + "_D3D11VA2_HWACCEL"})
        need -= excluded
        banned.update(excluded)
        for key in result:
            if key.endswith("_DECODER") and any(k in key for k in ("H264", "HEVC", "AAC")):
                if key not in {"H264_KOMA_DECODER", "HEVC_KOMA_DECODER", "AAC_KOMA_DECODER"}:
                    banned.add(key)
    if need - result or banned & result:
        raise ValueError(f"{mode}: missing {sorted(need-result)}, unexpected {sorted(banned & result)}")
    return sorted(result)


def finish(prefix, profile="development"):
    import shutil
    from setup_msvc import definition, write_definitions
    receipt = {"codec_profile": profile, "recipe_sha256": recipe_digest(profile), "built": {}, "profiles": {}}
    for mode, directory in (("playback", "ffmpeg"), ("tools", "tools")):
        build = prefix / ("build-" + mode)
        installed = build / "stage/koma" / mode
        receipt["profiles"][mode] = {
            "compiler": re.search(r'^#define CC_IDENT "([^"]+)"', (build / "config.h").read_text(), re.M)[1],
            "enabled": features(build, mode, profile),
            "configure": (build / "configure.args").read_text().splitlines(),
        }
        for item in (installed / "bin").iterdir():
            if item.suffix not in (".dll", ".exe"):
                continue
            key = directory + "/bin/" + item.name
            store(prefix, key, item.read_bytes())
            receipt["built"][key] = checksum(prefix / key)
            if mode == "playback":
                name = item.stem.split("-")[0]
                store(prefix, f"ffmpeg/lib/{name}.def", definition(item).encode("ascii"))
        if mode == "playback":
            shutil.copytree(installed / "include", prefix / "ffmpeg/include", dirs_exist_ok=True)
    lib = "bin/libplacebo-387.dll"
    pl = prefix / "placebo"
    metadata = json.loads((pl / "build.json").read_text())
    if (checksum(pl / lib) != metadata["sha256"]
            or checksum(ROOT / "controlled_placebo.py") != metadata["script_sha256"]
            or checksum(ROOT / "placebo-sources.json") != metadata["manifest_sha256"]):
        raise ValueError("Unmatched libplacebo build")
    shutil.copytree(pl / "include", prefix / "ucrt64/include", dirs_exist_ok=True)
    store(prefix, "ucrt64/" + lib, (pl / lib).read_bytes())
    receipt["built"]["ucrt64/" + lib] = metadata["sha256"]
    write_definitions(prefix / "ucrt64")
    store(prefix, "controlled.json", (json.dumps(receipt, indent=2, sort_keys=True) + "\n").encode())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("--profile", choices=["system", "development"], default="development")
    parser.add_argument("--finish", action="store_true")
    parser.add_argument("--clang-headers", type=Path)
    args = parser.parse_args()
    if args.finish:
        finish(args.prefix.resolve(), args.profile)
    else:
        stage(args.prefix.resolve(), args.profile)
        if args.clang_headers:
            from setup_msvc import stage_clang
            stage_clang(args.prefix, args.prefix / "packages", args.clang_headers)
