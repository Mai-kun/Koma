"""Short disposable video export cases. Requires FFmpeg and ffprobe on PATH.

python -B scripts/wave05_fixtures.py generate target/w05/media
python -B scripts/wave05_fixtures.py check target/w05/media/copy.mp4 out.mkv --copy --start 1 --end 3
python -B scripts/wave05_fixtures.py check target/w05/media/vfr.mkv out.mp4 --start .5 --end 2.5 --audio 1

The checker is for these four-second fixtures only. It buffers their small
decoded thumbnails and mono PCM. Never use a personal media directory.
"""

import argparse
import array
import hashlib
import json
import re
import subprocess
from pathlib import Path


SDR = ["-color_range", "tv", "-colorspace", "bt709", "-color_primaries", "bt709",
       "-color_trc", "bt709", "-chroma_sample_location", "left"]
# The staged FFmpeg needs the transfer and primaries on the frames themselves.
TAG_SDR = "setparams=range=tv:colorspace=bt709:color_primaries=bt709:color_trc=bt709"
TAG_PQ = "setparams=range=tv:colorspace=bt2020nc:color_primaries=bt2020:color_trc=smpte2084"
COLOR_FIELDS = ("color_range", "color_space", "color_primaries", "color_transfer")
BT709 = ("tv", "bt709", "bt709", "bt709")
PQ = ("tv", "bt2020nc", "bt2020", "smpte2084")
H264 = ["-c:v", "libopenh264", "-threads:v", "1", "-b:v", "1800k", "-pix_fmt", "yuv420p"]
CUES = [(100, 800), (1250, 1750), (2100, 3000), (3500, 3950)]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def ffmpeg(*args):
    return subprocess.check_output(["ffmpeg", "-v", "error", "-xerror", "-nostdin", "-n",
                                    "-filter_threads", "1", "-threads", "1", *args], timeout=60)


def probe(path, *args):
    return json.loads(subprocess.check_output(
        ["ffprobe", "-v", "error", "-of", "json", *args, path], timeout=30))


def frames(path):
    return probe(path, "-select_streams", "v:0", "-show_frames", "-show_entries",
                 "frame=best_effort_timestamp_time,pict_type,key_frame")["frames"]


def pts(rows):
    return [round(float(row["best_effort_timestamp_time"]) * 1_000_000) for row in rows]


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def pulse(i):
    # Known offsets and frequencies identify the chosen audio stream.
    return ["-f", "lavfi", "-i", f"aevalsrc=0.5*sin(2*PI*{440+220*i}*t)*"
            rf"lt(mod(t+{.75-.25*i}\,1)\,0.12):s=48000:d=4"]


def stamp(ms):
    return f"00:00:{ms//1000:02},{ms%1000:03}"


