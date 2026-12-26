"""Run the Windows 60 fps acceptance matrix on a prebuilt release.

Run in the staged MSVC shell from the repository root. See docs/PERFORMANCE.md.
Exit 1 indicates failed validation, 2 incomplete admission, 3 an admitted
drop-rate miss. Review clock, cadence and queue distributions separately.
"""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time

from bench_startup import Desktop, cpu_load

SAMPLE_SECONDS = 5
STREAK = 6
HOST_LIMIT = 22
BACKGROUND_LIMIT = 25


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def preflight(desktop, key, budget, output):
    start = previous_time = time.monotonic()
    before = desktop.host_times()
    streak = samples = 0
    while time.monotonic() + SAMPLE_SECONDS <= start + budget:
        time.sleep(SAMPLE_SECONDS)
        after = desktop.host_times()
        now = time.monotonic()
        usage = cpu_load(before, after)
        samples += 1
        streak = streak + 1 if usage <= HOST_LIMIT else 0
        record = dict(case=key, unix_s=time.time(), seconds=now - previous_time,
                      host_pct=usage, streak=streak, sample=samples)
        print(json.dumps(record), file=output, flush=True)
        before, previous_time = after, now
        if streak == STREAK:
            break
    return dict(quiet=streak == STREAK, samples=samples, waited_s=time.monotonic() - start,
                allocated_s=budget)


def invoke(script, args, destination):
    argv = ["-B", "-u", f"scripts/{script}.py", *map(str, args)]
    with destination.open("xb") as stream:
        result = subprocess.run([sys.executable, *argv], stdout=stream, stderr=subprocess.STDOUT)
    return dict(command=subprocess.list2cmdline(["python", *argv]), exit=result.returncode)


def classify(row):
    reasons = []
    if row["runner"]["exit"] or "cpu" not in row or "metrics" not in row:
        reasons.append("validation_failed")
    if not row["guard"]["quiet"]:
        reasons.append("no_quiet_preflight")
    if "cpu" in row and row["cpu"]["background_pct"] > BACKGROUND_LIMIT:
        reasons.append("background_over_limit")
    row.update(reasons=reasons, admitted=not reasons)
    if "metrics" in row:
        m = row["metrics"]
        row["below_drop_limit"] = 1000 * m["drops"] < m["drops"] + m["changed_pts"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("media", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    args = parser.parse_args()
    out = args.output
    cases = [(mode, args.media / f"{size}-60.mkv")
             for size in ("1280x720", "1920x1080") for mode in ("sw", "hw")]
    desktop = Desktop()
    files = dict.fromkeys([args.exe, *(clip for _, clip in cases)])
    metadata = dict(sha256={str(path): digest(path) for path in files},
                    preflight_budget_s=1200, max_host_pct=HOST_LIMIT,
                    required_consecutive_samples=STREAK, sample_s=SAMPLE_SECONDS,
                    max_background_pct=BACKGROUND_LIMIT, media_interval_s=[2, 62],
                    cpu_interval_s=64)
    out.mkdir(parents=True, exist_ok=False)
    (out / "settings.json").write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    remaining = metadata["preflight_budget_s"]
    rows = []
    with (out / "preflight.jsonl").open("x", encoding="utf-8") as history, \
            (out / "results.jsonl").open("x", encoding="utf-8") as results:
        for index, (mode, clip) in enumerate(cases):
            key = f"{mode}-{clip.stem}"
            dest = out / key
            # Share the remaining preflight allowance evenly, carrying unused time forward.
            guard = preflight(desktop, key, remaining / (len(cases) - index), history)
            remaining = max(0, remaining - guard["waited_s"])
            row = dict(case=key, guard=guard, launch_unix_s=time.time())
            row["runner"] = invoke("bench_playback", [dest, clip, "--mode", mode, "--exe", args.exe],
                                   out / f"{key}.runner.log")
            trace = dest / f"{key}.log"
            cpu = trace.with_suffix(".json")
            if cpu.exists():
                row["cpu"] = json.loads(cpu.read_text(encoding="utf-8"))
            if trace.exists():
                stats = out / f"{key}.analysis.log"
                row["analysis"] = invoke("analyze_playback", ["--seconds", 60, trace], stats)
                if row["analysis"]["exit"] == 0:
                    row["metrics"] = json.loads(stats.read_text(encoding="utf-8"))
            classify(row)
            print(json.dumps(row), file=results, flush=True)
            print(json.dumps(row), flush=True)
            rows.append(row)
    if any("validation_failed" in r["reasons"] for r in rows):
        return 1
    if not all(r["admitted"] for r in rows):
        return 2
    return 0 if all(r["below_drop_limit"] for r in rows) else 3


if __name__ == "__main__":
    sys.exit(main())
