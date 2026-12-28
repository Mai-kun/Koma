"""Compare short, disposable fixtures with independent Windows FFmpeg profiles."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def decode(tools, path, home, system):
    def run(program, *args):
        env = dict(SystemRoot=os.environ["SystemRoot"], KOMA_HOME=str(home),
                   TEMP=str(home), TMP=str(home), PATH=os.environ["SystemRoot"] + r"\System32")
        result = subprocess.run([tools / (program + ".exe"), "-v", "error", *args],
                                capture_output=True, timeout=60, cwd=home, env=env)
        if result.returncode or result.stderr:
            raise ValueError(f"{program} failed ({result.returncode}): "
                             + result.stderr.decode(errors="replace")[-512:])
        return result.stdout

    data = json.loads(run("ffprobe", "-select_streams", "v:0", "-show_frames", "-show_entries",
                          "stream=codec_name,profile,width,height,time_base,color_range,color_space,"
                          "color_transfer,color_primaries,sample_aspect_ratio:frame=pts,pix_fmt,width,height",
                          "-of", "json", path))
    stream, = data["streams"]
    codec = stream["codec_name"]
    if codec not in {"h264", "hevc"} or not data["frames"]:
        raise ValueError("Expected a decoded AVC or HEVC fixture")
    ten = stream.get("profile") == "Main 10"
    formats = {f["pix_fmt"] for f in data["frames"]}
    if system and formats != ({"p010le"} if ten else {"nv12"}):
        raise ValueError(f"Unexpected transfer format {formats}")
    output = run("ffmpeg", "-nostdin", "-xerror", "-copyts", "-threads:v", "1",
                 "-c:v", codec + ("_koma" if system else ""), "-i", path, "-map", "0:v:0",
                 "-fps_mode", "passthrough", "-enc_time_base", "demux",
                 "-pix_fmt", "yuv420p10le" if ten else "yuv420p", "-c:v", "rawvideo",
                 "-threads:v", "1", "-f", "framehash", "-hash", "sha256", "-")
    hashes = [line.split(",")[-1].strip() for line in output.decode().splitlines()
              if line and not line.startswith("#")]
    if len(hashes) != len(data["frames"]):
        raise ValueError("Different FFprobe and FFmpeg frame counts")
    return dict(stream=stream, formats=sorted(formats), sha256=hashes,
                frames=[[f["pts"], f["width"], f["height"]] for f in data["frames"]])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("system", type=Path)
    parser.add_argument("fixtures", type=Path, nargs="+")
    args = parser.parse_args()
    dirs = [args.reference.resolve(), args.system.resolve()]
    if dirs[0] == dirs[1]:
        parser.error("Use separate development and system tool directories")
    success = True
    with tempfile.TemporaryDirectory() as home:
        for path in args.fixtures:
            row = dict(fixture=path.name, source=digest(path))
            for i, key in enumerate(("reference", "system")):
                row[key] = decode(dirs[i], path.resolve(), Path(home), bool(i))
            row["equal"] = all(row["reference"][k] == row["system"][k]
                               for k in ("stream", "frames", "sha256")) and row["source"] == digest(path)
            print(json.dumps(row), flush=True)
            success &= row["equal"]
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
