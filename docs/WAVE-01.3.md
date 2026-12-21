# Wave 01.3 verification record

## Starting point and recovery

The live `dev` branch at `8589fc09f2ee9a7d5dc4600fabcd1939644707f8` was 69 commits ahead of its tracking branch, with no staged or unstaged tracked changes. The root `ROADMAP.md` and `archive.zip` were untracked and remain outside integration. The archive identifies `4660c5c`. Do not use it as the Wave 01.2 baseline.

`git diff --check 4660c5c..8589fc0` returned 0. The 32 paths in the [Wave 01.2 record](WAVE-01.2.md) were already integrated (+4,741 / −1,777). No recovery commit was needed. The 31 existing hashes in chronological order are

```text
229849c dc2a176 9bee117 8bbb3d9 9dbc685 f0c57c0 ec235ff 9eba39f
7988ea0 9a12ef8 d1a2e06 9276453 f994964 2ec1e16 dc2dea2 9fce97b
7d19364 9327767 05003c1 0033389 6b58e52 015b59d 9157081 53e0973
7288276 b5f26a9 930f275 b9c45a4 94adf05 53934cb 8589fc0
```

The preserved Windows release matched the recorded SHA-256 `A044F2F9AFF95D92C892BD46F51E44617950745B0D5E6EE865482B8236337060`. Both sides of the comparison use the name `media-player.exe` in separate directories. Local evidence below is relative to `target/wave013` unless indicated. No binaries, raw logs or media belong in the repository.

## Assignment record

Eight specialist agents handled 20 assignments over three available worker slots. The lead retained the integration index, production scheduler, native cache, benchmark orchestration and acceptance decision. Each row describes the assignment outcome. Runtime coverage is specified separately.

| ID | Owner | Investigation and result |
| --- | --- | --- |
| 01 | integrity | Reviewed historical diff, status and archive. Added durable atomic staging and ownership rules to AGENTS.md. |
| 02 | method | Replayed 120 prior logs. Added alternating pairs, rejection records, host/process accounting and tests to bench_startup.py. |
| 03 | profile | Fixed the check/insert race in prof.rs and retained concurrent markers. Lead added setup, upload and successful draw markers. |
| 04 | integrity | Examined PE imports with dumpbin. No isolated DLL timing or case for a custom loader. |
| 05 | integrity | Located a synchronous Windows OpenGL probe inside Slint component construction. |
| 06 | profile | Separated GL setup and libplacebo construction from shader LUT work. |
| 07 | integrity | Reviewed CLI image worker, precision and proxy path. All 40 prior image decodes finished before the component. |
| 08 | media13 | Median prior software probe 5 ms, first decode by 14.5 ms. Retained probe depth. |
| 09 | media13 | Prior hardware device and codec open median 317.5 ms, then 70.5 ms to decode and 1 ms to transfer. Added native call markers. |
| 10 | pacing | Replayed dropped frames. Lead corrected due selection and startup clock release. |
| 11 | media13 | Timed the existing decoder-only test, checked exact frame counts and added opt-in queue tracing. |
| 12 | profile | Inspected VideoPass::display. Previously uploaded planes survive duplicate draws. Kept stride and UNORM rules. |
| 13 | profile | Confirmed default dither cache support with native headers and a CPU probe. Lead integrated bounded preparation. |
| 14 | pacing | Correlated callback clock increments with missed frames. Preserved audio generation, speed and callback semantics. |
| 15 | pacing | Identified stacked UI timers. Lead changed only due video redraw requests on Windows. |
| 16 | media13 | Reproduced short transfer loss at EOF. Added replay and exact payload/PTS regression. |
| 17 | safety13 | Strengthened staged ownership, batch cancellation and edit guards. Exercised disposable cross-volume OS behavior. |
| 18 | integrity | Identified WSLg and installed isolated Rust under a disposable prefix. Checked both native header versions. |
| 19 | review13 | Reviewed the integrated diff and flagged mixed-backend acceptance, interval timing and remaining publication races. |
| 20 | docs13 | Reconciled build, testing, performance, color, design, architecture and roadmap references. |

## Investigation and decisions

### Startup

Windows 11 Pro build 26300, Ryzen 5 2600 (12 logical CPUs), GTX 1660 SUPER, Windows driver 32.0.16.1088, 144 Hz, project on a WD10EZEX SATA HDD. Rust 1.100.1 x86_64-pc-windows-msvc, staged FFmpeg 8.1.4, libplacebo 7.387.0, libass 0.17.5, libclang 18.1.1. No dependency upgrade. There are no independent application feature combinations to sweep.

`dumpbin /headers` shows no delay import directory. `dumpbin /dependents` includes avcodec-62, avformat-62, avutil-60, swresample-6, swscale-9, libplacebo-387, libass-9, OpenGL32, DirectWrite and the MSVC runtime. Transitive imports include shaderc, SPIRV-Cross, Vulkan, libdovi, FreeType, HarfBuzz and Fontconfig. libclang is a build dependency. Lazy FFmpeg runtime initialization still protects image-only use, even though Windows maps imported libraries before main.

In Slint 1.18.1, GlutinFemtoVGRenderer::new_suspended invokes opengl_2_available, creating a temporary WGL context to check driver support. The constructor interval includes other work and cannot be attributed entirely to this probe. The real surface and GL setup follow. Across the previous 20-launch series, constructor medians were 351 / 351 / 343.5 ms for PNG / software / hardware. The fastest PNG constructor took 288 ms. Avoid overlapping this step with D3D11 creation because three prior processes stalled. No new driver cache, UI replacement or GL synchronization was introduced.

Previous first-render logs recorded 41.86 / 42.29 ms median generating a shader LUT for software / hardware. The candidate uses libplacebo's CPU-only dummy backend on one video CLI worker to prepare the default blue-noise LUT. A single bounded channel carries at most 64 KiB of serialized in-process data. The renderer never waits. A missing entry or mismatched preset takes the ordinary libplacebo path. Only the worker touches its native shader resources. The real cache outlives the GPU. This preserves the user's render preset and moves CPU work into the window initialization interval. No files or reusable driver binaries are loaded.

### Playback

`target/wave012/final/timing/60.log` had 594 underlay calls, 352 distinct PTS and 75 cumulative drops. After the first second, 57 of 60 drops followed duplicate draws. At 1,130 ms a 1,117 ms frame repeated. At 1,150 ms both 1,133 and 1,150 ms were due. The old newest-due loop discarded the earlier frame. Its lateness branch ran only when even the head was in the future. The callback clock advances in buffer-sized increments. Forty-five of those 60 drops followed 20 ms jumps. The UI also polled every 8 ms before Slint's Windows frame throttle added another timer (6 ms at 144 Hz).

