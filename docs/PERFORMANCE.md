# Performance measurements

## 0.1.6 production-profile comparison

Use the preserved, checksum-verified public 0.1.5 portable and the staged 0.1.6 system-codec build. The existing paired startup harness has a distinct production profile: PNG and HEVC Main 10 Media Foundation/P010. It requires the actual backend, format, codec-open marks and matching pixels. Do not count the same Media Foundation route as separate software and D3D11VA observations. The legacy profile remains available for development builds.

```powershell
python -B scripts/bench_startup.py target/new-startup --baseline $baselineExe --exe $candidateExe --profile system-mf --fixtures target/wave011 --video-fixture target/wave01/koma-709-main10.mkv --runs 20 --max-background-cpu 25 --extra-pairs 5 --admission-seconds 60
$env:PATH = "$candidateDirectory/tools;$env:PATH"
python -B -u scripts/bench_sustained.py target/new-mf60 target/new-fixtures --exe $candidateExe --mode mf --fps 60 --size 1920x1080 --require-quiet --preflight-budget-s 90
python -B -u scripts/bench_sustained.py target/new-mf120 target/new-fixtures --exe $candidateExe --mode mf --fps 120 --size 1920x1080 --require-quiet --preflight-budget-s 90
```

Use new output directories and repeat sustained runs against the public baseline. `--mode mf` requires the observed Media Foundation/NV12 backend for 8-bit H.264. The 66 s, zero-origin constant-rate Matroska fixtures must have independently decoded source identities in [2,62) s: 3,600 at 60 fps, 7,200 at 120 fps. A 1080p source played in an 800 x 600 window does not qualify full-screen display cadence. Record the actual monitor/refresh and concurrent load separately; none of these logs proves physical scanout or audible sync. Missing quiet-host admission remains a blocked measurement, not a pass. Existing targets are unchanged.

## 0.1.5 targeted checks

