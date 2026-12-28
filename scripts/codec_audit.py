"""Verify the linked AVCodec registries in separate processes to avoid same-name DLL reuse."""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys


EXPECTED = {"h264": {"h264_koma"}, "hevc": {"hevc_koma"}, "aac": {"aac_koma"}, "aac_latm": set()}
ENCODERS = {"h264": {"h264_mf", "h264_nvenc"}, "hevc": {"hevc_mf", "hevc_nvenc"},
            "aac": {"aac_mf"}, "aac_latm": set()}


def validate(rows, tools):
    for role, expected in (("decoder", EXPECTED), ("encoder", ENCODERS)):
        for codec, names in expected.items():
            actual = {x["name"] for x in rows if x["codec"] == codec and x["role"] == role}
            if actual != (names if tools or role == "decoder" else set()):
                raise ValueError(f"Unexpected {codec} {role} registry: {sorted(actual)}")
    if not tools and any(x["role"] == "encoder" for x in rows):
        raise ValueError("Encoder in playback library")


def inspect(path):
    class Codec(ctypes.Structure):
        # Public AVCodec prefix in libavcodec 62.
        _fields_ = [("name", ctypes.c_char_p), ("long_name", ctypes.c_char_p),
                    ("type", ctypes.c_int), ("id", ctypes.c_int)]

    lib = ctypes.WinDLL(str(path), winmode=0x900)  # DLL_LOAD_DIR | SYSTEM32
    lib.avcodec_version.restype = ctypes.c_uint
    if lib.avcodec_version() >> 16 != 62:
        raise ValueError("Unexpected libavcodec ABI")
    lib.av_codec_iterate.argtypes = [ctypes.POINTER(ctypes.c_void_p)]
    lib.av_codec_iterate.restype = ctypes.POINTER(Codec)
    lib.av_codec_is_decoder.argtypes = [ctypes.POINTER(Codec)]
    lib.avcodec_get_name.argtypes = [ctypes.c_int]
    lib.avcodec_get_name.restype = ctypes.c_char_p
    iterator = ctypes.c_void_p()
    rows = []
    while codec := lib.av_codec_iterate(ctypes.byref(iterator)):
        rows.append(dict(name=codec.contents.name.decode(),
                         codec=lib.avcodec_get_name(codec.contents.id).decode(),
                         role="decoder" if lib.av_codec_is_decoder(codec) else "encoder"))
    return rows


def audit(root, manifest):
    inventory = json.loads(manifest.read_bytes())
    if inventory.get("codec_profile") != "system":
        raise ValueError("Expected system codec inventory")
    report = {}
    for name, group in (("playback", inventory), ("tools", inventory["tools"])):
        folder = root if name == "playback" else root / "tools"
        for row in group["files"]:
            file = folder / (row["name"] if row["source"] else "Koma.exe")
            if file.resolve().parent != folder or hashlib.sha256(file.read_bytes()).hexdigest() != row["sha256"]:
                raise ValueError(f"Payload mismatch: {file.name}")
        rows = json.loads(subprocess.check_output(
            [sys.executable, "-IB", __file__, "--library", str(folder / "avcodec-62.dll")],
            timeout=30, cwd=os.environ["SystemRoot"]))
        validate(rows, name == "tools")
        report[name] = rows
    return report


if __name__ == "__main__":
    if sys.argv[1] == "--library":
        print(json.dumps(inspect(Path(sys.argv[2]).resolve())))
    else:
        print(json.dumps(audit(Path(sys.argv[1]).resolve(), Path(sys.argv[2])), indent=2))