The scheduler now keeps the oldest due frame inside the existing 20 ms budget, skips genuinely late frames only with a due replacement and refreshes the video-only clock at draw. Due Windows redraws go directly through the Winit window with Slint fallback. The normal renderer and swap path remain. Paused and static media retain event-driven redraw. An immediately due first frame holds audio through AfterRendering, including first shader generation. Positive initial timestamps and missing frames retain a way to start the clock. The previous release logged 170 ms already elapsed at the first 60 fps draw and 88 drops in the short reproduction (`baseline/60.log`).

Frame generation and regressing PTS checks remain in place. `koma_decode=trace` records queue publication after transfer and backpressure. `koma_frame=trace` reports serial, PTS, clock, queue depths, cumulative drops, late replacements and CPU-side upload and render times. The monotonic timestamp at underlay completion excludes subsequent UI composition, swap and scanout. Baseline intervals use log UTC. No observed clock difference measures physical speaker latency.

### Data safety and hardware recovery

- Exchanging a staged pathname could publish a different file or remove it on cleanup. Check the created identity, record length and modification time after closing, and recheck before publication. Review added another check after permission copying and a synchronized trash metadata snapshot. These are best-effort checks in a trusted directory. No cross-process compare-and-swap is guaranteed between the last check and rename.
- Cancelling during an encode previously allowed publication. The batch worker checks after encoding and on each name attempt. A cancelled item counts as neither success nor failure. A completed rename is final.
- During a slow rename or trash operation, a subsequent rotation or correction could be erased by the worker completion handler. The editor now shares the existing file-operation flag. The regression checks retained crop state, dirty revision, frozen edits and resumed editing.
- A device failing in the last one to nine transfers could reach EOF before the normal ten-error threshold. The decoder now uses the bounded recovery GOP at drain and skips the delivered prefix. The simulation verifies eight good frames followed by four failed transfers, exactly 12 ordered payloads and one EOF. This complements the existing ten-error test. Neither simulates a permanently blocked driver, nor proves physical device-loss recovery.
- Disposable H: to C: MoveFileExW with flags zero returned ERROR_NOT_SAME_DEVICE (17), original intact and destination absent. The probe exited 0. It covers the API behavior only. Real power loss, disk exhaustion, hostile directory races and native trash UI integration remain open.

## Measurement protocol

Follow [PERFORMANCE.md](PERFORMANCE.md). The prior 98% CPU statistic came from 143 host samples across all logical processors including the player. There was no simultaneous attribution to compiler, GPU, disk or antivirus. In this wave the baseline ran without team builds. A separate process snapshot observed other rustc, csc and WebView processes. They were left running. No causal claim about prior measurements follows.

Both builds use the staged prefix and default quality. The 800×600 fresh-process tests leave filesystem and driver caches intact. Slint AfterRendering is the engineering endpoint. Process-to-pixels is sampled independently. Actual presentation and isolated loader cost are unavailable.

FFmpeg 6.1.1 / libx264 veryfast, CRF 20, GOP 120, three B-frames maximum, scene cuts disabled, yuv420p testsrc2 and stereo 48 kHz silent AAC. The 66 s inputs are 720p60 and 1080p60 at 5,179,966 and 10,721,330 container bits/s. The 10 s 480×270 controls at 24, 25, 30, 50, 60 and variable 60/20 fps have 545,865 / 555,367 / 607,686 / 848,273 / 900,614 / 697,508 bits/s. The generated JSON records the muxed rates. Logging is info plus koma_frame trace for playback. The interval is [2,62) media seconds for primary clips and [2,8) for controls. The denominator counts changed PTS draws plus drops. Repeated draws and startup drops are separate. Check source count and actual backend independently.


## Windows release measurements

Production revision `721557802e0dfaaec85e593fe96b08a2be9f7f79`, SHA-256 `2AE0420D99872EF266D961CEADBD1502F9A9AC3E59C4C6B3451D65ABE1A07603`. Benchmarks ran after this team's compilation finished. No global installation or background process changes. All values in triples are median / nearest-rank p95 / maximum.

### Alternating startup

`ab1` contains 126 fresh launches with warm repeat access, no cache control, 40 ms visible-window polling and 25 ms pixel polling, RUST_LOG=info. No failed launches, decoder timeouts or unexpected formats. Each pair required both sides to meet 25% CPU before launch and 25% estimated background during launch. Dropped pairs remain in samples.jsonl. First observations for recovered → candidate were PNG 341 → 348 ms, software 381 → 353 ms, hardware 603 → 567 ms.

| Input | Admitted pairs / attempted | Recovered ms | Candidate ms | Target median | Candidate minimum |
| --- | ---: | --- | --- | ---: | ---: |
| 1280×720 PNG | 20 / 22 | 328.5 / 341 / 343 | 328 / 348 / 386 | 250 missed | 319 |
| Main 10 software | 20 / 20 | 365.5 / 381 / 381 | 338 / 344 / 353 | 350 met | 328 |
| Main 10 D3D11VA | 20 / 21 | 582 / 601 / 603 | 558 / 593 / 597 | 500 missed | 539 |

Across **all** successful launches, PNG was 328.5 / 341 / 343 → 328 / 378 / 386, software unchanged from the admitted distribution, hardware 582 / 603 / 699 → 559 / 593 / 597. Each build had one contaminated PNG. The baseline had one contaminated hardware launch. An otherwise admitted baseline PNG process took 1,262 ms to spawn. Keep that outlier when considering whole-process latency.

| Admitted input | Process → client pixels ms, recovered → candidate | Median CPU recovered → candidate, host / background / app |
| --- | --- | --- |
| PNG | 415.59 / 587.05 / 1712.18 → 414.90 / 494.11 / 561.03 | 27.83 / 15.59 / 152.11 → 28.55 / 16.98 / 135.86 |
| Software | 454.14 / 458.90 / 496.48 → 415.82 / 454.48 / 454.57 | 25.14 / 16.06 / 117.72 → 25.89 / 14.94 / 133.15 |
| D3D11VA | 661.58 / 701.07 / 727.17 → 657.09 / 669.64 / 700.51 | 25.48 / 15.63 / 118.13 → 26.96 / 16.48 / 123.52 |

CPU values are percentages. Host and estimated background cover all processors. The app uses a single logical core as denominator. NVIDIA device utilization sampled once per second was 13 / 15 / 16% (235 samples). No per-process GPU dispatch timing, simultaneous disk attribution, antivirus cost or cache flush. Cross-process UTC suggests about 42 ms median from spawn request to main including loader and logging effects. Process creation returned in roughly 4 ms median. Neither is isolated DLL time.

Median milestones below are milliseconds from main on admitted candidate runs. Workers overlap. Adjacent columns are not operation durations.

| Input | Decode | Slint component | Event loop | GL setup entry | Upload complete | Underlay submitted | First UI AfterRendering | First media AfterRendering |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| PNG | 25 | 222 | 223 | 289.5 | 299.5 | 308 | 328 | 328 |
| Software | 9 | 223 | 226.5 | 292 | 301.5 | 309.5 | 338 | 338 |
| D3D11VA | 483.5 | 221 | 432 | 512.5 | 521.5 | 528 | 557 | 558 |