Use the [desktop maintenance fixtures](TESTING.md#desktop-maintenance-015) on the prebuilt release. Keep timing separate from compilation, screen capture and logging. Record per-process memory and child lifetimes, idle redraws, frame drops, device underruns and time to exit. Compare with the same media and host admission on the baseline. Retain rejected samples and identify the active decoder. The following limits describe implementation choices, not measured working sets.

* Alternate a long animation with static images. Test pause, stepping, repeated loops and switching while decoding. Encoded input is limited to 64 MiB, a side to 8192 pixels and one RGBA canvas to 32 MiB. History retains two to eight frames depending on dimensions. Account separately for the pending frame, codec buffers, source bytes and GPU textures.
* Sweep the timeline during playback and then leave it. Verify no preview child at startup, one active decode at most and replacement of queued requests. The hover delay is 120 ms and samples use 250 ms intervals. Twelve cached RGBA frames up to 256 × 144 occupy at most 1.69 MiB of pixels. Measure the separate decoder process and check cancellation on switch and close.
* Compare playback with and without a single display PNG request. Measure render-thread readback separately from worker encoding. The pixel budget of 8192 × 4320 permits up to 135 MiB per RGBA readback. Check slot exhaustion and release after failed publication.
* Sort and filter a 20,000-file synthetic collection with duplicate names, Unicode and missing files. Check that sorting by size or date leaves decoding lazy and that rapidly replacing a scan releases its results. Exercise the limits for [saved playlists](CONFIGURATION.md#saved-playlists-and-color-presets) separately.

Keep the median targets of 250 ms for an image, 350 ms for software video, 500 ms for hardware video and 10 ms for cached navigation. Representative steady playback should drop less than 0.1% of frames. The 20 ms clock aim measures internal synchronization only. A focused check cannot settle physical timing or extended stability.

## Wave 06 admission and frame coverage

See [Wave 06](WAVE-06.md) for the comparison revisions, blocked cells and diagnostic results. Before a large series, check the desktop and require six consecutive five-second aggregate host samples at or below 22%. Keep the paired startup checks below. Share a bounded waiting allowance across preflight, extra startup waits and sustained cases. Stop early when the workstation stays loaded.

```powershell
python -B -u scripts/bench_sustained.py target/new-quiet-matrix target/wave013/media --require-quiet --preflight-budget-s 780
```

The runner decodes source timestamps with FFprobe outside the timed interval. Use the zero-origin Matroska fixtures with unique millisecond timestamps. Reconcile distinct underlay PTS and genuinely late replacements by source time over [2, 62) seconds, including decisions across interval boundaries. Retain the clock-window denominator as well. Both drop ratios must be strictly below 0.1%. Missing, duplicate or unexpected identities invalidate coverage. Record the full internal absolute clock difference distribution, including the maximum against 20 ms. Client pixels and underlays cannot establish physical scanout or endpoint latency.

## Wave 02 and inherited Windows targets

The [Wave 01.4 gate](WAVE-01.4.md) remains open. Authorization to work on video retained the startup, navigation, steady drop and clock targets. Use the preserved release from production commit `5d5dfe6` for Wave 02 comparisons. Record both builds' revisions, executable hashes, native prefix, hardware, driver, OS, display refresh rate, media, window size, renderer settings and logging in the [verification record](WAVE-02.md). Finish builds, encoding and stress runs before benchmarking. Leave unrelated processes alone. Record other load, including GPU and storage activity where available. Use a fresh output directory for each series.

Keep the primary comparison neutral with live diagnostics hidden. Measure corrections separately on identical inputs, for example with `KOMA_VIDEO_EDITS=shadows=0.8,highlights=0.35,vignette=0.1,sepia=0.75`. These numbers are slider positions. Record first-use and steady render costs separately. The D overlay samples the latest CPU draw time and queue state. Use frame traces for distributions. Keep the 20 ms clock aim distinct from the maximum observed error. Report a missed target separately from a blocked admission or a confirmed code regression.

### Paired startup

Compare median time from main to first media AfterRendering against 250 ms for PNG, 350 ms for software video and 500 ms for hardware video. Keep the cached navigation median goal of 10 ms. Recheck first use and cached use separately for any deferred work.

Use the [staged MSVC environment](../BUILDING.md) and an unobstructed accelerated desktop. From the repository root, run the prebuilt release directly. The default fixture directory is `target/wave011`. To regenerate inputs use a fresh directory, create `fixture.mkv` with [the Main 10 generator](TESTING.md#repeatable-artifacts), then generate the PNG in its `images` subdirectory with `ffmpeg -n -f lavfi -i testsrc2=size=1280x720 -frames:v 1 -threads 1 images/test0.png` from that directory.

```powershell
. ./scripts/enter_msvc.ps1 target/msvc
python -B -m unittest discover -s scripts -p test_bench_startup.py
python scripts/bench_startup.py target/new-pairs --fixtures target/wave011 --baseline target/baseline/media-player.exe --exe target/release/media-player.exe --runs 20 --max-background-cpu 25 --extra-pairs 5 --admission-seconds 60
```

Point `--baseline` to a preserved release. The [harness](../scripts/bench_startup.py) cycles photo → software → D3D11VA, alternating build order each round. Each launch uses a new 800×600 process with OS and driver caches left intact. Record the first observation separately if cache state is unknown. A launch requires complete marks, matching pixels and the expected decoder and format for video. Hardware open must begin after Slint component construction.

The summary fingerprints the executables and fixtures. Identical executable hashes make this a repeatability check. Each row names the build or builds that rejected a pair in `rejected_by`. Inspect their `cpu_over_limit` and `error` fields. The optional `trace` entries preserve repeated events. Calculate per-launch spans from `elapsed_us` before aggregating. Emission order can differ from timestamp order on different threads. The [first composition can be hidden](ARCHITECTURE.md#windows-startup-boundaries).

Choose the CPU limit before running. The example requires both builds in each pair to pass a 25% host CPU cap over the preceding 500 ms and a 25% estimated background cap from launch through matching pixels. The latter subtracts process CPU from host CPU across all logical processors. `app_one_core_pct` uses one logical core as its denominator. The 60 s extra wait budget applies across the series. Loaded attempts remain visible after that budget expires. The default 100% limit alone provides no quiet-host guarantee.

Keep logs, `samples.jsonl` and `summary.json`. Report counts, median, nearest-rank p95 and maximum for admitted pairs and all successful runs. Report rejected samples, failures and timeouts. Fewer than 20 valid pairs per mode leaves that comparison incomplete. A timeout ends the series after the current pair.

- External timing covers process creation, window discovery every 40 ms and three client pixel checks every 25 ms until a match. These times include polling delay. `pre_main_estimate_ms` uses UTC across processes and includes logging error. It cannot isolate DLL load time.
- Rust `Instant` markers start at main. Match each operation's start and end across overlapping workers using thread IDs and `elapsed_us`. Track Slint component construction, event-loop entry, GL setup, first decode, upload, underlay submission and media AfterRendering. The first UI frame may precede media. Physical presentation requires an independent measurement.

### Playback and decode throughput

For the final Windows gate, stage the same prefix and use the two existing 66 s inputs generated below. Run the prebuilt release directly. Substitute fresh output and the location of the unchanged fixtures.

```powershell
. ./scripts/enter_msvc.ps1 target/wave011
python -B -u scripts/bench_sustained.py target/new-matrix target/wave013/media
```

The [matrix](../scripts/bench_sustained.py) requires six consecutive five-second host CPU samples ≤22% before **each** run. The 1,200 s total admission budget is divided among remaining cases with unused time carried forward. It excludes playback. The runner still captures a diagnostic trace when the preflight expires. A valid run also requires ≤25% background CPU across the 64 s observation after window discovery. Four-second slices show shorter bursts. Retain every sample, launch log and summary. The media interval stays [2,62) seconds. Report coverage and misses per case even if the series is incomplete.

Exit 1 indicates an execution or validation problem, 2 incomplete admission, 3 a measured drop miss with full admission. Exit 0 requires all four admitted and strictly below 0.1% using integer counts. Review the clock distribution (median, p95 and maximum), real elapsed time, cadence, identities, queue depth and unexplained losses separately before deciding acceptance. The historical [Wave 01.3 runs](WAVE-01.3.md) used different preflight sequences.

For 60 fps traces, compare the correlation of changed-frame intervals three frames apart and count intervals below 10 ms and above 24 ms. Three frames span five 10 ms audio buffers. The correlation helps distinguish a repeating request pattern from occasional stalls. Compare the clock-error distribution alongside it. Baseline logs use UTC for interval estimates. Current logs record a monotonic timestamp at underlay completion.

Generate media in a fresh directory with FFmpeg, libx264 and ffprobe. The example uses a configured WSL environment and the local [BuildMgr](../AGENTS.md) launcher for heavy encoding. Run the prebuilt Windows application directly in the staged shell.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr\buildmgr.exe'
& $mgr run --agent codex wsl.exe -- python3 scripts/playback_fixtures.py target/new-media
$clips = Get-ChildItem target/new-media/*.mkv
python -B scripts/bench_playback.py target/new-playback $clips.FullName
$long = Get-ChildItem target/new-playback/*.log -Exclude '*480x270*'
$short = Get-ChildItem target/new-playback/*480x270*.log
python -B scripts/analyze_playback.py $long.FullName
python -B scripts/analyze_playback.py --seconds 6 $short.FullName
```

The [generator](../scripts/playback_fixtures.py) writes H.264 YUV420P at CRF 20, veryfast, GOP 120, up to three B-frames, with silent 48 kHz stereo AAC. Save the ffprobe JSON for measured container bitrates. The two 66 s inputs are 720p60 and 1080p60. The 10 s 480×270 controls cover 24, 25, 30, 50 and 60 fps plus alternating 60/20 fps VFR. Check the actual backend and transfer format in every log. A requested hardware run can fall back to software.

The [analyzer](../scripts/analyze_playback.py) takes a continuous 60 s media-clock interval beginning at 2 s for the long clips. Report startup drops separately. The ratio is the change in the cumulative drop counter divided by changed PTS draws plus drops. Repeated draws of the same PTS are separate. Check late replacement events and report unexplained drops. Preserve genuine late frames. Analyze seek generations, pause, resume and EOF separately. Aim for fewer than 0.1% steady drops on representative 60 fps clips, no sustained starvation or periodic stutter, and an absolute PTS–clock difference within 20 ms. Empty queues after a draw alone cannot establish starvation. CPU submission durations, draw timestamps and internal clock deltas cannot establish GPU completion, physical presentation or audible sync.

For demux and decode alone, set `KOMA_REPRO_FILE` to the absolute path of each 66 s clip and `KOMA_REPRO_FRAMES=3960`. Run the [prebuilt test](TESTING.md#additional-media-checks) `koma_decoder_monotonic` in both modes. Record profile, threads, seconds, frames, hardware frames and fps. This excludes probing, codec setup, hardware download, audio decode and rendering. Clear both variables before other tests. For separate queue diagnostics, use `RUST_LOG=info,koma_decode=trace,koma_frame=trace` on a direct player launch and correlate serial and PTS.

## Wave 01.2 Windows comparison

The [paired series and loaded repeat](WAVE-01.2.md) used 20 launches per mode per run. Main to media medians rose from 466 to 569.5 ms for PNG, 554.5 to 650.5 ms for software and 785 to 991 ms for D3D11VA. All three p95 values fell. The repeat ran at 98% median total CPU utilization and was slower. These data do not establish an overall startup improvement. Cached navigation met the median goal at 9.48 ms. At 24 fps the steady absolute clock delta p95 was 18 ms on both decoders. At 60 fps the software trace recorded 75 drops in about seven seconds.

## Wave 01.1 performance observations

2026-12-20, Windows 11 Pro 10.0.26300, Ryzen 5 2600 (12 logical processors), GeForce GTX 1660 SUPER 6 GiB, NVIDIA 610.88 (32.0.16.1088), native GLES 3.2, libplacebo 7.387.0, x86_64-pc-windows-msvc release with thin LTO and one codegen unit. The [verification record](WAVE-01.1.md) identifies the executable and native libraries. Desktop 1920×1080, KOMA_WIN=800x600. CPAL used CABLE Input, 48 kHz, eight channels.

### Startup

Ten fresh process launches per input, cycling PNG → WAV → software Main 10 → D3D11VA Main 10. RUST_LOG=info. No compiler for this project ran during the series. Other workstation activity and OS file caches were uncontrolled. All 40 processes exited 0. No FFmpeg initialization appeared in the PNG or WAV logs. Each D3D11VA run reported a transferred P010 frame. Values are median / nearest-rank p95 in milliseconds. At n=10 the p95 equals the largest observation.

| Input | main to first AfterRendering | main to AfterRendering with media | External launch to visible client pixels |
| --- | ---: | ---: | ---: |
| 1280×720 testsrc2 PNG | 652 / 907 | 780.5 / 1,076 | 577.5 / 898, separate series |
| 12 s 48 kHz stereo WAV | 686 / 952 | No artwork. Decoder open 543.5 / 721 | Audio onset not timed |
| 256×192 HEVC Main 10, software | 761 / 1,971 | 761.5 / 1,971 | 991 / 2,162 |
| Same, D3D11VA | 1,052.5 / 1,929 | 1,052.5 / 1,929 | 1,248 / 2,295 |

The Slint event measures completion of the render callback. Client visibility was sampled separately with GetPixel on the app's client DC after finding the visible window. The harness searched for black, white and orange stripes at x=1/8, 3/8 and 7/8 of the width, halfway down. It waited up to 25 ms between checks. This includes process launch, window discovery and sampling delay. Physical scan-out was not measured. The first PNG matcher expected magenta where the test pattern is cyan. Its timing samples were discarded. A separate ten-launch PNG run matched red, yellow and cyan. Different workstation load prevents subtracting these columns.

The 15–25 ms photo/audio and 35–50 ms video targets were missed. The first run of the final release under concurrent workload took 9,203 ms from main to first software media frame, followed by one D3D11VA open timeout. Even the timed series had outliers before main, including 23,739 ms to the first PNG window. These are first-observed and repeat-launch measurements. No reboot, cache purge or comparable pre-change application run was available. A controlled cold boot and before/after regression comparison remain open.

### Navigation and playback

The built-in KOMA_NAV test cycled through five generated 1280×720 PNGs for twelve steps at 400 ms. Counted only timestamped NAV_TIMING lines to avoid duplicate stderr records. All twelve reported cached=true. TOTAL median was 9.72 ms, p95 11.60 ms. A separate KOMA_MAX_TEX=256 run rendered the tiled image. No before/after cache speedup is inferred.

A separate 12 s 640×360 H.264 testsrc2 clip at 24 fps with 48 kHz AAC and embedded SubRip ran for approximately nine seconds per decoder. RUST_LOG=info,koma_frame=trace recorded completion of successful video underlay draws. Adjacent draws of the same PTS were collapsed. The table uses milliseconds, with median / p95 / max. The absolute difference between video PTS and Koma's playback clock is an internal sync indicator. It excludes device latency and acoustic verification.

| Backend | Draws / distinct PTS | Interval | Absolute PTS–clock difference | Final drop counter | Working set at sample / peak MiB |
| --- | ---: | ---: | ---: | ---: | ---: |
| Software YUV420P | 477 / 216 | 41.54 / 52.32 / 301.66 | 12 / 18 / 300 | 12 | 162.11 / 163.13 |
| D3D11VA → NV12 | 499 / 217 | 41.85 / 50.85 / 99.46 | 10 / 18 / 60 | 2 | 153.10 / 154.14 |

Both runs include startup stalls. A single run per decoder cannot establish a stable speed ranking. A separate Space → seek +5 s → Space test changed the paused PTS and clock to 6.875 s, then resumed. These interactive gaps were excluded from the frame interval table.

### Idle, audio and switching

GetProcessTimes deltas used kernel plus user time divided by measured wall time. CPU is expressed as a percentage of one logical core. GetProcessMemoryInfo supplied working set. The harness allowed 3 s to settle before each 60 s interval.

| State | CPU | Working set start → end MiB | Peak MiB |
| --- | ---: | ---: | ---: |
| Empty window | 0.339% | 72.76 → 75.10 | 75.16 |
| Video paused with Space | 1.094% | 166.46 → 165.42 | 166.46 |

The paused trace held the clock at 1.120 s, final video PTS 1.083 s. It logged no further video underlay draws in the measured interval. OS wakeup counts were not instrumented. In a separate WAV test Windows IAudioMeterInformation for the Koma PID reported normalized peaks of 0.002655 while playing, 0 while paused, and 0.002655 after resume. Ten samples per state were taken 50 ms apart after 550 ms settling. No microphone or loopback audio was recorded.

One release process alternated the Main 10 and H.264 clips ten times using PageDown and PageUp, approximately 1.3 s apart. Eleven opens completed. Working set rose from 164.22 to 207.54 MiB. Windows GPU Process Memory counters for that PID changed from 46.46 to 52.12 MiB dedicated and held at 37.25 MiB shared. Growth merits a longer repeat-to-plateau test. This short run cannot distinguish retained caches, allocator high-water marks and leaks.

Local measurements are in target/wave011/{perf1,phototimes1,smokefinal,switchfinal,meter1}.log and matching evidence subdirectories. Keep startup targets, cold-start measurements and comparisons on the same hardware separate from the WSL reference probe.

## Wave 03 release comparison

**Controlled acceptance is blocked.** Baseline is the preserved Wave 02 release (production 32d0291, documentation 6bc0d935). Candidate is 3c39436. Executable fingerprints are in the external review evidence. Both used the same staged native prefix, fixtures, viewport and default quality. No Koma build ran during these measurements. The OS and driver caches were left intact.

| Diagnostic | Baseline | Candidate | Gate |
|---|---:|---:|---|
| Image from main to first media render | 627 ms | 634 ms | ≤250 ms, blocked |
| Software video | 638 ms | 637 ms | ≤350 ms, blocked |
| D3D11VA | 1,015 ms | 1,024 ms | ≤500 ms, blocked |
| Cached navigation median | 10.51 ms | 10.64 ms | ≤10 ms, diagnostic miss |
| Cached navigation p95 | 11.82 ms | 12.88 ms | descriptive |
| Static image CPU | 0.000% | 0.000% | one logical core |
| Paused music CPU | 0.391% | 0.976% | one logical core |
| Playing with spectrum | 24.413% | 17.964% | one logical core |

Startup values above are medians of **rejected** observations. The alternating harness completed 25 pairs per mode, 150 launches total, no launch failures or hardware timeouts. Zero pairs qualified. The 25% admission cap and 60 s extra wait were unchanged. Prelaunch CPU ranged from 35.68% to 100%, median 73.57%. Estimated background CPU through pixel match ranged from 57.19% to 97.10%, median 80.98%. Use the per-launch JSON lines for stage timings and rejection reasons. The last controlled medians remain 346, 352 and 578 ms.

Four alternating runs per build each made twelve cached transitions at 400 ms intervals. Background CPU ranged from 70.16% to 90.30%. Total time includes upload and draw. The candidate exceeded target by 0.64 ms. This loaded comparison cannot attribute a regression to the changes or rule one out.

Each CPU sample used an eight-second process-time interval after settling. Background utilization was 71–95%. Paused music used more CPU in this observation. Repeat on a quiet host before attributing the difference. Static working set was about 103 MiB. Candidate spectrum working set moved from 104.47 to 108.38 MiB. These short intervals cannot establish long-term memory behavior. A separate pause, resume and FLAC-to-MP3 switch produced no logged ring underrun increments. This does not measure real-time deadlines or prove continuous output.

Video regression controls passed for frame order, loops and Main 10 color. Sustained 60 fps acceptance, isolated proxy promotion latency, maximum-image memory stress and physical audio latency were not tested in this wave. Wave 06 retains the strict steady-drop target below 0.1%, the 20 ms clock aim and the original startup and navigation gates.

## Wave 04 performance · NOT TESTED

The owner requested a report before the queued desktop measurements. No candidate samples, rejections, admissions, load-time figures, startup comparisons, idle or navigation results are available. No equivalence or regression conclusion follows. The Wave 03 preserved baseline measured 10.51 ms versus 10.64 ms for that wave under load. None of its startup pairs qualified. Previous controlled startup medians were 346, 352 and 578 ms. Keep image, software video and hardware video targets at 250, 350 and 500 ms, cached navigation at 10 ms, steady drops below 0.1% and the clock aim at 20 ms. Wave 06 retains controlled acceptance.

## Video export resources

Koma starts CLI discovery only on demand. One worker runs probes or an export with bounded pipe readers. It retains up to 8 KiB of diagnostic tail, 512 KiB per capability listing and 2 MiB per media probe. IDR inspection admits packets up to 8 MiB. SubRip processing limits input and generated text to 4 MiB each, with up to 50,000 input cues of 64 KiB each. Embedded subtitle extraction can read the entire source and has a 120-second limit.

Advanced streams frames through FFmpeg with one filter thread and requested limits of two video codec threads and one audio encoder thread. Native libraries, drivers and muxers allocate additional memory. Complex RGB expressions can be slow. The UI samples the latest progress every 100 ms while a job is active and stops the timer on completion. Progress can reach 99% before probing and publication finish.

For [Wave 05](WAVE-05.md) report elapsed time, output duration, throughput, cancellation latency and interaction under load. Separate Koma and child memory. Concurrent playback can contend for CPU, GPU and disk. These checks do not replace controlled startup, navigation or playback acceptance.

## Wave 07

See [package verification](WAVE-07.md). Keep startup at 250/350/500 ms, navigation at 10 ms, steady-state losses below 0.1% and the 20 ms clock aim. Short runs and loaded-host comparisons cannot replace admitted measurements. Update policies use a one-shot timer and a bounded helper outside startup. No acceptance target was relaxed.

## Wave 08 · Windows RC2

The two quiet-host checks consumed 60.23 seconds. Across 12 five-second windows the aggregate CPU range was 28.98–99.19%. No 60-second run was launched. All three diagnostic startup pairs were rejected. At 800×600 on the 144 Hz GTX 1660 SUPER desktop, Wave 07 and RC2 respectively recorded 437 and 788 ms for the image, 1068 and 529 ms for software video, 934 and 1078 ms for D3D11VA. These are isolated first-media render observations under contention. They cannot establish a change or an accepted median.

For 24 cached navigation totals per build in alternating order, the Wave 07 median, nearest-rank p95 and maximum were 12.305, 21.69 and 21.70 ms. RC2 recorded 9.965, 11.65 and 11.76 ms. Estimated background CPU exceeded 75% in all four processes. Treat the results as diagnostic. No threshold is waived. All six controlled targets remain open. See [Wave 08](WAVE-08.md).