def generate(root):
    root.mkdir(parents=True, exist_ok=False)
    for name in ("English", "French", "sidecar"):
        (root / f"{name}.srt").write_text("".join(
            f"{n}\n{stamp(a)} --> {stamp(b)}\n{name} {n}\n\n"
            for n, (a, b) in enumerate(CUES, 1)), encoding="utf-8")
    meta = root / "chapters.ffmeta"
    meta.write_text(";FFMETADATA1\n" + "".join(
        f"[CHAPTER]\nTIMEBASE=1/1000\nSTART={n*2000}\nEND={n*2000+2000}\ntitle=Part {n+1}\n"
        for n in range(2)), encoding="utf-8")
    # Asymmetric chroma quadrants and seven large binary luma stripes. Every
    # frame has its own identity, even after long-GOP compression and scaling.
    raw = root / "pattern.yuv"
    with raw.open("xb") as file:
        for n in range(80):
            bits = bytes(180 if n & (1 << (x // 48)) else 65 for x in range(320))
            file.write(bytes([135]) * 320 * 24 + bits * 144 + bytes([90]) * 320 * 24)
            for plane in ((90, 150, 128, 180), (160, 92, 75, 130)):
                for a, b in (plane[:2], plane[2:]):
                    file.write((bytes([a]) * 64 + bytes([b]) * 96) * 48)
    source = ["-f", "rawvideo", "-pixel_format", "yuv420p", "-video_size", "320x192",
              "-framerate", "20", "-i", raw]
    copy = root / "copy.mp4"
    ffmpeg(*source, "-vf", TAG_SDR, *H264, *SDR, "-g", "20", "-force_key_frames", "1,2,3", copy)
    ffmpeg("-i", copy, *pulse(0), "-c:v", "copy", "-c:a", "aac", root / "cfr.mp4")
    ffmpeg(*pulse(2), "-c:a", "pcm_s16le", root / "replace.wav")
    ffmpeg(*source, *pulse(0), *pulse(1), "-i", root / "English.srt", "-i", root / "French.srt",
           "-f", "ffmetadata", "-i", meta, "-map", "0:v", "-map", "1:a", "-map", "2:a",
           "-map", "3:s", "-map", "4:s", "-map_chapters", "5",
           "-vf", r"select=not(mod(n\,2))+not(mod(n\,5))," + TAG_SDR, "-fps_mode", "passthrough",
           *H264, *SDR, "-g", "120", "-c:a", "aac", "-c:s", "srt",
           "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=fra",
           "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=fra",
           "-disposition:a:0", "default", "-disposition:a:1", "0",
           "-disposition:s:0", "default", "-disposition:s:1", "forced", root / "vfr.mkv")
    ffmpeg("-i", copy, "-c", "copy", "-output_ts_offset", "3", root / "delayed.mp4")
    ffmpeg(*source, "-vf", "setsar=4/3," + TAG_SDR, *H264, *SDR, root / "anamorphic.mp4")
    ffmpeg("-display_rotation:v:0", "90", "-i", root / "anamorphic.mp4", "-c", "copy",
           root / "rotated.mp4")
    # MPEG-4 Part 2 supplies reordered frames and exercises untagged SD fallback.
    ffmpeg(*source, "-c:v", "mpeg4", "-threads:v", "1", "-bf", "2", "-g", "80",
           "-q:v", "3", root / "bframes.mp4")
    ffmpeg(*source, "-vf", "format=yuv444p,crop=317:189:1:1," + TAG_SDR, "-c:v", "ffv1",
           "-threads:v", "1", *SDR, root / "odd.mkv")
    ffmpeg(*source, "-vf", "format=yuv420p10le," + TAG_PQ, "-c:v", "ffv1", "-threads:v", "1",
           "-color_range", "tv", "-color_trc", "smpte2084", "-colorspace", "bt2020nc",
           "-color_primaries", "bt2020", root / "hdr.mkv")
    raw.unlink()
    oracle = {}
    for path in sorted(root.iterdir()):
        record = {"sha256": digest(path)}
        if path.suffix in (".mp4", ".mkv"):
            rows = frames(path)
            times = pts(rows)
            record.update(pts_us=times, keys_us=[t for t, f in zip(times, rows) if f["key_frame"]],
                          b_frames=sum(f["pict_type"] == "B" for f in rows),
                          **probe(path, "-show_streams", "-show_chapters"))
            require(len(rows) == (48 if path.name == "vfr.mkv" else 80), path.name)
            video = record["streams"][0]
            tags = tuple(video.get(field) for field in COLOR_FIELDS)
            expected = {"hdr.mkv": PQ, "bframes.mp4": (None,) * 4}.get(path.name, BT709)
            require(tags == expected, f"{path.name} color tags {tags} vs {expected}")
            if path.name == "hdr.mkv":
                require(video["pix_fmt"] == "yuv420p10le", "HDR fixture must be 10-bit")
        oracle[path.name] = record
    require({0, 1000000, 2000000, 3000000} <= set(oracle["copy.mp4"]["keys_us"]), "missing IDR")
    require(oracle["bframes.mp4"]["b_frames"], "missing B frames")
    require(oracle["delayed.mp4"]["pts_us"][0] == 3000000, "missing timestamp offset")
    vfr = oracle["vfr.mkv"]
    require(len(vfr["streams"]) == 5 and len(vfr["chapters"]) == 2, "missing streams or chapters")
    times = vfr["pts_us"]
    require({b-a for a, b in zip(times, times[1:])} == {50000, 100000}, "unexpected VFR times")
    (root / "oracle.json").write_text(json.dumps(oracle, indent=2), encoding="utf-8")
    print(json.dumps({name: row["sha256"] for name, row in oracle.items()}, indent=2))


def packets(path, stream):
    return probe(path, "-select_streams", stream, "-show_packets", "-show_data_hash", "sha256",
                 "-show_entries", "packet=pts_time,dts_time,data_hash,flags")["packets"]


def thumbnails(path, transform="null"):
    data = ffmpeg("-noautorotate", "-i", path, "-map", "0:v:0", "-vf",
                  transform + ",scale=80:48:flags=area,format=rgb24", "-fps_mode", "passthrough",
                  "-enc_time_base:v", "filter", "-threads:v", "1", "-f", "rawvideo", "-")
    size = 80 * 48 * 3
    require(len(data) % size == 0, "incomplete thumbnail")
    return [data[i:i+size] for i in range(0, len(data), size)]


def check_audio(args, audio, video_start):
    require(len(audio) == int(args.audio != "none"), "unexpected audio stream count")
    if not audio:
        return {}
    pcm = array.array("h", ffmpeg("-i", args.output, "-map", "0:a", "-ac", "1", "-ar", "48000",
                                  "-f", "s16le", "-"))
    require(abs(len(pcm)/48000 - (args.end-args.start)/args.rate) <= .065, "unexpected PCM length")
    # Five millisecond windows keep a separate onset test from the length check.
    active = [max(map(abs, pcm[i:i+240])) > 4000 for i in range(0, len(pcm), 240)]
    origin = float(audio[0].get("start_time", 0)) - video_start
    onsets = [round(i*.005 + origin, 4) for i, on in enumerate(active)
              if on and (i == 0 or not active[i-1])]
    index = ("0", "1", "replace").index(args.audio)
    expected = []
    for i in range(4):
        start = i + .25*(index+1) + args.offset
        if start < args.end and start+.12 > args.start:
            expected.append(round(max(0, start-args.start)/args.rate, 4))
    require(len(expected) == len(onsets) and all(abs(x-y) <= .035 for x, y in zip(expected, onsets)),
            f"audio onset mismatch {expected} vs {onsets}")
    return {"actual_pulses_s": onsets, "expected_pulses_s": expected, "pcm_samples": len(pcm)}


def check_subs(args, subs, video_start):
    require(len(subs) == int(args.sub != "none"), "unexpected subtitle stream count")
    if not subs:
        return []
    text = ffmpeg("-i", args.output, "-map", "0:s:0", "-f", "srt", "-").decode().replace("\r", "")
    cues = re.findall(r"00:00:(\d\d,\d+) --> 00:00:(\d\d,\d+)\n([^\n]+)", text)
    expected = []
    label = {"0": "English", "1": "French", "external": "sidecar"}[args.sub]
    for i, (start, end) in enumerate(CUES, 1):
        a = max(args.start, start/1000)
        b = min(args.end, end/1000)
        if b > a:
            expected.append(((a-args.start)/args.rate, (b-args.start)/args.rate, f"{label} {i}"))
    require(len(cues) == len(expected), f"cue count mismatch {cues} vs {expected}")
    for (a, b, label), cue in zip(expected, cues):
        x, y = [float(t.replace(",", "."))-video_start for t in cue[:2]]
        require(cue[2] == label and abs(x-a) <= .03 and abs(y-b) <= .03, f"incorrect cue {cue}")
    return cues


def check(args):
    oracle = json.loads((args.source.parent / "oracle.json").read_text(encoding="utf-8"))
    for path in [args.source, args.source.parent / "replace.wav", args.source.parent / "sidecar.srt"]:
        require(digest(path) == oracle[path.name]["sha256"], f"changed input {path.name}")
    source = oracle[args.source.name]
    times = source["pts_us"]
    selected = [i for i, t in enumerate(times)
                if round(args.start*1e6) <= t-times[0] < round(args.end*1e6)]
    require(selected, "empty reference interval")
    actual = pts(frames(args.output))
    expected = [round((times[i]-times[selected[0]])/args.rate) for i in selected]
    require(len(actual) == len(expected), f"frame count {len(actual)} vs {len(expected)}")
    delta = max(abs(a-actual[0]-e) for a, e in zip(actual, expected))
    require(delta <= 1500 and abs(actual[0]) <= 125000, f"unexpected PTS start or spacing {actual}")
    data = probe(args.output, "-show_streams", "-show_chapters", "-show_format")
    streams = data["streams"]
    video, = [s for s in streams if s["codec_type"] == "video"]
    audio = [s for s in streams if s["codec_type"] == "audio"]
    subs = [s for s in streams if s["codec_type"] == "subtitle"]
    require(len(streams) == 1+len(audio)+len(subs), "unexpected auxiliary streams")
    require(len(data["chapters"]) == args.chapters, "chapter count mismatch")
    if args.codec:
        require(video["codec_name"] == args.codec, "unexpected codec")
    if args.size:
        require(f"{video['width']}x{video['height']}" == args.size, "unexpected raster")
    duration = float(data["format"]["duration"])
    require(abs(duration - (args.end-args.start)/args.rate) <= .125/args.rate + .035,
            f"unexpected duration {duration}")
    expected_tags = tuple(source["streams"][0].get(field) for field in COLOR_FIELDS)
    if args.source.name == "bframes.mp4" and not args.copy:
        expected_tags = ("tv", "smpte170m", "bt709", "bt709")
    actual_tags = tuple(video.get(field) for field in COLOR_FIELDS)
    require(actual_tags == expected_tags, f"output color tags {actual_tags} vs {expected_tags}")
    timestamps = []
    for stream in streams:
        rows = packets(args.output, str(stream["index"]))
        dts = [float(p["dts_time"]) for p in rows if "dts_time" in p]
        require(dts and dts == sorted(dts), "missing or non-monotonic DTS")
        timestamps.append({"index": stream["index"], "packet_count": len(rows),
                           "dts_count": len(dts), "first_dts_s": dts[0], "last_dts_s": dts[-1]})
    result = {"source": args.source.name, "output": args.output.name, "source_sha256": digest(args.source),
              "output_sha256": digest(args.output), "pts_us": actual, "max_pts_error_us": delta,
              "container": data["format"]["format_name"], "duration_s": duration,
              "streams": streams, "chapters": data["chapters"], "packet_times": timestamps}
    if args.copy:
        keep = set(times[i] for i in selected)
        before = [p["data_hash"] for p in packets(args.source, "v:0")
                  if round(float(p["pts_time"])*1e6) in keep]
        after = [p["data_hash"] for p in packets(args.output, "v:0")]
        require(before == after and len(after) == len(selected), "packet payload mismatch")
        result["matching_video_packets"] = len(after)
    reference = thumbnails(args.source, args.transform)
    decoded = thumbnails(args.output)
    require(len(decoded) == len(selected) and len(reference) == len(times), "thumbnail count mismatch")
    errors = [sum(abs(a-b) for a, b in zip(reference[i], frame))/len(frame)
              for i, frame in zip(selected, decoded)]
    require(max(errors) <= 6, f"wrong frame content or transform, max RGB MAE {max(errors)}")
    result.update(source_frames=selected, max_frame_rgb_mae=max(errors),
                  audio=check_audio(args, audio, actual[0]/1e6),
                  subtitles=check_subs(args, subs, actual[0]/1e6))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("generate").add_argument("root", type=Path)
    inspect = commands.add_parser("check")
    inspect.add_argument("source", type=Path)
    inspect.add_argument("output", type=Path)
    inspect.add_argument("--copy", action="store_true")
    inspect.add_argument("--start", type=float, default=0.)
    inspect.add_argument("--end", type=float, default=4.)
    inspect.add_argument("--rate", type=float, default=1.)
    inspect.add_argument("--offset", type=float, default=0., help="Audio delay in source seconds")
    inspect.add_argument("--audio", choices=("none", "0", "1", "replace"), default="none")
    inspect.add_argument("--sub", choices=("none", "0", "1", "external"), default="none")
    inspect.add_argument("--chapters", type=int, default=0)
    inspect.add_argument("--codec")
    inspect.add_argument("--size")
    inspect.add_argument("--transform", default="null", help="Reference filter on unrotated input")
    options = parser.parse_args()
    if options.action == "generate":
        generate(options.root)
    else:
        check(options)