The active hardware path called native device creation at 225 ms and returned at 427 ms, duration 201.5 / 209 / 250 ms, first P010 transfer by 485 ms. Slint and device setup dominate the two misses. Accelerating small image decode alone cannot recover the missing 78 ms. All admitted dither workers finished on the overlapping path (median 33.5 / 34 ms) and attached the LUT before rendering. All 41 baseline video launches reported synchronous generation (median 31.11 / 31.32 ms), zero candidate launches did. No work was postponed until a later interaction. The benefit in main-to-draw time is larger than the hardware client-pixel change. The historical 569.5 / 650.5 / 991 ms figures have different load conditions and are unsuitable as the counterfactual here.

### Playback

`before60` recovered software, 720p and 1080p respectively, lost 547/3,599 and 541/3,600 (15.20 and 15.03%) with 23 and 28 startup drops. Background CPU was 88.11 and 81.54%. These are diagnostic results. The old counter cannot separate reasons. Decode-only used the prebuilt debug test harness calling production native FFmpeg with 13 reported codec threads. All four runs drained 3,960 frames, with 3,960 hardware frames per hardware run. Rates were 2,129.63 and 906.72 fps software, 662.38 and 351.16 fps hardware. This excludes upload, hardware download, A/V scheduling and display. It establishes decoder headroom for these clips only.

`playback-*` records one candidate run per path and fixture. All long clips used 60 media seconds over 59.99–60.00 wall seconds, with zero startup drops. The lone steady drop was a late replacement at PTS 33,533 ms and clock 33,560 ms. No steady stale generations, other unexplained drops or simultaneous empty frame queues observed after draw. A count of 3,599 can reflect the boundary sample. The renderer reported no sustained starvation.

| Input | Changed / repeat / drops | Drop % | Absolute clock ms | Changed-frame interval ms | CPU submission µs, upload then whole render | Host / background CPU % |
| --- | --- | ---: | --- | --- | --- | --- |
| SW 720p60 | 3599 / 12 / 1 | 0.0278 | 3 / 7 / 17 | 16.73 / 25.50 / 36.14 | 266 / 454 / 2376, 999 / 1541 / 6103 | 17.25 / 14.66 |
| HW 720p60 | 3600 / 7 / 0 | 0 | 3 / 7 / 17 | 16.69 / 25.52 / 34.10 | 194 / 334 / 2421, 551 / 1133 / 10360 | 29.32 / 27.73 |
| SW 1080p60 | 3600 / 9 / 0 | 0 | 3 / 7 / 20 | 16.67 / 25.51 / 34.42 | 692 / 1057 / 3444, 1536 / 2422 / 6136 | 43.86 / 38.01 |
| HW 1080p60 | 3599 / 10 / 0 | 0 | 3 / 7 / 27 | 16.60 / 25.43 / 34.16 | 464 / 716 / 1402, 1129 / 1768 / 3531 | 30.00 / 27.68 |

Both decoders produced 144, 150, 180, 300, 360 and 240 changed PTS respectively in the six-second 24/25/30/50/60/VFR controls, with zero steady drops. SW 480×270 at 60 fps had one startup drop. Maximum clock error reached 35 ms in the hardware 24 fps control. All controls had p95 ≤8 ms. Software reported YUV420P, hardware D3D11VA NV12. Device GPU utilization over the series was 14 / 18 / 19% (381 samples). The <0.1% drop target was met on these traces. The 20 ms clock goal held at p95 with individual excursions. Interval variation, physical presentation, perceived microstutter and other refresh rates remain outside this proof.


The quieter sequential `repeat-baseline` and `repeat-candidate` software comparison isolates the scheduler problem better than the first busy run. Background load was 18.11 / 13.34% at 720p / 1080p for the recovered build and 13.14 / 12.98% for the first candidate. The recovered player lost 619 / 3,600 and 560 / 3,600 frames. The first candidate delivered all 3,600 in both tests. Independent review confirmed the earlier hardware count of 3,599 ended just before PTS 61,983 ms was drawn at clock 62,000 ms.

## Windows pacing candidate

Independent review found a strong three-frame rhythm despite the improvement in drop counts. A 10 ms output callback realigns with 60 fps every three frames. The correlation between successive changed-frame intervals and those three intervals later was 0.70–0.78. A second correction paces **requests only** by monotonic elapsed time and playback speed, bounded by submitted audio. It resets on pause, speed or generation changes and cannot advance past a stopped clock. It reserves the larger of the timer tick and observed master step within the late budget. Review identified a 2× edge with consecutive 20 ms submissions. Accounting for the observed step prevents deferring an already due frame in that case. The real master still governs selection, dropping, subtitles and telemetry. There are no new audio callback operations, extra timers or GL waits.

Source `cb016718e19005d927fe3af61dc39c6cb7d7f8e5`, release SHA-256 `979D2036CE4AF57010ADCD988EA1BF6909B2BBA12D430F4F792C9367A6F640EB`. This revision includes both pacing corrections. The later Linux portability and process teardown work is recorded separately.

### Pacing candidate startup

`ab2` repeated the same admission and measurement rules. All 130 launches succeeded, with zero timeouts. Five pairs failed the CPU criterion. Two baseline PNG, one baseline software, one candidate software and one candidate hardware launch were contaminated. All are retained. The first observations were 339 → 332, 367 → 335 and 593 → 561 ms.

| Input | Admitted / attempted pairs | Recovered median / p95 / max ms | Final median / p95 / max ms | All successful, recovered → final ms | Minimum final ms | Target |
| --- | ---: | --- | --- | --- | ---: | --- |
| PNG | 20 / 22 | 327 / 338 / 339 | **326 / 333 / 352** | 327.5 / 350 / 365 → 326 / 333 / 352 | 319 | Missed 250 by 76 ms |
| Software | 20 / 22 | 368 / 380 / 387 | **337 / 357 / 365** | 368 / 387 / 387 → 339.5 / 357 / 365 | 330 | Met 350 |
| D3D11VA | 20 / 21 | 591.5 / 608 / 621 | **557.5 / 572 / 574** | 591 / 608 / 621 → 558 / 574 / 596 | 546 | Missed 500 by 57.5 ms |

| Admitted input | Process → client pixels ms, recovered → final | Median host / background / app CPU %, recovered → final | Final process CPU ms |
| --- | --- | --- | --- |
| PNG | 414.78 / 559.09 / 1987.96 → 415.03 / 535.87 / 564.01 | 28.09 / 17.52 / 137.57 → 28.04 / 16.42 / 136.52 | 562.50 / 921.88 / 968.75 |
| Software | 455.66 / 459.41 / 489.01 → 415.65 / 457.18 / 460.29 | 25.47 / 15.43 / 116.34 → 26.24 / 15.93 / 131.38 | 554.69 / 609.38 / 609.38 |
| D3D11VA | 696.31 / 726.58 / 728.34 → 655.25 / 662.07 / 662.54 | 25.87 / 16.30 / 112.56 → 26.56 / 16.55 / 120.40 | 781.25 / 906.25 / 906.25 |

