"""Summarize uninterrupted Koma underlay traces. Completion is not presentation."""
import argparse
from datetime import datetime
import json
import math
from pathlib import Path
import re
import statistics
import subprocess


BACKENDS = {"sw": ("software", "yuv420p"), "hw": ("d3d11va", "nv12"),
            "mf": ("media-foundation", "nv12")}


def validate_backend(text, mode):
    observed = set(re.findall(r'backend="([^"]+)".*output_format=(\w+)', text))
    if mode not in BACKENDS:
        raise ValueError(f"Unknown backend mode: {mode}")
    expected = BACKENDS[mode]
    if " ERROR " in text or "hw open timeout" in text or observed != {expected}:
        raise ValueError(f"Playback failed or unexpected backend. Expected {expected}, saw {observed}")


def distribution(values):
    if not values:
        return None
    data = sorted(values)
    return dict(n=len(data), median=statistics.median(data),
                p95=data[math.ceil(.95 * len(data)) - 1], maximum=data[-1])


def audit_identities(text, expected, start, end):
    """Match the fixture's presentation timestamps, independently of draw clock."""
    ids = [pts for pts in expected if start <= pts < end]
    if not ids or ids != sorted(set(ids)):
        raise ValueError("Missing or non-unique source frame identities")
    drawn, late = [], []
    serials = set()
    for line in text.splitlines():
        if "koma_frame:" not in line:
            continue
        if "stale generation" in line:
            raise ValueError("Stale generation in continuous playback")
        if "video underlay" not in line and "late replacement" not in line:
            continue
        fields = dict(re.findall(r"(\w+)=(-?\d+)", line))
        serials.add(fields.get("serial"))
        pts = int(fields["pts_us"])
        if start <= pts < end:
            if "late replacement" in line:
                late.append(pts)
            elif not drawn or drawn[-1] != pts:
                drawn.append(pts)
    if len(serials) != 1 or None in serials or drawn != sorted(drawn):
        raise ValueError("Discontinuous frame identities")
    observed = set(drawn + late)
    return dict(expected=len(ids), drawn=len(drawn), late=late,
                missing=sorted(set(ids) - observed), unexpected=sorted(observed - set(ids)),
                duplicates=len(drawn) + len(late) - len(observed))


def source_pts(clip):
    # Fixed Matroska controls have a zero origin and millisecond PTS.
    result = subprocess.check_output([
        "ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries",
        "stream=time_base,start_pts:frame=best_effort_timestamp", "-of", "json", clip])
    data = json.loads(result)
    stream, = data["streams"]
    if stream["time_base"] != "1/1000" or stream["start_pts"] != 0:
        raise ValueError("Unexpected fixture time base or origin")
    return [int(frame["best_effort_timestamp"]) * 1000 for frame in data["frames"]]


def analyze(text, start, end):
    rows = []
    late = 0
    for line in text.splitlines():
        if "koma_frame:" not in line:
            continue
        fields = {k: int(v) for k, v in re.findall(r"(\w+)=(\d+)", line)}
        if "late replacement" in line:
            late += 1
        if "video underlay" in line:
            if "elapsed_us" in fields:
                fields["time"] = fields["elapsed_us"]
            else:
                utc = datetime.fromisoformat(line.split()[0].replace("Z", "+00:00"))
                fields["time"] = round(utc.timestamp() * 1_000_000)
            fields["late"] = late
            rows.append(fields)
    if not rows or rows[-1]["clock_us"] < end:
        raise ValueError("Incomplete playback interval")
    if any(b["clock_us"] < a["clock_us"] or b["dropped"] < a["dropped"]
           or a.get("serial") != b.get("serial") for a, b in zip(rows, rows[1:])):
        raise ValueError("Discontinuous trace. Analyze generations separately")
    prior = [r for r in rows if r["clock_us"] < start]
    steady = [r for r in rows if start <= r["clock_us"] < end]
    if not prior or not steady:
        raise ValueError("Missing startup or steady samples")
    prev = prior[-1]
    drops = steady[-1]["dropped"] - prev["dropped"]
    late = steady[-1]["late"] - prev["late"]
    selected = [r for a, r in zip([prev] + steady, steady) if r["pts_us"] != a["pts_us"]]
    if not selected:
        raise ValueError("No media progress")
    backend = re.findall(r'backend="([^"]+)".*output_format=(\w+)', text)
    intervals = [(b["time"] - a["time"]) / 1000 for a, b in zip(selected, selected[1:])]
    # A 10 ms output callback and a 60 Hz video clock realign every
    # three frames. Also expose short/long counts to quantify the amplitude.
    lag3 = None
    if len(intervals) >= 5 and len(set(intervals[:-3])) > 1 and len(set(intervals[3:])) > 1:
        lag3 = statistics.correlation(intervals[:-3], intervals[3:])
    return dict(
        backend=backend, errors=text.count(" ERROR "), startup_drops=prev["dropped"],
        draws=len(steady), changed_pts=len(selected), repeats=len(steady)-len(selected),
        drops=drops, late_replacements=late if "serial" in prev else None, unclassified=drops-late,
        drop_pct=round(100 * drops / (drops + len(selected)), 4),
        monotonic="elapsed_us" in prev,
        observed_wall_s=(steady[-1]["time"] - prev["time"]) / 1_000_000,
        abs_clock_ms=distribution([abs(r["clock_us"] - r["pts_us"]) / 1000 for r in selected]),
        interval_ms=distribution(intervals), lag3=lag3,
        under_10ms=sum(dt < 10 for dt in intervals), over_24ms=sum(dt > 24 for dt in intervals),
        render_us=distribution([r["render_us"] for r in steady if "render_us" in r]),
        upload_us=distribution([r["upload_us"] for r in steady if "upload_us" in r]),
        empty_after_draw=(sum(r["queue"] == r["pending"] == 0 for r in steady)
                          if "queue" in prev else None),
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("logs", nargs="+", type=Path)
    parser.add_argument("--seconds", type=int, default=60)
    args = parser.parse_args()
    for path in args.logs:
        text = path.read_text(encoding="utf-8", errors="replace")
        prefix = path.name.split("-", 1)[0]
        if prefix in BACKENDS:
            validate_backend(text, prefix)
        result = analyze(text, 2_000_000, (2 + args.seconds) * 1_000_000)
        print(json.dumps({"log": path.name, **result}))
