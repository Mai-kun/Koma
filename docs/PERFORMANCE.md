# Performance measurements

## Wave 01.2 Windows comparison

The [paired series and loaded repeat](WAVE-01.2.md) used 20 launches per mode per run. Main to media medians rose from 466 to 569.5 ms for PNG, 554.5 to 650.5 ms for software and 785 to 991 ms for D3D11VA. All three p95 values fell. The repeat ran at 98% median total CPU utilization and was slower. These data do not establish an overall startup improvement. Cached navigation met the median goal at 9.48 ms. At 24 fps the steady absolute clock delta p95 was 18 ms on both decoders. At 60 fps the software trace recorded 75 drops in about seven seconds.

Track startup against 250 ms for PNG, 350 ms for software video and 500 ms for hardware video. Report both main to first media AfterRendering and launch to matching client pixels. Track cached navigation median ≤10 ms and steady playback absolute PTS–clock difference ≤20 ms. Separate startup stalls from steady playback and report dropped frames. See the [verification record](WAVE-01.2.md) for results.

Use the [staged MSVC environment](../BUILDING.md) and an unobstructed accelerated desktop. From the repository root, run the prebuilt release directly. The default fixture directory is `target/wave011`. To regenerate inputs use a fresh directory, create `fixture.mkv` with [the Main 10 generator](TESTING.md#repeatable-artifacts), then generate the PNG in its `images` subdirectory with `ffmpeg -n -f lavfi -i testsrc2=size=1280x720 -frames:v 1 -threads 1 images/test0.png` from that directory.

```powershell
. ./scripts/enter_msvc.ps1 target/msvc
python scripts/bench_startup.py target/wave012/new-run --fixtures target/wave011 --runs 20
```

Use a new output directory per series. The [harness](../scripts/bench_startup.py) cycles photo → software → D3D11VA, each in a new 800×600 process. It leaves caches intact, polls for a visible client every 40 ms and samples three pixels every 25 ms until a match. These times include polling delay and exclude physical scan-out. Keep the executable identity, driver, fixtures, desktop load and native prefix with each series. Check per-launch logs and `samples.jsonl` for failures before comparing the medians and nearest-rank p95 values in `summary.json`. The current harness requires the Wave 01.2 device-start marker after Slint component construction. A missing backend or incomplete run needs separate reporting. The historical ten-launch series below used different sampling conditions.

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
