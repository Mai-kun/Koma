"""Fail closed when the registered codecs differ from the inspected configuration."""
import unittest

from codec_audit import validate


class CodecAudit(unittest.TestCase):
    def test_exact_profiles(self):
        playback = [dict(name=name + "_koma", role="decoder", codec=name)
                    for name in ("h264", "hevc", "aac")]
        tools = playback + [dict(name=name, role="encoder", codec=name.split("_")[0])
                            for name in ("h264_mf", "hevc_mf", "aac_mf", "h264_nvenc", "hevc_nvenc")]
        validate(playback, False)
        validate(tools, True)
        for rows, is_tools in ((playback, False), (tools, True)):
            for codec in ("h264", "hevc", "aac", "aac_latm"):
                for role in ("decoder", "encoder"):
                    with self.subTest(codec=codec, role=role, tools=is_tools):
                        with self.assertRaises(ValueError):
                            validate(rows + [dict(name=codec, role=role, codec=codec)], is_tools)
            for index in range(len(rows)):
                with self.assertRaises(ValueError):
                    validate(rows[:index] + rows[index+1:], is_tools)
        with self.assertRaises(ValueError):
            validate(tools, False)
