"""Run the Windows 60 or 120 fps acceptance matrix on a prebuilt release.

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

from analyze_playback import BACKENDS, audit_identities, source_pts
from bench_startup import Desktop, cpu_load

SAMPLE_SECONDS = 5
STREAK = 6
HOST_LIMIT = 22
BACKGROUND_LIMIT = 25


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def validate_fixture_rate(pts, fps):
    """Verify genuine CFR identities, not just the filename; allow 1 ms MKV rounding."""
    steady = [p for p in pts if 2_000_000 <= p < 62_000_000]
    if len(steady) != 60 * fps or any(
        abs((p - 2_000_000) * fps - i * 1_000_000) > 1000 * fps
        for i, p in enumerate(steady)
    ):
        raise ValueError(f"Expected a zero-origin {fps} fps CFR fixture throughout [2,62)s")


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
    ids = row.get("identities", {})
    if (row["runner"]["exit"] or "cpu" not in row or "metrics" not in row
            or row["metrics"]["unclassified"] != 0
            or not ids or ids["missing"] or ids["unexpected"] or ids["duplicates"]):
        reasons.append("validation_failed")
    if not row["guard"]["quiet"]:
        reasons.append("no_quiet_preflight")
    if "cpu" in row and row["cpu"]["background_pct"] > BACKGROUND_LIMIT:
        reasons.append("background_over_limit")
    row.update(reasons=reasons, admitted=not reasons)
    if "metrics" in row:
        m = row["metrics"]
        row["below_drop_limit"] = (
            1000 * m["drops"] < m["drops"] + m["changed_pts"]
            and bool(ids) and 1000 * len(ids["late"]) < ids["expected"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("media", type=Path)
    parser.add_argument("--exe", type=Path, default=Path("target/release/media-player.exe"))
    parser.add_argument("--mode", choices=[*BACKENDS, "both"], default="both",
                        help="mf: one packaged system-decoder run per size; both: legacy sw + hw")
    parser.add_argument("--fps", type=int, choices=[60, 120], default=60)
    parser.add_argument("--size", choices=["1280x720", "1920x1080", "both"], default="both")
    parser.add_argument("--preflight-budget-s", type=int, default=1200)
    parser.add_argument("--require-quiet", action="store_true",
                        help="Skip a launch if the six-sample preflight fails")
    args = parser.parse_args()
    if not 0 <= args.preflight_budget_s <= 1200:
        parser.error("Preflight budget must be 0..1200 seconds")
    out = args.output
    sizes = ("1280x720", "1920x1080") if args.size == "both" else (args.size,)
    modes = ("sw", "hw") if args.mode == "both" else (args.mode,)
    cases = [(mode, args.media / f"{size}-{args.fps}.mkv") for size in sizes for mode in modes]
    desktop = Desktop()
    files = dict.fromkeys([args.exe, *(clip for _, clip in cases)])
    metadata = dict(sha256={str(path): digest(path) for path in files},
                    modes=modes, sizes=sizes, fixture_fps=args.fps,
                    preflight_budget_s=args.preflight_budget_s, require_quiet=args.require_quiet, max_host_pct=HOST_LIMIT,
                    required_consecutive_samples=STREAK, sample_s=SAMPLE_SECONDS,
                    max_background_pct=BACKGROUND_LIMIT, media_interval_s=[2, 62],
                    cpu_interval_s=64)
    out.mkdir(parents=True, exist_ok=False)
    (out / "settings.json").write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    # Decode once per input before admission, outside the measurement.
    sources = {}
    for _, clip in cases:
        if clip not in sources:
            sources[clip] = source_pts(clip)
            validate_fixture_rate(sources[clip], args.fps)
            (out / f"{clip.stem}.pts.json").write_text(json.dumps(sources[clip]), encoding="utf-8")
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
            if args.require_quiet and not guard["quiet"]:
                row = dict(case=key, guard=guard, launched=False, admitted=False,
                           reasons=["no_quiet_preflight"])
                print(json.dumps(row), file=results, flush=True)
                print(json.dumps(row), flush=True)
                rows.append(row)
                continue
            row = dict(case=key, guard=guard, launched=True, launch_unix_s=time.time())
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
                    try:
                        row["identities"] = audit_identities(
                            trace.read_text(encoding="utf-8", errors="replace"),
                            sources[clip], 2_000_000, 62_000_000)
                    except (KeyError, ValueError) as error:
                        row["identity_error"] = str(error)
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