GPU utilization 13 / 15 / 16% (241 samples). Median final spawn return 4.10 / 4.01 / 3.92 ms, UTC pre-main estimates 42.32 / 41.69 / 41.86 ms. Baseline PNG had another anomalous 1,244 ms spawn. The measurements do not identify the cause. The video workload overlaps more CPU work. Total process CPU through sampled pixels did not consistently decline.

| Input | First decode | Slint component | Event loop | GL setup entry | Upload complete | Underlay submitted | First UI and media median ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| PNG | 24.5 | 221 | 222 | 289 | 298 | 306.5 | 326 |
| Software | 9 | 224.5 | 227.5 | 293 | 302.5 | 309.5 | 337 |
| D3D11VA | 482 | 219.5 | 431 | 513 | 521.5 | 528 | 557.5 |

The hardware device call ran from median 223.5 to 425.5 ms and transfer finished by 483.5 ms. Median dither preparation completed by 33 / 32 ms on software / hardware. All 40 admitted videos attached the prepared cache.

### Pacing candidate cadence

`paced-*` used the same fixtures, 800×600 client, quality and 144 Hz desktop. The four primary traces cover 59.99–60.00 s each. Cumulative late events account for **every** steady drop. There were no steady generation changes, other unexplained drops or simultaneous empty decoder and render queues after a draw. Both hardware traces drew the 61,983 ms frame exactly at the excluded 62,000 ms boundary.

| Input | Changed / repeat / drops | Drop % | Absolute clock ms | Changed-frame interval ms | CPU submission µs, upload then whole render | Host / background / app CPU % |
| --- | --- | ---: | --- | --- | --- | --- |
| SW 720p | 3599 / 7 / 1 | 0.0278 | 10 / 17 / 20 | 16.73 / 23.99 / 33.12 | 265 / 395 / 1042, 936 / 1392 / 3309 | 15.01 / 12.27 / 32.84 |
| HW 720p | 3599 / 5 / 0 | 0 | 10 / 17 / 27 | 16.71 / 23.59 / 29.49 | 228 / 376 / 868, 819 / 1289 / 5048 | 15.05 / 13.37 / 20.12 |
| SW 1080p | 3598 / 9 / 2 | 0.0556 | 10 / 17 / 40 | 16.53 / 24.01 / 33.45 | 403.5 / 705 / 5421, 730 / 1578 / 29898 | 17.66 / 14.08 / 42.89 |
| HW 1080p | 3598 / 8 / 1 | 0.0278 | 10 / 17 / 20 | 16.58 / 23.79 / 32.98 | 430 / 645 / 1496, 1051.5 / 1563 / 2514 | 14.18 / 12.11 / 24.93 |

Lag-three correlations fell to 0.071 / 0.138 / 0.126 / 0.092 in table order. Intervals below 10 ms dropped from 966 / 981 / 871 / 972 to 198 / 156 / 168 / 173. Intervals above 24 ms fell from 864 / 856 / 727 / 857 to 178 / 143 / 180 / 157. Individual 23–33 ms late replacements remain. SW 1080p also dropped one frame at startup. The p95 internal clock error increased from 7 to 17 ms. A 40 ms maximum remains visible. Device utilization was 14 / 18 / 19% (380 samples).

The 24/25/30/50 fps controls on both paths delivered 144/150/180/300 changes with no drops. Short hardware 60 fps dropped 1/360 (0.278%), software VFR dropped 1/240 (0.417%). Short software 60 fps had zero drops, with the last draw just outside the boundary. Hardware VFR delivered all 240. All control p95 clock errors were ≤17 ms. Keep these short exceptions separate from the four primary passes. Further real presentation measurement is needed before claiming absence of visible microstutter.


### Windows integration and resource results at `cb01671`

`final/desktop.ps1` ran the prebuilt release. All eight groups (color, editor, smoke, meter, extra, mixed, switch and steady) returned 0. Synthetic inputs and disposable directories were used throughout.

- The software YUV420P10LE and D3D11VA P010 application patches measured **1** maximum absolute RGB error. Both PNGs had SHA-256 `84B9E89460AF87C9685B7F74C53924931CD903126A77F0397D9103DFC3017C71`. Software and hardware produced matching pairs for PQ and HLG on the SDR target. Corrections changed the intended image. F12 saved four original-frame 256×192 PNGs with maximum error **3** through swscale. An unstaged standalone snapshot check failed with WinError 2. Entering the documented DLL environment fixed it. Physical HDR, ICC accuracy and chroma-edge coverage remain open.
- Empty and paused-video processes used 0.052% and 0.599% of **one logical core** over separate 60 s samples (previously 0.208% and 0.833%). Their working sets moved 83.45 → 83.39 and 171.09 → 170.17 MiB. No continued paused redraw was observed. Single samples are noisy. The earlier series measured 0% over 45 s on a static image and minimized window, 0.521% over 60 s on paused audio.
- Cached navigation from 12 events measured 9.03 / 9.82 / 9.82 ms. Photo and WAV startup stayed off FFmpeg. Editor navigation and close raised three dirty decisions. Two cancels preserved the session, then discard advanced to the second image with unchanged source bytes. Additional coverage included an odd transparent image, 4097×3001, forced 256 px tiles and portrait orientation. Use the Rust tests for failure injection. A complete interactive save, undo and trash matrix was not established.
- The process audio meter observed normalized peaks 0.002655 / 0 / 0.002655 across play / pause / resume. The video test sought from 1.292 to 6.292 s, paused and resumed. Fullscreen, 800×600 restore, 944×601 resize, rapid media changes, two libass overlays and clean shutdown were exercised. The 30 s tail reached 29.958 s with zero drops. Truncated playback exited.
- The managed 60-switch run (`managed_stress.ps1`, 61 opens, exit 0) took 67.58 s. Working set was 171.04 → 254.75 MiB, peak 271.79 MiB versus the prior 252.12 MiB. Handles went 1051 → 1041, threads 47 → 42, GPU dedicated bytes 48,746,496 → 54,714,368 and shared bytes 45,400,064 → 43,286,528. This short run cannot exclude gradual growth or distinguish all retained allocations from leaks.

## Linux ABI, hardware and shutdown

Ubuntu 24.04 under WSL2 with WSLg 1.0.79 provided a Linux application environment. It uses the Windows host GPU. Neither a native Linux installation nor native Linux drivers were available. Rust 1.100.1, Clang 18, FFmpeg 6.1.1, libplacebo 6.338.2 and libass 0.17.1 were used. Additional tools and libraries were unpacked into local prefixes without system installation.

