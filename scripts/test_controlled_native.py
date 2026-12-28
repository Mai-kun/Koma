"""Verify the FFmpeg profile gates without invoking compilers."""
from pathlib import Path
import tempfile
import unittest

from controlled_native import features


class NativeTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        (self.root / "config.h").write_text('#define FFMPEG_LICENSE "LGPL version 2.1 or later"\n')
        self.base = set("SHARED LIBDAV1D_DECODER H264_DECODER HEVC_DECODER AAC_DECODER "
                        "SUBRIP_DECODER MOVTEXT_DECODER YUV4MPEGPIPE_DEMUXER ZLIB SWSCALE SWRESAMPLE".split())
        for codec in ("H264", "HEVC", "AV1", "VP9"):
            for api in ("D3D11VA", "D3D11VA2"):
                self.base.add(f"{codec}_{api}_HWACCEL")

    def read(self, enabled, mode="playback"):
        (self.root / "config_components.h").write_text(
            "".join(f"#define CONFIG_{name} 1\n" for name in enabled))
        return set(features(self.root, mode))

    def test_require_d3d11va_and_cli(self):
        self.assertEqual(self.read(self.base), self.base)
        with self.assertRaisesRegex(ValueError, "YUV4MPEGPIPE"):
            self.read(self.base - {"YUV4MPEGPIPE_DEMUXER"})
        with self.assertRaisesRegex(ValueError, "HEVC_D3D11VA2"):
            self.read(self.base - {"HEVC_D3D11VA2_HWACCEL"})
        with self.assertRaisesRegex(ValueError, "FFPROBE"):
            self.read(self.base, "tools")

    def test_system_profile_requires_installed_decoders_and_rejects_software(self):
        (self.root / "config.h").write_text('#define FFMPEG_LICENSE "GPL version 3 or later"\n')
        system = {name for name in self.base if not name.startswith(("H264_", "HEVC_", "AAC_"))}
        system.update("MEDIAFOUNDATION GPL VERSION3 H264_MP4TOANNEXB_BSF HEVC_MP4TOANNEXB_BSF "
                      "H264_KOMA_DECODER HEVC_KOMA_DECODER AAC_KOMA_DECODER".split())

        def verify(enabled):
            (self.root / "config_components.h").write_text(
                "".join(f"#define CONFIG_{name} 1\n" for name in enabled))
            return set(features(self.root, "playback", "system"))

        self.assertEqual(verify(system), system)
        for name in ("H264_DECODER", "HEVC_DECODER", "AAC_DECODER", "AAC_LATM_DECODER",
                     "H264_D3D11VA_HWACCEL", "LIBOPENH264", "LIBKVAZAAR", "NONFREE"):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, name):
                verify(system | {name})
        with self.assertRaisesRegex(ValueError, "AAC_KOMA_DECODER"):
            verify(system - {"AAC_KOMA_DECODER"})

    def test_reject_feature_leaks(self):
        for name in ("NETWORK", "NONFREE", "AVFILTER", "AAC_ENCODER", "MOV_MUXER"):
            with self.subTest(name=name), self.assertRaisesRegex(ValueError, name):
                self.read(self.base | {name})
        (self.root / "config.h").write_text("")
        with self.assertRaisesRegex(ValueError, "license"):
            self.read(self.base)
