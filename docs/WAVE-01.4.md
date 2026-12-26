# Wave 01.4 Windows graphics startup, playback and acceptance

## Wave 01.4 decision

Koma's final Windows release is `5d5dfe6`. Sixteen specialists investigated the graphics path, reproduced a keyboard seek defect and checked the evidence. The fix uses the live playback clock when controls hide. The new benchmark tools preserve cross-thread events, rejected samples and CPU histories. The graphics experiment moved the cost of the temporary WGL probe to the next driver call. It did not justify changing the production backend or the D3D11 startup order.

| Decision | Result | Basis |
| --- | --- | --- |
| Implementation correctness | **PASS** | All mandatory Windows build and test commands passed. Windows 266, Linux under WSL2 267, Python 15, Windows fixtures 18 on the final pass. Desktop seek, file guards and the 10-bit color path passed. No unresolved critical defect was confirmed. |
| Performance acceptance | **FAIL** | Cached navigation measured 12.54 ms against ≤10 ms. Final startup and sustained playback qualification are **blocked** by admission. The last fully admitted startup medians were 346 / 352 / 578 ms against ≤250 / 350 / 500 ms. |
| Functional development | **Ready with explicitly documented performance debt** | Recommend allowing functional work by user decision while retaining the numerical targets. Wave 01 remains open and Wave 02 remains closed until that decision. |

The final alternating series admitted only 1 / 2 / 0 of 28 pairs per mode. Under load, software and D3D11VA lost 6 / 0 frames at 720p60 and 3 / 2 at 1080p60, each out of 3,600. The first exceeds the strict 0.1% boundary. Absolute internal clock differences reached 13–17 ms at p95 and 30 ms at maximum. No final playback run qualified. High background activity limits attribution. Frame traces cannot establish physical display latency.

**Decision requested.** Authorize Wave 02 with recorded performance debt, or keep the gate closed pending a quiet-host retest. Neither a new stabilization wave nor functional work has started. The highest priority for performance evidence is a repeat on an unobstructed desktop with the preserved binaries, fixtures and full admission budget. If stalls recur under admission, compare trace sinks and correlate application events with Windows scheduling and presentation. Pursue an upstream graphics change only after a release experiment shows a net benefit.

## Scope and comparison

On 26 December 2026 the live `dev` branch started at `ab92115374d00c72797a817e205512cd3483616f`, 91 commits ahead of its tracking branch. All 22 prior wave commits were present. Untracked `ROADMAP.md`, `archive.zip` and `koma-ab92115.zip` were preserved. The last ZIP opened successfully with the starting commit in its comment. Only documentation followed production revision `b91ad28d355a3b93c21d52dc67232dd31dc89438` before this wave.

Unless specified otherwise, distribution triples give median / nearest-rank p95 / maximum. Host and background CPU percentages cover the full machine. Application percentages use one logical core.

The initial investigations used the preserved production code. A desktop regression during verification then led to a focused keyboard seek fix. Renderer settings, dependency pins, audio callback, GL ownership and frame scheduling stayed unchanged. Both the preserved `target/wave013/shipped-bin/media-player.exe` and the initial locked release in `target/release` have SHA-256 `2A0712A2FCD6693B68C628865DDFD4E1A34B23FB34F20754FF9D4E54870FF360`. The initial alternating run compares the same code in separate locations. Differences measure repeatability and conditions. No production speedup is claimed.

Windows 11 Pro 10.0.26300, Ryzen 5 2600 (12 logical processors), GTX 1660 SUPER, 32.0.16.1088, 1920×1080 at 144 Hz. Rust 1.100.1 MSVC x64, Cargo 1.100.1, CPython 3.15.2. Project-local `target/wave011` prefix with FFmpeg 8.1.4, libplacebo 7.387.0, libass 0.17.5, libclang 18.1.1. Release uses thin LTO, opt-level 3, one codegen unit. Default quality, 800×600, no system changes, cache purge or reboot. New processes share OS and driver caches. CPU and sampled NVIDIA utilization capture load without identifying other programs, per-process GPU work, storage stalls or antivirus costs.

## Windows critical path

1. Process creation and static imports precede Rust timing. PE inspection found 34 direct import names (including API sets), no delay imports and seven direct staged dependencies. The latter are avcodec-62, avformat-62, avutil-60, swresample-6, swscale-9, libplacebo-387 and libass-9. A static traversal matched 30 staged libraries including shaderc, SPIRV-Cross, FreeType, HarfBuzz and Fontconfig. Mapping these images is distinct from calling FFmpeg. No per-DLL duration was isolated. Changing DLL resolution would add risk without evidence it helps the gate.
2. At `main`, image or software decode overlaps Slint construction. Video also prepares the existing dither LUT. Slint 1.18.1 constructs the backend and window adapter. On Windows, its suspended FemtoVG renderer checks shader support with a 1×1 WGL window. Generated setup includes property bindings, embedded SVGs and tree initialization. The generated component has no eager custom font registration. Settings are in memory. Application callbacks follow construction.
3. On the hardware path, the probe must finish before the D3D11 worker starts. FFmpeg selects the default adapter. Session adoption or fallback precedes event-loop activation. First decode and transfer can overlap real window setup. The unsupported alternative of simultaneous driver initialization previously stalled three processes.
4. Winit creates the hidden application HWND with DPI and input setup. Glutin prefers WGL, with EGL fallback. WGL uses another temporary window to load extensions before final pixel format, context, surface and binding. FemtoVG initializes its OpenGL renderer, shader variants and canvas. Slint's initial show request stores attributes until activation. No duplicate Koma application window creation was identified.
5. Koma receives `RenderingSetup`, resolves GL, creates libplacebo resources and draws the underlay in `BeforeRendering`. FemtoVG flushes the UI. The first successful media `AfterRendering` ends the engineering metric. Slint can swap a hidden frame, show the window and request another draw. On Windows a hidden drawing may be discarded. A redraw request, event dispatch, CPU submission, swap return, desktop composition and scanout are separate events.