- Initial check exited 101 when the isolated rustc was missing from PATH. The next check exited 101 on older libass mutable parameters. Writable NUL-terminated copies and checked lengths now work with both header sets. A new test rebuilds tracks in both modes and compares original cues and header.
- With WSL detected, the installed Slint 1.18.1 Winit backend explicitly selects X11. Five direct Wayland-only launches exited 1. Five XWayland launches exited 0, including image, WAV via ALSA/Pulse, software and attempted hardware video. Automatic VA-API discovery skipped the virtual DRM device, so these launches used software. WSLg reported OpenGL ES 3.1 Mesa 25.2.8 D3D12 NVIDIA GTX 1660 SUPER. The two ignored clipboard tests passed separately on a private headless Sway 1.9 compositor with wl-clipboard 2.2.1. No user clipboard access. Native Wayland application, file dialogs and drag and drop remain unverified.
- Explicit `KOMA_VAAPI_DEVICE=/dev/dri/renderD128` enabled Mesa D3D12 VA-API. A nonexistent node selected software. The first HEVC and H.264 runs saved PNGs then exited with SIGSEGV. Kernel diagnostics implicated FFmpeg workers during exit. The app now stops the player and joins workers after the event loop. An unused CLI opener, nested decoder registration and the outstanding device opener participate in shutdown. An unclaimed opener has its own five-second cancellation deadline. The subsequent five-second shutdown budget reports an error if native code remains blocked. It cannot safely force such a driver to return. File switching still uses asynchronous cancellation.
- The first corrected run (`linux-fixed.log`) exited 0 on all six cases including P010 and NV12 hardware transfers. The planar, P010 and invalid-device fallback PNG patches each measured maximum error 1. The first fixture runner dropped the device override and failed the hardware assertion (outer 1, test 101). After forwarding the override only to hardware invocations, a standalone session still received SIGSEGV (`linux-fixtures2.log`, outer exit 1). Two debugger runs triggered the 1.5 s device timeout and correctly failed the hardware assertion. These observations prevent attributing every failure to process exit alone.
- Standalone EGL probes on llvmpipe and D3D12 both exited 0. Legacy planar/P010 errors were 255/230, corrected 1/1, explicit swscale 3. NV12 errors were 1 and 0 respectively. X11 issued DRI3 warnings. These probes are independent of Koma.


### Exit fault isolation

GDB (`va-backtrace4.log`) showed `video-shutdown` already joining while `video-decode` faulted in native thread exit. In a separate loader trace (`va-regular.759` and `va-diag3.log`), the fault address was at offset 0x2eeb10 in the just-unloaded WSL libd3d12core. This supersedes the initial suspicion of a mid-frame fault. The test printed its summary after shutdown. Forcing both D3D12 libraries into the diagnostic process caused two stack overflows (134). No preload workaround was adopted.

The worker registry now holds a separate VA-API device reference through native join. The initial corrected run passed the Main 10 session. A different failure on the 640×360 H.264 seek clip aborted in the D3D12 bridge (`linux-fixtures6.log`, 1, signal 6). GDB showed a pure virtual call from an FFmpeg H.264 frame worker in libd3d12core. A standalone diagnostic initially lacked FFmpeg on PATH (127). With the staged program, Main 10 P010 completed all four runs. On H.264, alternating five / one / five / one decoder threads returned **0 / 0 / 139 / 0**. The null muxer also warned of non-monotonic DTS. This is a small diagnostic sample. Only the explicit Mesa D3D12 VA driver uses one codec thread. CPU fallback, native VA drivers and Windows retain automatic threading.

```sh
ffmpeg -v warning -nostdin -hwaccel vaapi -hwaccel_device "$KOMA_VAAPI_DEVICE" -hwaccel_output_format vaapi -threads:v 5 -i target/wave012/colorprobe/cases/video/seek.mkv -vf hwdownload,format=nv12 -an -f null -
```


### Linux retest at `b91ad28`

With the final code, two six-case XWayland app runs returned **12/12 exits 0** (`linux-releasecheck`, `linux-repeated`, both debug). The hardware cases transferred HEVC/P010 and H.264/NV12. Both invalid nodes used YUV420P10LE software. All six Main 10 patch checks, including invalid-node fallback, measured maximum error 1. The Linux media runner returned 0 twice, **18/18** each time. The direct 48-frame hardware tests confirmed one codec thread and 48 hardware frames in 2.468 and 2.053 s, or 19.45 and 23.39 fps including first decoder work. This short WSLg result cannot certify real-time playback. Actual native VA-API throughput and other Mesa drivers need separate checks.

