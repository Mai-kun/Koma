"""Generate a disposable VFR player fixture with libx264 and a decoded PTS oracle."""
import argparse
import json
from pathlib import Path
import subprocess


def generate(directory):
    directory.mkdir(parents=True, exist_ok=False)
    subs = []
    for language, text in [("en", "Embedded English"), ("fr", "Français"), ("eng", "Sidecar")]:
        path = directory / (f"player.{language}.srt" if language == "eng" else f"{language}.srt")
        path.write_text("".join(
            f"{n + 1}\n00:00:{n * 5:02},100 --> 00:00:{n * 5 + 4:02},900\n{text} {n + 1}\n\n"
            for n in range(4)), encoding="utf-8")
        subs.append(path)
    metadata = directory / "chapters.ffmeta"
    metadata.write_text(";FFMETADATA1\n" + "".join(
        f"[CHAPTER]\nTIMEBASE=1/1000\nSTART={n * 5000}\nEND={(n + 1) * 5000}\ntitle=Part {n+1}\n"
        for n in range(4)), encoding="utf-8")
    clip = directory / "player.mkv"
    subprocess.run([
        "ffmpeg", "-n", "-nostdin", "-v", "error", "-filter_threads", "1",
        "-f", "lavfi", "-i", "testsrc2=size=480x270:rate=25:duration=20",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=20",
        "-itsoffset", "0.375", "-f", "lavfi", "-i", "sine=frequency=660:sample_rate=44100:duration=19.625",
        "-i", subs[0], "-i", subs[1], "-f", "ffmetadata", "-i", metadata,
        "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s", "-map", "4:s",
        "-map_chapters", "5", "-vf", r"select=not(mod(n\,2))+not(mod(n\,5))",
        "-fps_mode", "vfr", "-c:v", "libx264", "-preset", "veryfast", "-crf", "20",
        "-pix_fmt", "yuv420p", "-threads:v", "2", "-g", "150", "-bf", "3", "-sc_threshold", "0",
        "-force_key_frames", "5,10,15", "-c:a", "pcm_s16le", "-ac:a:0", "2", "-ac:a:1", "1",
        "-metadata:s:a:0", "title=Stereo", "-metadata:s:a:0", "language=eng",
        "-metadata:s:a:1", "title=Delayed mono", "-metadata:s:a:1", "language=fra",
        "-disposition:a:0", "default", "-disposition:a:1", "0",
        "-c:s", "srt", "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=fra",
        "-disposition:s:0", "default", "-disposition:s:1", "forced", clip,
    ], check=True)
    probe = ["ffprobe", "-v", "error", "-of", "json"]
    info = json.loads(subprocess.check_output([*probe, "-show_streams", "-show_chapters", clip]))
    frames = json.loads(subprocess.check_output([
        *probe, "-select_streams", "v:0", "-show_frames", "-show_entries",
        "frame=best_effort_timestamp_time,pict_type,key_frame", clip]))["frames"]
    pts = [round(float(f["best_effort_timestamp_time"]) * 1e6) for f in frames]
    if (len(info["chapters"]) != 4 or len(info["streams"]) != 5
            or not any(f["pict_type"] == "B" for f in frames)
            or {b - a for a, b in zip(pts, pts[1:])} != {40_000, 80_000}):
        raise RuntimeError("Unexpected chapter, stream or VFR fixture layout")
    info["pts_us"] = [t - pts[0] for t in pts]
    info["keyframes_us"] = [t for t, f in zip(info["pts_us"], frames) if f["key_frame"]]
    (directory / "oracle.json").write_text(json.dumps(info, indent=2), encoding="utf-8")
    print(clip, len(pts), "frames, keyframes", info["keyframes_us"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    generate(parser.parse_args().directory)
