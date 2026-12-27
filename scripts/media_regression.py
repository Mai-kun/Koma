"""Generate integration inputs with FFmpeg, or run the ignored media tests.

python3 scripts/media_regression.py generate NEW_DIR
python scripts/media_regression.py run NEW_DIR TEST_EXE [--hardware]

Generation requires ffprobe and FFmpeg with x264, x265, lame and Vorbis.
Run the prebuilt Rust test binary in its native DLL/library environment.
Hardware mode adds device tests that require actual Main 10 acceleration.
"""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile


FFMPEG = ["ffmpeg", "-v", "error", "-n", "-filter_threads", "1"]


def sine(seconds):
    return ["-f", "lavfi", "-i", f"sine=frequency=440:sample_rate=48000:duration={seconds}"]


def make_video(path, video_seconds, audio_seconds, cue=None):
    subprocess.run([
        *FFMPEG, "-f", "lavfi", "-i", f"testsrc2=size=640x360:rate=24:duration={video_seconds}",
        *sine(audio_seconds), *(["-i", cue] if cue else []), "-map", "0:v", "-map", "1:a",
        *(["-map", "2:s", "-c:s", "srt"] if cue else []),
        "-c:v", "libx264", "-threads:v", "2", "-preset", "veryfast", "-g", "96",
        "-bf", "3", "-sc_threshold", "0", "-ac", "2", "-c:a", "aac",
        "-threads:a", "1", path,
    ], check=True)


def generate(root):
    root.mkdir(parents=True, exist_ok=False)
    video = root / "video"
    audio = root / "audio"
    video.mkdir()
    audio.mkdir()
    subprocess.run([sys.executable, Path(__file__).with_name("color_fixture.py"),
                    root / "fixture.mkv"], check=True)
    for extension, codec in [("flac", "flac"), ("mp3", "libmp3lame"),
                             ("ogg", "libvorbis"), ("m4a", "aac")]:
        subprocess.run([*FFMPEG, *sine(12), "-ac", "2", "-threads", "1",
                        "-c:a", codec, audio / f"tone.{extension}"], check=True)
    cue = video / "cue.srt"
    cue.write_text("1\n00:00:00,000 --> 00:00:10,000\nKoma seek test\n\n", encoding="utf-8")
    seek = video / "seek.mkv"
    make_video(seek, 12, 12, cue)
    subprocess.run([*FFMPEG, "-i", seek, "-map", "0", "-c", "copy",
                    "-output_ts_offset", "3", video / "offset.mkv"], check=True)
    for seconds in (15, 30):
        make_video(video / f"tail{seconds}.mkv", seconds, 1)


def run(root, binary, hardware):
    env = {k: v for k, v in os.environ.items() if not k.startswith("KOMA_")}
    env["KOMA_TEST_AUDIO_DIR"] = str(root / "audio")
    main10 = root / "fixture.mkv"
    seek = root / "video" / "seek.mkv"
    offset = root / "video" / "offset.mkv"

    def test(name, fixture, hw=False):
        variables = dict(env, KOMA_REPRO_FILE=str(fixture))
        if not hw:
            variables["KOMA_DECODER_SW"] = "1"
        elif os.environ.get("KOMA_VAAPI_DEVICE"):
            variables["KOMA_VAAPI_DEVICE"] = os.environ["KOMA_VAAPI_DEVICE"]
        print(f"\n{'hw' if hw else 'sw'} {name} {fixture.name}", flush=True)
        with tempfile.TemporaryDirectory(prefix="koma-media-") as home:
            variables["KOMA_HOME"] = str(Path(home).resolve())
            result = subprocess.run(
                [binary, name, "--ignored", "--exact", "--nocapture"],
                env=variables, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60,
            )
        print(result.stdout.decode("utf-8", errors="replace"), flush=True)
        result.check_returncode()
        if b"test result: ok. 1 passed;" not in result.stdout:
            raise SystemExit(f"Expected exactly one passing test for {name}")

    test("media::audio_dec::tests::real_formats_decode_and_seek", root / "audio")
    test("media::snapshot::integration::snapshot_first_frame", seek)
    for hw in [False, True] if hardware else [False]:
        for case in ["koma_decoder_monotonic", "koma_main10_session", "koma_repro_pipeline"]:
            test(f"media::video_dec::tests::{case}", main10, hw)
        test("media::video_dec::tests::koma_repro_pipeline", seek, hw)
        test("media::video_dec::tests::koma_seek_generations", seek, hw)
        test("media::video_dec::tests::koma_seek_generations", offset, hw)
        for seconds in (15, 30):
            test("media::video_dec::tests::koma_short_audio_tail",
                 root / "video" / f"tail{seconds}.mkv", hw)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("generate").add_argument("root", type=Path)
    runner = commands.add_parser("run")
    runner.add_argument("root", type=Path)
    runner.add_argument("binary", type=Path)
    runner.add_argument("--hardware", action="store_true")
    args = parser.parse_args()
    if args.command == "generate":
        generate(args.root.resolve())
    else:
        run(args.root.resolve(), args.binary.resolve(strict=True), args.hardware)