`linux-check7`, `linux-test7`, `linux-debug7` returned 0. **267 passed, 0 failed, 9 ignored**. `linux-clipboard7` passed both ignored clipboard tests (0). The fixture suite exercises the seven remaining ignored tests on synthetic media. No Linux release benchmark or Linux Clippy result. For WSL on this workstation use the staged Linux Rust toolchain on PATH, local Cargo and target directories, `LIBCLANG_PATH=/usr/lib/llvm-18/lib`, `CARGO_BUILD_JOBS=2` and `RAYON_NUM_THREADS=2`. Set `$distro` and `$linuxTestExe` to the distribution and the test path printed by Cargo. The Linux environment must expose the staged Mesa VA driver via LIBVA_DRIVERS_PATH, the WSL libraries and the WSLg audio plugin. No change to global shell or driver configuration.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr\buildmgr.exe'
& $mgr run --agent codex wsl.exe -d $distro -- cargo check --locked --all-targets --offline -j 2
& $mgr run --agent codex wsl.exe -d $distro -- cargo test --locked --offline -j 2
& $mgr run --agent codex wsl.exe -d $distro -- cargo build --locked --offline -j 2
wsl.exe -d $distro -- env LIBVA_DRIVER_NAME=d3d12 KOMA_VAAPI_DEVICE=/dev/dri/renderD128 GALLIUM_DRIVER=d3d12 MESA_D3D12_DEFAULT_ADAPTER_NAME=NVIDIA python3 scripts/media_regression.py run target/wave012/colorprobe/cases $linuxTestExe --hardware
```

For the app use DISPLAY with WAYLAND_DISPLAY unset, the same driver variables, `KOMA_NO_CLIPBOARD=1`, `KOMA_WIN=800x600`, `KOMA_DUMP_FRAME=0` and a unique KOMA_DUMP PNG. Launch the Linux debug binary with the fixture. Add `KOMA_DECODER_SW=1` for the software control. Set `KOMA_DUMP_FRAME=29` for the seek clip. Use `KOMA_DUMP_UI_FRAME=24` with KOMA_DUMP_UI for the WAV. For clipboard tests use an isolated headless Sway socket, then run the test executable with `clipboard::tests:: --ignored --test-threads=1`. Reproduce the [standalone C probe](TESTING.md) with `EGL_PLATFORM=surfaceless` and then `EGL_PLATFORM=x11 GALLIUM_DRIVER=d3d12 MESA_D3D12_DEFAULT_ADAPTER_NAME=NVIDIA`, both with `LP_NUM_THREADS=1`.

## Independent review and integration

Independent review flagged mixed decoder runs, non-monotonic interval measurement, a file revalidation gap and a 2× playback-rate deadline case. The runner rejects mixed backends, uses monotonic trace timestamps where available and reports missing measurements. The publisher rechecks after copying permissions. The scheduler accounts for the observed master-clock increment. Shutdown review also found unadopted CLI handles, parallel fixture reaping and early destruction when thread creation fails. The outer application retains the CLI handle across setup failures. Serialized fixture guards drain the process registry. The replacement thread now exists before completed handles leave the registry. Final read-only review found no remaining priority blocker in these changes.

| Changed area | Reason |
| --- | --- |
| AGENTS.md | Local commit ownership, explicit staging and evidence rules |
| build.rs, src/render/context.rs, image_pass.rs, mod.rs, video_pass.rs | Native default LUT preparation, successful media markers, due frame selection and draw telemetry |
| src/main.rs, src/prof.rs | Monotonic startup markers, eligible redraw requests, guarded edit handling, CLI lifetime |
| src/files.rs, src/batch.rs, src/image_editor.rs | Publication, cancellation and pending operation safeguards with regressions |
| src/media/hwaccel.rs, video_dec.rs, snapshot.rs, subtitles.rs | Device lifetime, EOF recovery, transfer evidence, fixture cleanup, libass ABI |
| scripts/bench_startup.py, bench_playback.py, analyze_playback.py, playback_fixtures.py, media_regression.py and two Python test modules | Reproducible measurements, deterministic clips, backend validation and environment handling |
| BUILDING.md, docs/ARCHITECTURE.md, COLOR_PIPELINE.md, DESIGN.md, PERFORMANCE.md, ROADMAP.md, TESTING.md, WAVE-01.3.md | Reconcile procedures and decisions, retain historical evidence |

No change to the lockfile, selected quality, shared GL architecture or audio callback. No new system installation. No standalone ADR directory was present. The design rationale stays in DESIGN.md and ARCHITECTURE.md. Independent recalculation from the raw rows confirmed the 233 startup pairs and all 16 integrated playback summaries below.


## Final Windows verification

Production revision `b91ad28d355a3b93c21d52dc67232dd31dc89438`, release SHA-256 `2A0712A2FCD6693B68C628865DDFD4E1A34B23FB34F20754FF9D4E54870FF360`. Only documentation was outstanding. The final release build used the balanced launcher with queue 0.006 s, admission 0.772 s and runtime 762.32 s. The following commands were run at repository root in the Windows MSVC environment. Each Cargo command below and Python unittest discovery exited **0**. Windows Rust results were **266 passed, 0 failed, 9 ignored**. Harness results were **8 passed**. See `check5.log`, `clippy4.log`, `test5.log` and `release4.log`.

```powershell
. ./scripts/enter_msvc.ps1 target/wave011
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr\buildmgr.exe'
cargo fmt --all -- --check
& $mgr run --agent codex cargo check --locked --all-targets
& $mgr run --agent codex cargo clippy --locked --all-targets -- -D warnings
& $mgr run --agent codex cargo test --locked
& $mgr run --agent codex cargo build --locked --release
python -B -m unittest discover -s scripts -p 'test_*.py'
```

The staged verification environment used CPython 3.15. Substitute the current Rust test executable printed by Cargo. The following commands describe the calls made by the local drivers. The playback preflight was external to these commands. Keep input files fixed and select fresh output directories for any subsequent run. Generate independent fixture sets as shown in [testing](TESTING.md) and [performance](PERFORMANCE.md). The startup harness defaults to target/wave011. The release executable was copied unchanged for the comparison. The Windows desktop harness ran target/release/media-player.exe directly.

```powershell
$root = 'target/wave013'
$testExe = 'target/debug/build/media-player/97c8d02c1fcda51e/out/media_player-97c8d02c1fcda51e.exe'
python scripts/media_regression.py run target/wave012/colorprobe/cases $testExe --hardware
python -B -u scripts/bench_startup.py "$root/ab3" --baseline "$root/baseline-bin/media-player.exe" --exe "$root/shipped-bin/media-player.exe" --runs 20 --max-background-cpu 25 --extra-pairs 8 --admission-seconds 60
foreach ($clip in Get-ChildItem "$root/media/*.mkv" | Sort-Object Name) {
    foreach ($mode in 'sw','hw') {
        $dest = "$root/shippedrate-$($clip.BaseName)-$mode"
        python -B -u scripts/bench_playback.py $dest $clip.FullName --exe "$root/shipped-bin/media-player.exe" --mode $mode
        $seconds = if ($clip.Name -like '*480x270*') { 6 } else { 60 }
        foreach ($log in Get-ChildItem "$dest/*.log") {
            python -B -u scripts/analyze_playback.py --seconds $seconds $log.FullName
        }
    }
}
```

The ignored groups cover real audio formats, a detailed snapshot, short audio, seek generations, Main 10 session, monotonic decoder, reproduction pipeline and two interactive clipboard round trips. The Main 10 test requires all 48 transfers. Supplementary tests covered device and codec failure, unsupported format, delayed device return, cancellation, retained snapshot buffers, missing transfer replay at EOF and full queues. Hardware requests on other clips can still fall back. The transactional regressions exercised exchanged temporary names, failed writes, changed sources, collisions and conversion refusal, duplicate batch stems, interrupted publication, trash rollback and cancellation. The editor tests covered Compare, pending moves, saving proxies and successful replacement checkpoints.


### Release regression results

`fixtures4.log` records 18/18 invocations, exit 0. `shipped/desktop.ps1` repeated all eight groups with individual exits 0. These local UI drivers and raw evidence are outside Git. The [testing checklist](TESTING.md) covers the operations. On disposable PNGs, rotate, Next, Escape, Close, Cancel, Next and Discard produced the expected hold/decision sequence (three holds, two cancels and one discard). Source bytes remained unchanged. The cached navigation trace measured **8.93 / 10.44 / 10.44 ms** over 12 events, passing the median target. Audio peaks again measured 0.002655 / 0 / 0.002655. Video seek moved 1.333 → 6.333 s. There were three late replacements already at 310 ms in the busy startup interval before the seek, including a 143 ms render gap. The seek, pause, resize and fullscreen trace is separate from continuous playback.

Main 10 software and D3D11VA captures matched the earlier SHA-256 exactly, maximum error **1**. The two PQ captures matched one another, as did the two HLG captures on SDR. All four 256×192 F12 exports had maximum error **3** (`python -B scripts/check_main10.py --snapshot <four PNG paths>`, 0). Snapshot conversion still uses a different CPU pipeline.

Over 60 s each, the empty window consumed **0.052%** and paused video **0.573%** of one core. Working sets moved 83.26 → 83.20 and 169.40 → 168.36 MiB. Managed `python -B -u target/wave013/shipped/qa.py switches resources` exited 0 in 70.26 s. Across 60 switches the working set moved 167.14 → 248.04 MiB, peak **255.23 MiB**. Handles moved 1051 → 1031, threads 47 → 46. Dedicated GPU usage moved 48,734,208 → 56,201,216 bytes, shared 41,156,608 → 41,172,992 bytes. Further long-run sampling is needed.

### Contended startup series

`ab3` returned **1** for insufficient admitted pairs. All 168 launches succeeded without timeouts. All 84 pairs failed the 25% CPU rule. NVIDIA utilization was 24 / 27 / 28% (425 samples). A subsequent host snapshot showed four rustc processes, WebView, Python and service activity. No team build or stress task ran alongside the comparison. The following observations are retained as diagnostics.

| 28 launches per side | Recovered ms | Integrated ms | Integrated median CPU %, host / background / app |
| --- | --- | --- | --- |
| PNG | 447.5 / 663 / 1016 | 453.5 / 696 / 857 | 68.56 / 60.46 / 126.13 |
| Software | 526 / 670 / 1206 | 463 / 744 / 916 | 64.83 / 54.87 / 116.10 |
| D3D11VA | 791.5 / 1382 / 1561 | 703.5 / 1650 / 2043 | 59.86 / 49.53 / 117.07 |


### Integrated startup decision

A 15-second quiet preflight (three five-second host samples ≤22%) preceded `ab4`. Its command was the `ab3` command with a fresh output directory. It admitted 17 / 20 / 17 pairs and exited **1** because two groups were short. A supplemental series `ab5` used `--runs 6 --extra-pairs 16 --admission-seconds 240`, otherwise identical. It returned **1** with 3 / 3 / 4 additional pairs. Neither series by itself satisfied the requested counts. Pooling **all** accepted rows across `ab3`, `ab4` and `ab5` gives 20 / 23 / 21 complete pairs. No launch or hardware timeout, no decoder substitution, **466 successful process exits**. The aggregate uses the unchanged 25% per-launch rule on both sides, with alternating order within each series. It cannot remove residual variation between time windows. All 169 rejected pairs are retained. The pooled GPU samples include the pre-launch waits (23 / 27 / 35%, 1,269 observations).

| Input | Admitted / attempted pairs | Recovered ms | Integrated ms | Fastest integrated ms | Target and decision |
| --- | ---: | --- | --- | ---: | --- |
| PNG | 20 / 78 | 342.5 / 380 / 445 | **346 / 360 / 366** | 335 | Missed 250 by 96 |
| Software | 23 / 77 | 386 / 409 / 418 | **352 / 384 / 422** | 340 | Missed 350 by 2 |
| D3D11VA | 21 / 78 | 611 / 639 / 663 | **578 / 634 / 669** | 563 | Missed 500 by 78 |

All-launch distributions including rejected pairs were 376.5 / 663 / 1107 → 373.5 / 676 / 2768, 409 / 753 / 1206 → 386 / 727 / 916 and 670 / 1382 / 3232 → 624.5 / 1227 / 2716 ms. These tails are material to user experience. They are unsuitable for isolating the code change.

| Admitted input | Process → client pixels ms, recovered → integrated | Median CPU %, host / background / app, recovered → integrated | Integrated CPU ms |
| --- | --- | --- | --- |
| PNG | 454.98 / 565.72 / 586.06 → 454.79 / 614.73 / 615.28 | 28.56 / 15.96 / 141.60 → 28.03 / 16.22 / 143.00 | 632.81 / 1093.75 / 1187.50 |
| Software | 495.83 / 538.33 / 540.69 → 454.84 / 522.99 / 565.51 | 27.60 / 17.71 / 117.35 → 27.34 / 16.95 / 131.39 | 593.75 / 640.62 / 671.88 |
| D3D11VA | 705.97 / 764.13 / 766.43 → 664.52 / 743.73 / 783.38 | 26.83 / 16.90 / 122.03 → 27.18 / 16.27 / 123.97 | 859.38 / 953.12 / 968.75 |

| Integrated medians in ms | Spawn return | Pre-main estimate | First decode | Slint component | Event loop | GL setup entry | Upload | Underlay | First UI / media AfterRendering |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| PNG | 4.09 | 45.16 | 26 | 236.5 | 237.5 | 307.5 | 316.5 | 325.5 | 346 / 346 |
| Software | 4.49 | 46.28 | 10 | 234 | 237 | 308 | 317 | 324 | 352 / 352 |
| D3D11VA | 4.52 | 45.49 | 501 | 227 | 450 | 533 | 542 | 549 | 578 / 578 |

The pre-main estimate includes launch overhead. Subsequent columns start at main. All 44 admitted candidate video launches attached the prepared LUT. Dither preparation completed by median 36 / 35 ms. The hardware device call spanned median milestones 231 → 446 ms. Transfer finished by 502 ms. Even the GL setup entry medians for PNG and hardware exceed their targets. Measured minima are observations, not architectural lower bounds. The software improvement was repeatable against the matched baseline, but the earlier 337 ms pass did not persist across host conditions. The PNG difference is small relative to spread. No measurable PNG gain is claimed.


### Integrated playback

All 16 prebuilt launch and analysis pairs (`shippedrate-*`) and their driver exited 0. The driver sampled host CPU in two-second windows for up to 60 s per clip, starting on the first sample ≤23% or marking the run diagnostic by its recorded load. A quiet start cannot guarantee quiet playback. **All four primary runs exceeded 25% background during measurement**. Report these as contended. GPU utilization including preflights was 28 / 36 / 40% over 1,269 samples. CPU samples cover 64 s starting at window discovery (9 s for controls). Steady drop counts use the inner 60 s media-clock window (6 s for controls). The primary media-clock windows spanned 60.00–60.02 s of monotonic time. The 1080p hardware window includes a 1,983 ms frame selected at 2,000 ms, hence one extra boundary observation.

| Input | Startup drops | Changed / repeat / drops | Steady drop % | Absolute clock ms | Changed interval ms | CPU submission µs, upload then whole render | Host / background / app CPU % |
| --- | ---: | --- | ---: | --- | --- | --- | --- |
| SW 720p | 1 | 3595 / 10 / 5 | 0.1389 | 10 / 17 / 27 | 16.72 / 19.37 / 32.41 | 191 / 374 / 1638, 537 / 1291 / 8740 | 41.25 / 38.36 / 34.77 |
| HW 720p | 1 | 3596 / 10 / 4 | 0.1111 | 10 / 17 / 23 | 16.62 / 18.20 / 31.87 | 360 / 515 / 1340, 1306 / 2639 / 16258 | 68.84 / 66.03 / 33.64 |
| SW 1080p | 1 | 3599 / 1061 / 1 | 0.0278 | 7 / 13 / 20 | 16.52 / 27.34 / 34.68 | 428 / 611 / 2279, 746 / 1167 / 20235 | 44.07 / 39.61 / 53.56 |
| HW 1080p | 2 | 3600 / 6 / 1 | 0.0278 | 10 / 13 / 23 | 16.61 / 18.00 / 28.92 | 460 / 611 / 1522, 808.5 / 1121 / 2365 | 55.89 / 54.05 / 22.07 |

All 11 steady drops were late replacements. No unexplained loss, generation discontinuity or simultaneous empty queues was recorded in these traces. Lag-three correlations were 0.047 / 0.051 / −0.054 / 0.089. The large duplicate count on software 1080p requires follow-up. Duplicate underlay calls are not extra frame uploads or proof of display duplication. Physical swap timing was unavailable.

Both paths delivered 144, 150, 180 and 300 changed PTS over the 24, 25, 30 and 50 fps controls. VFR had 240 changes on each path. The short 60 fps control delivered 360 in software and 359 on D3D11VA with one late replacement (0.2778%). No other steady control drops. Startup drops for 24 / 25 / 30 / 50 / 60 / VFR were 0 / 0 / 0 / 1 / 2 / 2 in software and 0 / 0 / 0 / 1 / 2 / 3 on hardware. Clock p95 stayed ≤17 ms in the control series.


#### Repeated primary measurements

The `calmrate-*` series began after three five-second CPU samples below 22%. Load returned before the launches. All four 60 s traces and analyses exited 0 but remained contended. GPU utilization including preflights was 35 / 39 / 40% over 499 observations. All 64 steady drops were late replacements. The high-load software 720p trace logged render stalls of 292, 362 and 228 ms in the startup window. Its first media AfterRendering took 1,176 ms. No simultaneous empty queue was observed after a steady draw.

| Input | Startup drops | Changed / repeat / drops | Steady drop % | Absolute clock ms | Changed interval ms | CPU submission µs, upload then whole render | Host / background / app CPU % |
| --- | ---: | --- | ---: | --- | --- | --- | --- |
| SW 720p | 71 | 3553 / 0 / 47 | 1.3056 | 9 / 16 / 35 | 16.75 / 23.90 / 73.33 | 235 / 424 / 6703, 774 / 1455 / 28950 | 94.33 / 91.50 / 34.03 |
| HW 720p | 1 | 3593 / 8 / 7 | 0.1944 | 9 / 15 / 23 | 16.63 / 23.75 / 51.55 | 226 / 384 / 3559, 676 / 1231 / 10773 | 76.17 / 74.39 / 21.36 |
| SW 1080p | 1 | 3595 / 5 / 5 | 0.1389 | 10 / 17 / 30 | 16.63 / 18.72 / 39.11 | 510 / 736 / 4086, 989.5 / 1561 / 22944 | 60.44 / 55.83 / 55.30 |
| HW 1080p | 1 | 3595 / 6 / 5 | 0.1389 | 9 / 15 / 39 | 16.66 / 23.81 / 42.78 | 499 / 789 / 4144, 933 / 1807 / 22158 | 61.35 / 59.41 / 23.29 |

These diagnostics show sensitivity to contention. No comparison across different host loads isolates the effect of worker shutdown on steady playback. The unmeasured quantity of greatest interest remains the interval between physical displays of distinct frames.


The last preflight (`stable-playback.txt`) required six consecutive five-second host samples ≤22% before starting. Over 120 samples it measured 17.23% minimum, 53.89% median and 98.67% maximum. The guard exited 2 with no qualifying window. No third integrated playback series was launched.

## Acceptance and outstanding work

**Wave 01 verification pending.** Wave 01.2 is committed. Build checks, fixture suites, color and scoped editing safeguards passed on the systems identified above. The integrated startup medians missed all three unchanged targets. The previous quieter pacing result is positive evidence for the scheduler correction. The integrated binary still needs four complete quiet playback traces below 0.1%, together with clock and presentation review. No target was revised. No Wave 02 work started.

- **P0 / acceptance blockers.** Resolve image, software and hardware startup misses or obtain an explicit target decision. Reproduce the high-rate checks during sustained low background load on the integrated revision. Retain all late frames and examine the long submission stalls. The present measurements cannot establish absence of visible microstutter.
- **P1 / reliability follow-up.** Verify physical device loss, late native opens that outlive cancellation and recovery beyond a retained GOP. Repeat device switching and shutdown on native Linux and Windows. Measure device audio latency and presentation, investigate extra underlay calls, retest short controls, native Wayland, real trash integration, power interruptions, disk-full and remaining interactive edit transitions. Current checks do not prove safety against an adversarial concurrent file replacement. Physical HDR, ICC and chroma alignment are unverified.
- **P2 / additional evidence.** Longer memory and GPU-residency traces, refresh-rate variations, loader phase attribution and cold-cache measurements. Keep historical [roadmap issues](ROADMAP.md) open wherever the relevant acceptance test is missing.

The next development effort should stay within Wave 01. Measure Windows context creation with the same renderer and input settings. Test the cost of the temporary WGL probe with upstream-compatible support checks. Preserve the existing D3D11 startup ordering. Collect actual present timing and verify compositor activity before changing the scheduler again.

## Local commits

The final documentation commit containing this record can be identified with `git log -1 --oneline -- docs/WAVE-01.3.md`. The preceding Wave 01.3 changes in integration order are

```text
6ac14af docs(workflow): require focused local commits and explicit integration ownership
a4fcbad test(startup): compare alternating release pairs with CPU admission and retained failures
005820d test(video): reproduce sustained playback and distinguish late frames from redraws
58a7db7 fix(video): replay missing hardware transfers during EOF drain
d947498 fix(files): verify staged file ownership before publication and cleanup
a7339bf fix(batch): honor cancellation before publishing encoded output
b564412 fix(prof): record concurrent startup phases atomically and distinguish media submission
88acb96 fix(editor): guard mutations while rename or trash is in flight
5c483bb fix(video): pace due frames against the media clock and gate audio through first draw
cb66be6 test(media): trace codec readiness and measure decoded frames through EOF
af72683 test(playback): reject mixed decoders and measure monotonic draw intervals
ee90f8f fix(files): revalidate staged replacements and trash metadata at commit
7215578 perf(startup): prepare the default video dither LUT alongside Slint startup
d56ef86 test(playback): quantify three-frame cadence and interval extremes
cb01671 fix(video): smooth redraw deadlines within submitted audio and preserve late drops
717ef77 fix(subtitles): support mutable libass parsing APIs without altering stored cues
f4931f8 fix(video): reap CLI and decoder workers before process teardown
0063684 fix(video): retain VA device references until native thread cleanup finishes
7056f68 fix(linux): serialize VA-API codec submission on the Mesa D3D12 bridge
b91ad28 fix(linux): support explicit VA-API nodes when discovery skips virtual devices
fa4d53a docs(architecture): record playback deadlines and native worker lifetimes
```
