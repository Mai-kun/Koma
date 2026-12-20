"""Generate disposable H.264/AAC playback fixtures with FFmpeg + libx264."""
import argparse
from pathlib import Path
import subprocess


def generate(directory, size, rate, seconds):
    variable = rate == "vfr"
    source = f"testsrc2=size={size}:rate={60 if variable else rate}:duration={seconds}"
    select = ["-vf", r"select=if(lt(mod(t\,2)\,1)\,1\,not(mod(n\,3)))",
              "-fps_mode", "vfr"] if variable else []
    path = directory / f"{size}-{rate}.mkv"
    subprocess.run([
        "ffmpeg", "-n", "-nostdin", "-v", "error", "-filter_threads", "1",
        "-f", "lavfi", "-i", source,
        "-f", "lavfi", "-i", f"anullsrc=r=48000:cl=stereo:d={seconds}",
        *select, "-c:v", "libx264", "-preset", "veryfast", "-crf", "20",
        "-pix_fmt", "yuv420p", "-threads:v", "3", "-g", "120", "-bf", "3",
        "-sc_threshold", "0", "-c:a", "aac", "-threads:a", "1", path,
    ], check=True)
    with path.with_suffix(".json").open("xb") as metadata:
        subprocess.run(["ffprobe", "-v", "error", "-of", "json", "-show_streams",
                        "-show_format", path], stdout=metadata, check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=False)
    for resolution in ("1280x720", "1920x1080"):
        generate(args.directory, resolution, 60, 66)
    for fps in (24, 25, 30, 50, 60, "vfr"):
        generate(args.directory, "480x270", fps, 10)