### Where time goes in admitted release launches

Recalculated per-launch spans from the original **pre-fix executable** in [Wave 01.3](WAVE-01.3.md#integrated-startup-decision), ab3–5. Values are median ms from paired monotonic microsecond timestamps. Rows overlap. The original process, pixel and startup measurements retain their original definitions.

| Span | PNG (20) | Software (23) | D3D11VA (21) |
| --- | ---: | ---: | ---: |
| Spawn request to Popen return | 4.09 | 4.49 | 4.52 |
| Estimated request to main | 45.16 | 46.28 | 45.49 |
| MainWindow constructor including backend | 236.58 | 233.36 | 226.21 |
| Component ready to loop, including CLI adoption | 0.67 | 3.18 | 220.81 |
| Event loop to RenderingSetup | 69.64 | 68.95 | 82.44 |
| Media ready before RenderingSetup | 281.23 | 298.02 | 31.81 |
| Setup to first BeforeRendering | 6.44 | 6.43 | 6.34 |
| First BeforeRendering to media submission | 11.68 | 10.10 | 8.97 |
| Submission through UI AfterRendering | 19.95 | 28.27 | 29.20 |
| Media callback to first RedrawRequested dispatch | 31.96 | 35.80 | 33.85 |

Pre-main estimates include process scheduling, loader, CRT and UTC logging error. Client pixel timing includes these costs and 40 ms visible-window / 25 ms color polling. Main to media excludes them. Winit's Windows pre-present notification is empty. WPR lists GPU and DesktopComposition providers. PresentMon, xperf, GPUView and WPA were unavailable on PATH. No process-correlated compositor trace or instrumented display was available. A separately validated ETW trace could help attribute presents. Physical timing requires independent display evidence.

All 64 releases had a frame ready before setup. Even the earliest PNG and hardware setup entries were 297.42 and 519.75 ms from main. From setup, glow took 1.79–1.91 ms and libplacebo OpenGL creation including eager symbol resolution took 3.37–3.69 ms across mode medians. Renderer creation plus any cache attachment was below 0.12 ms. Neutral video already skips the color effects pass. Image resources can be needed for the background and glass. There is no measured case for deferring UI elements, decoding, textures, fonts or effects into the first interaction. No first-use work was shifted.

For hardware, the stream probe took 2.81 ms and dispatch including the hardware configuration lookup took 0.29 ms. The native device call alone took **211.49 / 225.35 / 227.02 ms** (median / nearest-rank p95 / max). Return through codec setup and rendezvous took 1.70 ms, session adoption another 0.74 ms. First decode followed loop entry by 49.47 ms and first download took 1.05 ms. The minimum transfer lead over setup was 28.08 ms. Separate costs for adapter enumeration, internal capabilities, D3D allocations and driver load cannot be inferred. Retain the single bounded worker and 1.5 s device budget. A global cache would change ownership and shutdown without addressing the first open.

### Probe experiment and decision

Two diagnostics outside acceptance ran after builds. The first used the real Koma application in the **unoptimized dev profile**, with Cargo path overrides of isolated copies of the locked Slint Winit and glutin-winit crates. It logged cumulative microseconds within each operation group, the display API and swap calls. Ten alternating PNG pairs used one diagnostic binary with the normal check enabled or omitted. No hardware video ran with the check omitted. The second sampled the **stock release** in ten new PNG processes using external enumeration of each child's window classes at nominal 5 ms intervals. Neither altered the production executable, registry sources or normal comparison polling.

All 20 diagnostic launches reported WGL. In every release sample both `SlintOpenGLProbe` and `WglDummy Window` appeared. The approximate probe lifetime inferred from first and last observations spanned 524–544 ms across the median inner and outer estimates, versus a 602 ms median constructor under this heavy load. Sampling and scheduling add uncertainty. This identifies the large region without assigning that number to a quiet release. Window enumeration alone cannot time individual driver functions.

| Diagnostic span, median ms | Normal | Omit Slint probe |
| --- | ---: | ---: |
| Constructor | 537.53 | 178.62 |
| Slint probe | 367.94 | skipped |
| Winit application window creation | 27.22 | 32.29 |
| Glutin display bootstrap including dummy WGL | 28.08 | 432.64 |
| Config enumeration and selection | 42.46 | 43.19 |
| Real context creation | 1.60 | 1.38 |
| Window finalization and surface | 0.42 | 0.45 |
| Bind and configure swap interval | 2.71 | 2.52 |
| FemtoVG context attachment | 32.12 | 19.14 |
| First / second swap call | 0.075 / 0.393 | 1.349 / 0.631 |
| Main to first media | 1157.5 | 1207 |
| Background CPU % | 84.48 | 86.66 |

Within the normal probe, choosing the pixel format took 312.70 ms, setting it 0.56 ms, creating the temporary context 0.98 ms, binding it 49.08 ms, checking the shader entry and restoring 0.64 ms and deleting 0.79 ms. These spans include any first-use driver work and preemption. The first observed choice took 556.59 ms, versus the 312.70 ms median across all fresh processes. No cold boot was tested. One interleaved diagnostic line in pair 1 split the real context measurement around a worker log. The raw next line records 1,565 µs. The corrected trace retains that value.

Skipping the probe moved substantial cost into glutin. The median paired change was −81.5 ms, with a range of −1,241 to +363 ms, while the separate medians moved in the opposite direction. Dev image decode itself often finished after setup. These contended results cannot establish a release benefit. The locked backend has no supported equivalent bypass and the probe screens unsupported drivers. **Reject bypass**. Preserve the GLES contract, initialization order, transparent root, shared context, GL guards and event-driven redraw. An upstream change that shares validated capability discovery with glutin could be evaluated independently. These measurements establish no platform lower bound.

## First-interaction defect and final revision

The initial D3D11VA desktop check exposed a separate correctness issue. In a subtitle and capture run the first underlay took 2,460 ms. Space followed by Right moved from the last 1.360 s clock to a first new PTS of 5.042 s. The absolute seek and generation changed, but the requested relative jump was short. In a dedicated software reproduction on the preserved release, Right from 4.510 s drew 7.292 s and Left returned to 2.292 s. The focused test failed as expected.

The shortcut used `position-sec`, which only refreshes during visible HUD playback. That stale value can also survive pause. Commit `5d5dfe68816c6fd7e166df2523b397f43ceb9a3a` now reads the player clock on demand on Left and Right, including Shift variants, and snapshots it on manual pause. It retains the existing absolute handler, duration clamping, generation invalidation, subtitle reset and paused redraw. No timer, polling while hidden, GL work or CPAL operation was added. This is a correctness fix. It makes no claim to accelerate startup.

The locked production release SHA-256 is `B1C021E19217104E1A0C723A52C56CD429149DD179D01EA9F5E7B56C4FF4F0AF`. Both post-fix checks returned 0. Paused Right took 4.530 s to 9.500 s and Left took 9.500 s to 4.500 s. Playing Right took 4.510 s to 9.500 s and Left took 10.430 s to 5.417 s. These results use the last clock before each command and first new PTS on the 24 fps fixture. The checker requires ordered generations and a stationary or advancing clock as appropriate. It allows time for the HUD to hide but does not directly inspect visibility. Shift variants and audio-only key seeking share the code and lack their own direct key traces.

## Additional controlled inputs on the two earlier releases

Four 720p software diagnostics kept the same H.264 file, output configuration and instrumentation. The file case sends traces directly to a log. The pipe case has an external reader continuously draining stdout and stderr into memory, saved after exit. All cases returned 0 and the analyzer classified every steady drop as late. None count toward the final gate.

| Run order | Background % | Startup drops | Steady drops / denominator | Clock ms |
| --- | ---: | ---: | ---: | ---: |
| b91ad28 file | 57.31 | 18 | 0 / 3600 | 10 / 17 / 27 |
| cb01671 file | 67.35 | 25 | 32 / 3600 | 10 / 17 / 53 |
| cb01671 pipe | 77.16 | 4 | 5 / 3602 | 10 / 17 / 50 |
| b91ad28 pipe | 72.75 | 1 | 3 / 3600 | 10 / 17 / 27 |

Two PTS values below 2 s (1.967 and 1.983 s) were drawn at clock 2 s in the candidate pipe trace. Fourteen drops in the candidate file run followed short pre-trace draws and long end-of-render warnings. The pipe runs lacked this pattern, but the integrated file run had zero steady drops. Both destinations had timing excursions, CPU loads differed, and there is only one observation per combination. This evidence warrants checking trace overhead before making new pacing changes. It neither isolates disk blocking nor implicates the later worker changes.

## Pre-fix alternating release startup

The harness now retains all per-thread microsecond marks, fixture hashes and explicit CPU and pair rejection fields. The threshold, comparison logic, quality, worker order, dwell and polling intervals are unchanged. `target/wave011/images/test0.png` is the original 1280×720 PNG. `fixture.mkv` is the original 256×192 Main 10 sample. Both copies used the same staged prefix, `RUST_LOG=info` and fresh processes. Baseline went first on even rounds and second on odd rounds.

All 168 launches succeeded. The 56 software video runs reported YUV420P10LE and 56 hardware runs reported D3D11VA → P010 with the expected ordering. Zero timeouts, failures, substitutions or unexpected FFmpeg activity on PNG. Each launch matched client colors. All 168 exceeded 25% background through matching pixels and 165 also exceeded 25% in the preceding 500 ms. **0 of 28 pairs admitted in each group**. The series exhausted the 60 s extra wait budget and exited 1 for insufficient pairs. NVIDIA utilization was 16 / 25 / 28% (441 samples). The old admitted pairs below remain the best matched evidence for these exact production bytes. No pre-fix pair qualified in this series.

| Input | Target ms | Prior admitted Wave 01.3 ms | All new preserved ms | All new release ms | New release to pixels ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| PNG | ≤250 | 346 / 360 / 366 | 491.5 / 811 / 1245 | 500 / 905 / 1124 | 677.93 / 1202.75 / 1416.43 |
| Software | ≤350 | 352 / 384 / 422 | 576.5 / 1489 / 3279 | 632 / 1861 / 1958 | 794.71 / 1990.70 / 2209.50 |
| D3D11VA | ≤500 | 578 / 634 / 669 | 836 / 1174 / 2447 | 851.5 / 1443 / 2097 | 1002.75 / 1755.16 / 2229.80 |

Triples are median / nearest-rank p95 / max. First preserved → release observations were 370 → 376, 3279 → 1221 and 766 → 765 ms. Median release background was 73.47 / 87.46 / 69.06%. Spawn return took 6.74 / 6.39 / 6.63 ms, estimated pre-main 69.37 / 74.43 / 75.78 ms. The first preserved PNG spawn alone took 2,346 ms. The first preserved software run spent 2,180 ms between stream open and probe completion and decoded its first frame at 3,260 ms, after the first UI draw. Under load more than one stage can dominate. The current hardware device call took 272.31 / 362.04 / 365.03 ms. These diagnostic observations cannot measure a code delta.

## Final alternating comparison

The final comparison used the preserved b91ad28 release and the 5d5dfe6 release. All 168 launches succeeded. Client size and RGB matched, the image path logged no FFmpeg use, software produced YUV420P10LE and D3D11VA transferred P010. No fallback or timeout. Of 168 launches, 125 exceeded both limits, 16 exceeded only pre-launch and 10 only background. Eleven individually acceptable launches lost their partner. **81 of 84 pairs were rejected**. With fewer than 20 admitted pairs in each mode, the benchmark returned 1. Its standard 500 ms pre-launch sample was retained, without additional waiting. NVIDIA utilization was 19 / 27 / 34% over 344 samples.

| Mode | Pairs admitted | Prior admitted median and target | Final admitted observations, preserved → final ms | First pair ms |
| --- | ---: | ---: | --- | --- |
| PNG | 1/28 | 346 > 250 | 353 → 360 | 493 → 780 |
| Software | 2/28 | 352 > 350 | 364 → 357, 397 → 379 | 1001 → 1615 |
| D3D11VA | 0/28 | 578 > 500 | None | 1293 → 1028 |

The tiny admitted samples have median / p95 / max 353 / 353 / 353 → 360 / 360 / 360 ms and 380.5 / 397 / 397 → 368 / 379 / 379 ms. No target is cleared. Earlier complete results refer to the unmodified production baseline. Do not pool across builds or use these few observations to infer a regression or gain.

| All launches, median / p95 / max | Preserved ms | Final ms | Final launch to pixels ms | Final median background % |
| --- | ---: | ---: | ---: | ---: |
| PNG | 412.5 / 827 / 1127 | 420 / 832 / 911 | 607.59 / 1139.74 / 1227.71 | 39.76 |
| Software | 429.5 / 612 / 1001 | 434 / 883 / 1615 | 560.30 / 1052.20 / 1809.64 | 37.64 |
| D3D11VA | 744.5 / 1202 / 1293 | 725 / 1028 / 1031 | 829.18 / 1162.50 / 1171.68 | 37.16 |

Across all final launches, median component-ready times were 288 / 289 / 282.5 ms, estimated pre-main 55.38 / 53.46 / 54.10 ms and spawn return 5.10 / 5.13 / 5.16 ms. Native hardware device creation took 255.13 / 357.65 / 375.63 ms, while first transfer took 1.26 / 1.86 / 2.39 ms. All-launch tails describe user-visible risk under load. They do not determine the controlled gate.

## Pre-fix integrated 60 fps playback

**Quiet verification blocked.** The b91ad28 release ran the four cases using the original H.264 YUV420P, 48 kHz stereo silent AAC fixtures (two resolutions × two paths). Inputs are 66 s, CRF 20, veryfast, GOP 120, up to three B-frames and 5,179,966 / 10,721,330 bit/s. Window 800×600, default quality, `RUST_LOG=info,koma_frame=trace`, 48 kHz eight-channel output. Software reported YUV420P. D3D11VA downloaded NV12. Checks reject mixed decoders. All four launch and analysis commands returned 0. The matrix returned **2** for incomplete admission.

The 1,200 s shared admission budget used 1,197.54 s. Of 239 five-second host samples the minimum was 25.27%, median 80.44%, p95 98.72%, maximum 100%. None met 22%, let alone six consecutively. Estimated background also exceeded 25% in all four playback intervals. No quiet retry or threshold change. Sampled NVIDIA utilization across waits and runs was 21 / 27 / 36% (1,450 samples). Activity is device-wide.

Values below include every draw in [2,62) media seconds. The drop denominator is changed PTS plus drops. Repeated draws remain separate. Each run dropped one frame before the steady interval. Clock differences use absolute PTS minus internal playback clock at changed draws. Triples are median / nearest-rank p95 / max. CPU percentages cover the 64 s starting at window discovery. The application column uses one logical core.

| Mode | Changed / repeat / drops | Drop % | Clock ms | Changed interval ms | Wall s | CPU host / background / app % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 720 software | 3591 / 10 / 9 | 0.2500 | 10 / 17 / 23 | 16.68 / 24.10 / 129.67 | 59.997 | 80.24 / 77.34 / 34.84 |
| 720 hardware | 3599 / 12 / 1 | 0.0278 | 10 / 17 / 20 | 16.65 / 20.71 / 34.35 | 59.997 | 98.31 / 95.98 / 27.93 |
| 1080 software | 3581 / 8 / 19 | 0.5278 | 10 / 17 / 33 | 16.61 / 19.20 / 222.36 | 60.014 | 51.32 / 47.54 / 45.36 |
| 1080 hardware | 3580 / 61 / 20 | 0.5556 | 10 / 17 / 43 | 16.59 / 19.30 / 116.72 | 60.003 | 57.45 / 55.19 / 27.07 |

| Mode | CPU upload µs | CPU render to trace µs | Intervals <10 / >24 ms | Lag-three correlation |
| --- | ---: | ---: | ---: | ---: |
| 720 software | 247 / 384 / 884 | 771 / 1197 / 2346 | 210 / 183 | 0.068 |
| 720 hardware | 242 / 295 / 723 | 717 / 854 / 1318 | 173 / 150 | 0.074 |
| 1080 software | 471 / 648 / 2488 | 868 / 1244 / 10344 | 158 / 141 | 0.026 |
| 1080 hardware | 502 / 854 / 12392 | 942 / 2290 / 33424 | 145 / 132 | 0.072 |

All 49 steady drops were late replacements. An independent replay matched all 3,600 expected PTS per case from 2.000 to 61.983 s once each as a draw or named replacement. Serial stayed zero. Only changed draws uploaded. Minimum combined queue depths were 11 / 17 / 6 / 12. Absolute differences exceeded 20 ms on 1 / 0 / 5 / 3 changed draws. All 64 four-second CPU windows exceeded the background limit. The traces show no generation discontinuity or simultaneous empty decoder and render queues after a steady draw. The trace samples the clock after selection, so late completion can increase the observed difference. All clock p95 values met the 20 ms clock aim, with individual excursions up to 43 ms. Three diagnostic runs exceeded the strict <0.1% drop target. The most heavily loaded run lost only one frame. Mean background CPU alone cannot explain this pattern.

### Timing discrepancy and comparison

In `src/render/video_pass.rs` the trace samples `render_us` before emitting the trace line. The later `render_ms` warning includes trace writing, optional capture and periodic diagnostics. No capture was requested. In software 720p the PTS 50.517 s draw recorded 738 µs, then a 128 ms warning. Seven frames were replaced at clock 50.660 s. In software 1080p a draw measuring 880 µs reached 221 ms on the second timer. Across the four traces, 29 of 49 drops immediately followed a >25 ms warning for a draw reporting <5 ms at the earlier timestamp. This localizes several stalls to a region including synchronous logging and possible descheduling. It cannot establish the cause or exclude other stalls. A benchmark observer can perturb the path it measures.

The historical pacing candidate was `cb016718e19005d927fe3af61dc39c6cb7d7f8e5`, SHA-256 `979D2036CE4AF57010ADCD988EA1BF6909B2BBA12D430F4F792C9367A6F640EB`. Under 12.11–14.08% background it lost 1 / 0 / 2 / 1 frames at p95 17 ms in table order. Two prior integrated series lost 5 / 4 / 1 / 1 and 47 / 7 / 5 / 5 under 38.36–66.03% and 55.83–91.50% background. One software 1080p trace had 1,061 repeated draws with queued data and no new upload. That count did not recur here. The five intervening production commits cover subtitle ABI, CLI/worker shutdown and VA-API behavior. The steady Windows scheduler, logging, native prefix, fixture selection and quality were unchanged. These observations do not isolate a production regression.

## Final sustained playback

All four cases used the **5d5dfe6 release**, the original fixtures and the same 60 s media-clock window, accounting, quality, size and tracing as above. The initial matrix consumed the shared preflight allowance before the interaction defect was found. The final matrix made no additional quiet-host waits and therefore had no qualifying preflight. Independently, all four measured background averages exceeded 25%. The launcher and analysis for each case exited 0, with the expected software YUV420P or D3D11VA → NV12. The matrix exited 2. NVIDIA utilization was 19 / 36 / 40% over 262 samples.

| Path | Startup drops | Changed / repeat / drops | Steady drop % | Absolute clock ms | Changed interval ms | Wall s | CPU host / background / app % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 720 software | 2 | 3594 / 55 / 6 | 0.1667 | 10 / 13 / 23 | 16.76 / 24.25 / 125.70 | 60.027 | 36.01 / 33.82 / 26.22 |
| 720 hardware | 3 | 3600 / 8 / 0 | 0.0000 | 10 / 17 / 23 | 16.74 / 18.18 / 26.83 | 59.997 | 29.04 / 27.01 / 24.32 |
| 1080 software | 0 | 3597 / 10 / 3 | 0.0833 | 10 / 15 / 22 | 16.64 / 23.75 / 46.16 | 60.011 | 41.18 / 37.19 / 47.92 |
| 1080 hardware | 1 | 3598 / 7 / 2 | 0.0556 | 10 / 17 / 30 | 16.64 / 24.14 / 39.78 | 59.997 | 29.83 / 28.11 / 20.58 |

| Path | CPU upload µs | CPU render to trace µs | Intervals <10 / >24 ms | Lag-three correlation |
| --- | ---: | ---: | ---: | ---: |
| 720 software | 174 / 272 / 1106 | 504 / 849 / 2736 | 239 / 198 | 0.110 |
| 720 hardware | 266 / 460 / 1184 | 961 / 1595 / 8198 | 128 / 95 | 0.126 |
| 1080 software | 426 / 719 / 4206 | 782 / 1437 / 4852 | 210 / 168 | 0.057 |
| 1080 hardware | 393 / 628 / 4667 | 688 / 1260 / 26218 | 230 / 193 | 0.060 |

Every steady drop was a late replacement. No unexplained loss or simultaneous empty queues were seen after a steady draw. All six 720p software drops occurred together at clock 4.020 s after the 3.883 s PTS draw recorded 555 µs to trace and 124 ms to the later warning. The prior queues held 11 and 7 frames. One 1080p hardware loss followed a 26.22 ms pre-trace draw. Retain all of these events. The 720p software path missed <0.1% in this diagnostic. The other three fell below it. The clock aim held at p95 in every run and was exceeded by individual frames on every path. No inference about physical presentation or audible sync follows.

## Windows application results

Both desktop sequences completed all five groups. The final D3D11VA keyboard check advanced from a 1.320 s clock to PTS 6.292 s. Fullscreen, restore, resize, subtitle and UI capture, three mixed and seven rapid media changes completed. A disposable rotated photo triggered three unsaved-edit holds. Two cancellations retained the edit and discard allowed navigation. Source bytes were preserved. Photos, image navigation and WAV playback showed no FFmpeg use.

Software YUV420P10LE and D3D11VA P010 application captures matched byte for byte on both builds (PNG SHA-256 `84b9e89460af87c9685b7f74c53924931cd903126a77f0397d9103dfc3017c71`). Maximum patch error was one RGB code. The deliberately corrected render differed. Four final 256×192 F12 snapshots, two per decoder, had maximum error three. These are actual application checks on the Main 10 fixture.

| Observation | Wave 01.3 | Initial run | Final run |
| --- | ---: | ---: | ---: |
| Cached navigation median ms | 8.93 | 8.945 | **12.54** |
| Empty CPU % of one logical core | 0.052 | 0.052 | 0.000 |
| Paused CPU % of one logical core | 0.573 | 0.859 | 0.677 |

Each new navigation sample covered 12 cache hits. Initial p95 and maximum were both 9.53 ms, final 95.81 ms. Four more alternating pairs at 400 ms spacing between navigation commands yielded per-run medians of 12.250 / 11.075 / 11.295 / 11.015 ms on the preserved release and 12.065 / 12.785 / 9.840 / 9.445 ms on the final release. Pooling all 48 extra hits per build, median / p95 / max were 11.385 / 39.28 / 77.40 ms and 10.330 / 70.25 / 102.19 ms respectively. Background ranged from 38.98% to 86.40% across these eight processes. Both pooled medians exceeded 10 ms. This confirms a miss under load without establishing a regression caused by the patch.

Idle readings use 60 s processor-time deltas. Zero means no measurable delta in that sample. Empty and paused peak working sets were 83.01 and 159.33 MiB initially, 72.33 and 164.70 MiB finally. Final working sets changed from 72.30 to 72.28 MiB and 164.70 to 163.65 MiB. The prior 60-switch peak of 255.23 MiB remains historical. This focused check cannot exclude slow leaks.

## Independent review and integration

Reviewers checked the timing definitions, ownership, changes after the pacing candidate, seek behavior and build inputs. The independent audit matched 168 final startup launches, fixture hashes and settings. Playback replay accounted for all 14,400 expected steady identities exactly once as a changed draw or a named late replacement in generation zero. In final table order, minimum combined queued and pending frames were 11 / 17 / 16 / 17. Clock error exceeded 20 ms on 2 / 1 / 2 / 4 changed draws. One more software 720p loss at clock 63.967 s was outside the steady window. Review found no unresolved critical implementation issue. The original smoke check could observe a generation change without an accurate jump. The new focused check verifies the displacement.

Local commits before this report were `7802a9d` for startup evidence, `c8d5445` for bounded playback measurement, `90d0a2e` for the permanent handoff rule and `5d5dfe6` for the keyboard fix and regression checks.

## Assignment record

Sixteen distinct Codex specialists worked in batches with three worker slots. The lead retained integration, build and desktop scheduling, experiments, reports, packaging and decisions. No subagent committed. Outcomes describe the work completed, including coverage limits.

| ID | Owner | Result |
| --- | --- | --- |
| 01 | a01 | Verified branch, archive and both production hashes. Preserved all three unrelated files. |
| 02 | a02 | Traced timing origins and callback ordering. Lead retained threaded marks and rejection reasons. |
| 03 | a03 | Inspected generated Slint code, resource and settings paths. No evidence for deferring UI. |
| 04 | a04 | Traced deferred activation and hidden drawing. No redundant primary HWND found. |
| 05 | a05 | Identified both temporary contexts and display API probe points. Lead measured them in Koma. |
| 06 | a06 | Measured setup, upload and UI submission spans. Reviewed FemtoVG resources and GL lifetime. |
| 07 | a07 | Recalculated native device, codec readiness and transfer costs. Retained safe ordering. |
| 08 | a08 | Reviewed PE imports and UTC loader estimates. No DLL isolation or loading changes. |
| 09 | a09 | Checked the dependency graph and frame-ready margins. No release optimization justified. |
| 10 | a10 | Prepared the bounded matrix driver. Lead integrated tests, interval CPU samples and launch control. |
| 11 | a11 | Replayed 12 historical primary logs and reviewed the five intervening production commits. |
| 12 | a12 | Reviewed redraw, swap, compositor tooling and limits of physical timing evidence. |
| 13 | a13 | Verified native worker, recovery and Linux invariants against code and fault tests. |
| 14 | a14 | Prepared isolated app checks and verified fixture coverage. Lead executed the desktop runs. |
| 15 | a15 | Independently compared production trees, reviewed measurement logic and checked final evidence. |
| 16 | a16 | Updated permanent workflow, architecture and test guidance. Lead integrated the wave record and external artifacts. |

## Regression scope

The locked Windows suite exercised staged file identity, collision handling, failed writes, cancellation, changed input, pending edit guards, clock and audio ring behavior, seek invalidation, late device return, EOF replay, ten transfer failures, retained buffers, full queues and nested worker shutdown. The 18 prebuilt invocations covered seven ignored fixture tests including real audio, snapshots, offset and ordinary seeks, 360/720 frame tails and 48-frame Main 10 cases. The hardware decoder counted all 48 hardware frames and produced P010. Software produced planar YUV420P10LE. The two real clipboard tests would replace clipboard contents and were excluded.

A blocked native call can outlive cooperative cancellation and the shutdown budget. VA references remain leased through worker exit. Explicit VA device selection and Mesa D3D12-specific serialization are unchanged. Fault injection cannot establish physical device loss or recovery beyond the retained GOP. The shared shortcut path changed. Prior WSLg and clipboard evidence remains historical. This wave did not test a native Linux desktop, native Wayland application, physical HDR, ICC accuracy, chroma edges, acoustic output latency, power loss or a hostile concurrent file replacement.

## Reproduction and verification commands

The following Windows commands ran from the repository root. Dot-source the prefix in each new shell. Initial Windows locked checks, formatting and Python unit runs returned 0. The optional diagnostic build used local path overrides only for its own invocation. Local diagnostic and QA drivers live in the evidence directory outside Git. Their exact invocations, logs and sanitized excerpts accompany the handoff.

```powershell
. ./scripts/enter_msvc.ps1 target/wave011
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr/buildmgr.exe'
cargo fmt --all -- --check
& $mgr run --agent codex cargo check --locked --all-targets
& $mgr run --agent codex cargo test --locked
& $mgr run --agent codex cargo clippy --locked --all-targets -- -D warnings
& $mgr run --agent codex cargo build --locked --release
python -B -m unittest discover -s scripts -p 'test_*.py'
python -B scripts/media_regression.py run target/wave012/colorprobe/cases target/debug/build/media-player/97c8d02c1fcda51e/out/media_player-97c8d02c1fcda51e.exe --hardware
python -B target/wave014/probe_setup.py
& $mgr run --agent codex cargo build --locked --config target/wave014/diag.toml
python -B -u target/wave014/probe.py probe1
python -B -u target/wave014/windows.py native
python -B -u target/wave014/timed.py matrix startup desktop
```

The timing driver sampled GPU utilization once per second and serialized the following commands. All benchmark runs used prebuilt binaries directly. The diagnostic executable was moved out of the default debug location after use.

```powershell
python -B -u scripts/bench_sustained.py target/wave014/playback target/wave013/media
python -B -u scripts/bench_startup.py target/wave014/pairs --fixtures target/wave011 --baseline target/wave013/shipped-bin/media-player.exe --exe target/release/media-player.exe --runs 20 --max-background-cpu 25 --extra-pairs 8 --admission-seconds 60
python -B -u target/wave014/qa/run.py
```

Use new output directories for a repeat. See [performance](PERFORMANCE.md) for admission, [testing](TESTING.md) for disposable fixture checks and [color](COLOR_PIPELINE.md) for the four patch centers. Keep controls and external traces separate from the primary runs.

### Locked results

The application rebuild corresponds to `5d5dfe6`. The timing, main branch and QA work used balanced BuildMgr for compilation. Prebuilt tests and desktop runs were direct. Windows non-interactive Rust tests passed twice, 266 passed, 0 failed and 9 ignored per run. Linux under WSL2 passed 267, 0 failed, 9 ignored. The nested one-test process is already included. The final Python discovery ran 15 tests, all passed. Intermediate discovery runs passed 9, 12, 13, 15 and 15 tests. Both Windows fixture sequences passed 18/18 each. The two clipboard tests remained excluded on both systems. No Linux fixture or desktop rerun was used to judge this Windows shortcut fix.

| Managed command | Exit | Queue / admission / runtime s |
| --- | ---: | ---: |
| Initial check | 0 | 0.022 / 3.064 / 9.47 |
| Initial test | 0 | 0.009 / 0.774 / 29.94 |
| Initial Clippy | 0 | 0.011 / 3.820 / 2.12 |
| Initial release | 0 | 0.015 / 2.376 / 17.80 |
| Diagnostic dev build | 0 | 0.011 / 0.763 / 389.35 |
| Final check | 0 | 0.011 / 0.779 / 257.14 |
| Final test | 0 | 564.011 / 2.294 / 222.53 |
| Final Clippy | 0 | 303.769 / 1.543 / 183.66 |
| Final release | 0 | 191.863 / 31.131 / 814.57 |
| WSL Linux check | 0 | 233.803 / 10.091 / 190.86 |
| WSL Linux test | 0 | 684.981 / 1.543 / 305.02 |

The launcher hook rejected a compound command before execution. The managed steps ran separately. An initial local diagnostic preparation script matched two possible renderer sites. Restricting the insertion to the first, native renderer fixed setup before compilation. A local summary script initially required a missing mode field and was corrected to use PNG for the PNG-only diagnostic. These tooling errors did not remove samples.

### Additional commands and exits

After the initial timed sequence, the following commands ran in the same staged environment. The old seek regression exited 1 as described above. All other commands in this block exited 0. The final pass repeated the same Windows formatting, locked Cargo commands, Python discovery and fixture command above. Each was run separately. No production input changed between the release build and the fix commit.

```powershell
python -B -u target/wave014/sinks.py
python -B scripts/check_seek_keys.py target/wave014/oldseek.log target/wave011/video/seek.mkv --exe target/wave013/shipped-bin/media-player.exe
python -B scripts/check_seek_keys.py target/wave014/final/seekpause.log target/wave011/video/seek.mkv
python -B scripts/check_seek_keys.py target/wave014/final/seekplay.log target/wave011/video/seek.mkv --playing
& $mgr run --agent codex wsl.exe -d TsundokuPhase33B -- env PATH=/var/tmp/koma-wave013-eE5cru47/rustup/toolchains/1.100.1-x86_64-unknown-linux-gnu/bin:/usr/local/bin:/usr/bin:/bin CARGO_HOME=/var/tmp/koma-wave013-eE5cru47/cargo CARGO_TARGET_DIR=/var/tmp/koma-wave013-eE5cru47/target LIBCLANG_PATH=/usr/lib/llvm-18/lib CARGO_BUILD_JOBS=2 RAYON_NUM_THREADS=2 cargo check --locked --all-targets --offline -j 2
& $mgr run --agent codex wsl.exe -d TsundokuPhase33B -- env PATH=/var/tmp/koma-wave013-eE5cru47/rustup/toolchains/1.100.1-x86_64-unknown-linux-gnu/bin:/usr/local/bin:/usr/bin:/bin CARGO_HOME=/var/tmp/koma-wave013-eE5cru47/cargo CARGO_TARGET_DIR=/var/tmp/koma-wave013-eE5cru47/target LIBCLANG_PATH=/usr/lib/llvm-18/lib CARGO_BUILD_JOBS=2 RAYON_NUM_THREADS=2 cargo test --locked --offline -j 2
```

The final wrapper `python -B -u target/wave014/final/timed.py startup matrix desktop` invoked these steps serially. The startup wait allowance had already been consumed. The local matrix driver was a copy of the committed runner with the import path adjusted and the remaining admission allowance set to zero. This preserves rejection when six consecutive samples are unavailable. The matrix could provide diagnostics only. A future independent gate should use the committed runner with its full allowance.

```powershell
python -B -u scripts/bench_startup.py target/wave014/final/pairs --fixtures target/wave011 --baseline target/wave013/shipped-bin/media-player.exe --exe target/release/media-player.exe --runs 20 --max-background-cpu 25 --extra-pairs 8 --admission-seconds 0
python -B -u target/wave014/final/matrix.py target/wave014/final/playback target/wave013/media
python -B -u target/wave014/final/qa/run.py
```

All timing logs are local under `target/wave014`, with post-fix measurements under `final`. Both matrix drivers record individual run and analysis commands and exit codes. The evidence package contains all PTS and late frames, CPU series, rejected startup rows and sanitized test output. The Git source ZIP contains tracked inputs only. The handoff identifies the final documentation commit to avoid self-referential hashes.

Both timing wrappers exited 0 after recording their nested statuses. Each startup comparison returned 1 for insufficient pairs, each playback matrix returned 2 for incomplete admission and each desktop suite returned 0. The independent navigation repeat used `python -B -u target/wave014/final/nav.py` and exited 0. The two desktop suites checked functional behavior. Numerical performance decisions use the reported timings separately.
