"""Apply Koma's Windows decoder additions to a fresh, locked FFmpeg source tree."""
from pathlib import Path


def insert(file, marker, addition):
    source = file.read_text(encoding="utf-8")
    if source.count(marker) != 1 or addition in source:
        raise ValueError(f"Unexpected FFmpeg base in {file.name}")
    file.write_bytes(source.replace(marker, addition + marker).encode("utf-8"))


def license_cli(source):
    """Keep upstream terms, identify the license of this linked combination."""
    file = source / "fftools/opt_common.c"
    text = file.read_text(encoding="utf-8")
    start = text.index("#elif CONFIG_GPLV3\n")
    end = text.index("#elif CONFIG_GPL\n", start)
    old = r'''    "the Free Software Foundation; either version 3 of the License, or\n"
    "(at your option) any later version.\n"'''
    new = r'''    "the Free Software Foundation, version 3 only for this combined build.\n"
    "Koma contributors added Windows Media Foundation adapters on 2026-12-28.\n"
    "Original FFmpeg files retain their upstream licenses.\n"'''
    if text[start:end].count(old) != 1:
        raise ValueError("Unexpected CLI license text")
    file.write_bytes((text[:start] + text[start:end].replace(old, new) + text[end:]).encode())


def register(source):
    license_cli(source)
    codec = source / "libavcodec"
    insert(codec / "allcodecs.c", "extern const FFCodec ff_h264_decoder;",
           """extern const FFCodec ff_h264_koma_decoder;
extern const FFCodec ff_hevc_koma_decoder;
extern const FFCodec ff_aac_koma_decoder;
""")
    insert(codec / "Makefile", "OBJS-$(CONFIG_H264_DECODER)",
           "OBJS-$(CONFIG_H264_KOMA_DECODER) += koma_mf.o koma_video.o koma_audio.o\n")
    insert(source / "configure", "aac_mf_encoder_deps=",
           """h264_koma_decoder_deps="mediafoundation"
hevc_koma_decoder_deps="mediafoundation"
aac_koma_decoder_deps="mediafoundation"
h264_koma_decoder_select="h264_mp4toannexb_bsf"
hevc_koma_decoder_select="hevc_mp4toannexb_bsf"
aac_koma_decoder_select="adts_header mpeg4audio"
""")


def install(source):
    register(source)
    for name in ("koma_mf.h", "koma_mf.c", "koma_audio.c", "koma_video.c"):
        src = Path(__file__).parent / "mf" / name
        (source / "libavcodec" / name).write_bytes(src.read_bytes().replace(b"\r\n", b"\n"))
