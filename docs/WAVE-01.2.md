# Wave 01.2 verification record

Windows x64, 2026-12-20. Source baseline `4660c5c` on dev. The starting index and tracked files were clean. The root planning file and archive were already untracked and remain untouched. Local evidence is under `target/wave012`. The previous [Wave 01.1 run](WAVE-01.1.md) and its staged dependencies remain separate.

## 1. Executive summary

**Verification pending.** All five mandatory Windows checks passed, with 253 tests plus 18 fixture invocations. The final release completed 120 benchmark launches. Main 10 underlay error remained one RGB code. Three intermediate Windows launches stalled during simultaneous Slint and D3D11 startup. The final series used sequential initialization. All startup medians missed their targets and high-rate drops remain unresolved. The performance targets remain unchanged. No Wave 02 work was started.

## 2–3. Parallel execution and assignment results

Seven specialist agents handled twenty assignments in batches with up to three concurrent specialists. The coordinator controlled shared interfaces, integrated the changes and owned final builds and desktop runs. An assignment can finish with an open verification item. Review was independent of implementation.

| ID | Assignment | Work completed and scope of evidence |
| --- | --- | --- |
| 01 | Startup | Monotonic launch observations, phase markers and repeatable Windows harness |
| 02 | Native loader | Import and startup review. FFmpeg entry remains lazy. Imported DLL mapping can precede main. No custom loader or global search changes |
| 03 | Slint | Identified window setup, pre-show image delivery and synchronous audio device diagnostics |
| 04 | GL | Traced shared context and renderer setup. No added GPU synchronization or context changes |
| 05 | Images | Reviewed early decode, proxy retention, bounded prefetch and generation handling |
| 06 | Video open | Software pre-open overlaps Slint. Windows D3D11 waits for Slint. Silent video avoids audio device startup |
| 07 | Hardware | Bounded admission, cancellation and ownership of late opens |
| 08 | Faults | Delayed and failed open, format selection, transfer failures, replay and retained frame tests |
| 09 | Seek | Serial and EOF handling, preroll and short-audio fixtures |
| 10 | Clock | Output-rate accounting, discontinuities and audio-tail handoff |
| 11 | Pacing | Pause, step and scheduling review. Underlay timing samples below |
| 12 | Audio ownership | Producer and CPAL drain handshake, paired samples and WSOLA continuity |
| 13 | Editing | Dirty transitions, revision retention, native pixels and undo |
| 14 | File safety | Common staged publication and disposable failure cases |
| 15 | Color | Production mapping, probes, snapshot differences and ICC parser |
| 16 | Idle | Paused worker wakeups and one-core CPU methodology |
| 17 | Resource stability | Cache and pool bounds, release switch sampling |
| 18 | Test infrastructure | Ignored-test inventory, generator and exact-name fixture runner |
| 19 | Independent review | Initial integration review, second pass and editor follow-up. Findings in §17 |
| 20 | Documentation | Contributor workflow, build, architecture, design, color, testing, roadmap and performance updates |

## 4–6. P0 findings, reproduction and corrections

| ID | Reproduction and root cause | Correction |
| --- | --- | --- |
| FILE-01 | Choose an occupied export path, a conflicting suffix or an interrupted write. Changing the path after confirmation or writing the destination directly could replace unrelated data. | Validate final names, stage and synchronize data beside the target, then publish exclusively. An intentional replacement checks the loaded source version again. |
| EDIT-01 | Rotate or resize, let the GPU upload finish, undo a same-size bake or leave the file. The editor could fall back to source pixels with different geometry or silently drop a revision. | Keep revision-specific pixel storage and saved state. Intercept transitions including close. Exclude preview frames from editing and validate dimensions before transforms. |
| EDIT-02 | Request B during a miss on A and act on the old selection. A late decode, thumbnail or scan could attach to another session. | Clear the mutation target during transitions and reject stale generations. Invalidate cached paths after mutations. |
| HW-01 | Delay the native open beyond readiness or fail ten consecutive surface transfers. Waiting and abandoning native state have different ownership requirements. | Isolate the open with owned parameters, limit concurrent attempts, drop late results on their owner and permit software recovery. The historical driver timeout's exact cause remains unknown. |
| SEEK-01 | Fill paused queues, seek repeatedly or seek backwards with local lookahead, pending subtitles or EOF. Older work could survive the change. | Interrupt blocking demux operations, propagate generations through EOF and cues, clear lookahead and trim audio preroll using timestamps. |
| AV-01 | Change speed with audio already buffered, seek while paused or let audio end early. Clock updates could use the wrong speed, acknowledge a drain prematurely or stop advancing while video waited. | Publish stereo pairs with their rate, preserve sub-microsecond carry, acknowledge drains after producer stop and hand off to wall time. Signal audio EOF before draining staged video. |

## 7. File operations

All mutation tests used disposable files. Replacement checks identity (Windows volume and file index or Unix device and inode), length and modification time. A process-local lock covers the final check and mutation. Windows uses MoveFileExW with flags zero for new names. Linux uses renameat2 with RENAME_NOREPLACE and macOS uses renamex_np with RENAME_EXCL. Cross-volume moves fail safely. Rename refuses conversion. New copies reject existing destinations. Batch and F12 retry suffixes. Tag editing stages a copy. Encoder cancellation reaps the child. Trash reserves restoration metadata before moving and rolls it back on failure.

Unit coverage includes interrupted writes, stale sources, conflicting names and formats, duplicate outputs, failed trash metadata, audio trim and snapshot publication. The 40 ms and 217 ms trim cases exercise sample boundaries. Real disk exhaustion, ACLs, power interruption, system trash integration and adversarial external writers remain open. A competing process after the final check or a same-identity edit preserving length and timestamp can escape detection. File sync alone cannot guarantee directory durability.

## 8. Edit retention

Cancel keeps the current media and edits. Discard replays the held transition. Save As exports a copy and keeps the source session dirty. Only a successful direct save updates the checkpoint. Rename preserves the session. Undo and redo each retain up to twelve entries with a 256 MiB budget for distinct shared buffers and at least the latest entry. Active pixels, checkpoints, caches and in-flight work are additional. Tests cover same-size bakes, saved revisions, full-resolution proxy retention, crop bounds, clipboard worker failure and comparison.

The final desktop run rotated a disposable 1280×720 PNG to 720×1280. Right followed by Escape cancelled navigation. A WM_CLOSE request was held and cancelled. A second Right followed by Discard opened B. The harness saw three held transitions and decisions 0, 0, 2 and checked both source files byte for byte. The worker test exported a Unicode filename, decoded the rotated copy, refused an occupied name, checkpointed direct save, undid it and refused a changed source. It checked the remaining files and dirty state. Native Save As dialog interaction and every combination of file, folder, thumbnail and slideshow transitions were not individually automated.

## 9. Hardware initialization and faults

The wait budget for a device/codec open is 1,500 ms. A blocked native call can outlive that wait. Another hardware attempt skips a busy device worker. No forced thread termination or concurrent reuse of its codec context occurs. The limit does not cover every demux, software decoder or driver call. Runtime recovery keeps at most 256 packets and 16 MiB for replay. If that GOP is unavailable, recovery needs another keyframe.

Tests exercise incompatible hardware formats, device and codec failure, delayed readiness, cancellation and switching while busy, retained snapshot references, pool geometry changes and ten failed transfers followed by software replay. The injected seam exercises the control path. Real driver hangs, repeated physical device resets and oversized GOP recovery remain unverified.

The intermediate executable `A77327EF1B093DBF044F0462A2D2E37EF7F1DD6BAE568D5DF799AA84EAA761BE` started D3D11 concurrently with Slint. Two H.264/AAC launches and one silent HEVC launch stalled after device opens at 10–11 ms. The demux thread selected software at 1,500, 1,505 and 1,503 ms of waiting. Slint did not return from MainWindow construction or expose a usable window within 90 s. These were failed launches that required cleanup of hung test processes. The evidence identifies the overlap and the limit of decoder fallback. It does not establish a specific driver lock cycle. The final implementation orders Windows hardware open after window construction. The benchmark checks the log ordering and cleans up its own child on failure. Software decode still overlaps window creation. No in-process thread is forcibly stopped.

## 10. Seek and synchronization

Both decoder modes ran the 12 s long-GOP H.264/AAC/SubRip fixture with B frames, then its offset copy (video start 3.021 s). Each run issued 17 requests against full paused queues. At 7, 2.5 and 11.5 s, the final video PTS was 11.958 s and the remaining decoded PCM measured 5.011, 9.511 and 0.510666 s respectively. Both modes drained 360 and 720 frames from the 15 s and 30 s clips with one second of audio. The longer case can use bounded synthetic silence when staging is full and audio has run dry. Sample counts in that case depend on worker interleaving.

The output callback consumes complete stereo pairs and acknowledges a requested drain after clearing queued samples, including while paused. Playback time follows consumed media. Device latency, samples already submitted to the OS, physical display timing and real acoustic onset require separate instrumentation.

The desktop seek trace moved from PTS 1.375 s to a paused PTS and clock of 6.333 s, then resumed. Five alternating seeks on pause ended at PTS and clock 6.792 s. The 30 s short-audio case displayed 718 distinct PTS through 29.958 s, with two startup drops. A half-truncated VFR file progressed to about 4.48 s and closed normally. This does not verify a user-facing truncation diagnostic.

The WAV session meter read 0.002655 while playing, 0 on pause and 0.002655 on resume. The renderer restored an 800×600 client after 1920×1080 fullscreen and resized to 944×601 in video and audio. The correction panel appeared over the underlay. The 24 fps clip showed the embedded cue. The normal and rapid mixed-media tests cycled H.264 → PNG → WAV and back, including twelve Page Up/Down inputs about 180 ms apart. They returned to video and shut down. Separate runs captured forced tiling with a 256-pixel limit, including 4097×3001, 257×191 and 600×1200 RGBA inputs. No image or WAV launch in the smoke series logged libav initialization.

### Pacing and clock samples

One trace per release playback, 800×600 on the Windows desktop, CABLE Input at 48 kHz, eight channels. The 24 fps runs used 640×360 H.264/AAC for about 9 s. The remaining cases used 480×270 testsrc2, H.264 with three B frames and silent AAC for about 7 s. VFR alternated 60 and 20 fps each second. Underlay intervals are differences between timestamped trace lines with changed PTS. Repeated PTS are excluded. Steady samples start one second after the first trace. Values are median / nearest-rank p95, in ms. Drops are total / increase during steady samples.

| fps and decoder | Underlay calls / distinct PTS | Steady frames | Steady interval | Absolute PTS–clock | Maximum difference | Drops |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 24 software | 464 / 217 | 195 | 41.51 / 50.81 | 12 / 18 | 55 | 4 / 0 |
| 24 D3D11VA NV12 | 482 / 217 | 193 | 41.54 / 50.96 | 12 / 18 | 28 | 2 / 0 |
| 25 software | 401 / 177 | 153 | 41.13 / 44.78 | 10 / 10 | 10 | 3 / 0 |
| 30 software | 450 / 211 | 183 | 33.32 / 42.68 | 10 / 17 | 20 | 4 / 0 |
| 50 software | 632 / 350 | 302 | 19.64 / 29.00 | 10 / 10 | 20 | 7 / 2 |
| 60 software | 594 / 352 | 303 | 23.77 / 32.13 | 7 / 13 | 30 | 75 / 60 |
| VFR software | 464 / 253 | 210 | 25.47 / 56.96 | 7 / 13 | 20 | 51 / 32 |

The absolute clock delta p95 stayed within 20 ms, but individual frames exceeded it. Reported drops at 60 fps and VFR are a pacing concern. Timestamped callbacks and repeated underlays cannot establish actual duplicate presentations, audio device latency or a physical sync guarantee. Trace logging and desktop load can affect results. No comparable pre-change high-rate trace isolates the cause.

## 11. Color and HDR/ICC

| Main 10 test | Software YUV420P10LE | D3D11VA P010 |
| --- | ---: | ---: |
| Decoder session | 48 frames, 0 hardware | 48 frames, 48 hardware |
| Windows 800×600 underlay, maximum RGB error | 1 | 1 |
| F12 256×192, two files each, maximum RGB error | 3 | 3 |

The neutral application underlays matched byte for byte (`84B9E89460AF87C9685B7F74C53924931CD903126A77F0397D9103DFC3017C71`). Orange was (205,46,0). All four PNG snapshots also matched one another. Each pair used same-second names with a suffix on one file. Their source was the decoded frame. Enabling brightness, saturation and sharpening changed the underlay hash. The PQ and HLG underlays each matched across software and actual P010 hardware transfers. Matching decoder paths do not supply a reference for the tone curve.

The independent prebuilt C probe ran in WSL under X11 (Mesa D3D12 on the GTX 1660 SUPER, GLES 3.1) and surfaceless llvmpipe (GLES 3.2). Legacy maximum RGB errors were 255 on planar 10-bit and 230 on P010. Both corrected mappings measured 1, with NV12 at 0. The independent FFmpeg SW, CUDA and VA-API runs each produced 7,077,888 bytes of matching P010 over 48 frames (SHA-256 `D47619BF483D516A3B4B43ED300C5CD97ED283A663E0964056B76683E233A96B`).

Explicit swscale conversion reproduced (0,0,0), (253,253,253), (126,126,126), (202,44,0) against the [reference](COLOR_PIPELINE.md). The three-code maximum is reproducible in the CPU conversion before PNG encoding. With the default matrix the error was 16. The GPU and CPU paths have different precision, rounding and output contracts. There is no channel offset workaround. An independent 17×9 patch decoded as (205,45,0) with BT.709 and (197,36,0) with BT.2020 for both layouts. Rust tests cover range, matrix, bit layout, GBR/RGB, unspecified metadata, chroma siting, negative stride, crop and HDR metadata. These tests do not establish visual accuracy across the entire format matrix.

PQ and HLG inputs were tagged BT.2020 nonconstant luminance, limited, left chroma. PQ metadata reports 0.005–1,000 cd/m², MaxCLL 1,000 and MaxFALL 400. The display target is full-range BT.709 primaries with sRGB transfer. libplacebo maps HDR to this SDR target. F12 excludes display ICC, GPU tone mapping and overlays. The Windows libplacebo parser opened a 3,144-byte sRGB profile twice and rejected truncated and invalid inputs. Profile-switch display equivalence, chroma edge accuracy, native HDR and subtitle color independence remain unverified.

## 12–13. Startup critical path and performance

Windows 11 Pro 10.0.26300, Ryzen 5 2600, GTX 1660 SUPER, driver 32.0.16.1088, WDC WD10EZEX-00WN4A0 SATA HDD. Rust 1.100.1 x86_64-pc-windows-msvc release, thin LTO. Same local FFmpeg 8.1.4, libplacebo 7.387.0, libass 0.17.5, build-time libclang 18.1.1 and MSVC imports. No new dependencies. The starting release matched the Wave 01.1 SHA-256 `865EA16A10CB91A97E3AF5EDBC7E8670CFDC6D38F10189A1AA6ACEE056A50665`.

The final release SHA-256 was `A044F2F9AFF95D92C892BD46F51E44617950745B0D5E6EE865482B8236337060`. The [benchmark](PERFORMANCE.md) cycles 1280×720 PNG, silent 256×192 HEVC Main 10 software and D3D11VA. Each sample starts a new process with an 800×600 client request. Warm repeat launches with uncontrolled OS and driver caches and background load. No cache purge or reboot. Rust Instant markers measure from main to Slint AfterRendering. Python perf_counter measures from before process creation through window detection (40 ms polling) and three matching client samples (25 ms polling). The latter is an upper bound on visibility. Neither measures physical scan-out. Spawn return does not isolate pre-main loader overhead. The early baseline trial missed window discovery within 30 s despite a 614 ms internal marker. The recorded series uses a 90 s discovery budget and preserves that failed attempt separately.

Before intervention, spawn returned in 5/13 ms (median/p95, 60 launches). Main to Slint construction dominated PNG startup and video open serialized after UI creation and audio device setup. Main to VideoSession readiness was 384.5/656 ms software and 596.5/1,103 ms hardware. The renderer followed context setup by only a few milliseconds in the median observations. The change overlaps software CLI video open at 48 kHz with Slint setup, skips CPAL for silent clips, moves the diagnostic device lookup out of normal startup and consumes ready CLI image results before show. A different audio device rate can require a second open. No shader, probing limit or rendering quality reductions.

All 60 baseline and 60 final launches exited 0 in the paired series. Measurements below are median / nearest-rank p95 ms, 20 per cell. The first final instrumented dump outside the timed series took 4,139 ms just for process creation, 521 ms internally and 4,863 ms through exit. No Koma build ran during the paired timed series. Other host activity was uncontrolled. The median deteriorated in all three modes even as p95 fell. Treat this as a failed performance gate. These observations cannot isolate a code regression from variation in shared system load.

| Measurement | PNG | Software Main 10 | D3D11VA Main 10 |
| --- | ---: | ---: | ---: |
| Baseline main → media | 466 / 887 | 554.5 / 1037 | 785 / 1376 |
| Final main → media | 569.5 / 609 | 650.5 / 806 | 991 / 1200 |
| Median target | ≤250 missed | ≤350 missed | ≤500 missed |
| Baseline launch → pixels | 619 / 1025 | 761 / 1183 | 893.5 / 1556 |
| Final launch → pixels | 713.8 / 852 | 783.8 / 958.1 | 1128.1 / 1343 |
| Final spawn return | 5.7 / 7.1 | 6.2 / 7.7 | 6.2 / 7.2 |
| Final launch → visible client | 662.7 / 704.6 | 743.2 / 916.9 | 1072.9 / 1279.5 |
| Baseline Slint component | 279.5 / 609 | 276 / 498 | 260.5 / 544 |
| Final Slint component | 351 / 376 | 351 / 411 | 343.5 / 483 |
| Final stream probe | — | 5 / 6 | 349 / 489 |
| Final device open complete | — | — | 670 / 818 |
| Final first decode | 33.5 / 35 | 14.5 / 17 | 740.5 / 895 |
| Final first hardware transfer | — | — | 741.5 / 897 |
| Final session ready | — | 352 / 412 | 672.5 / 819 |
| Baseline GL ready | 378 / 766 | 460 / 871 | 700.5 / 1185 |
| Final GL ready | 496.5 / 527 | 516 / 674 | 862 / 1014 |
| Final libplacebo renderer | 514 / 555 | 528 / 682 | 876.5 / 1077 |
| Final first BeforeRendering | 515.5 / 556 | 529.5 / 683 | 878 / 1078 |

Internal phase times are cumulative from main, sometimes on parallel threads. CLI classification was 0 ms at median and p95. There was no separate configuration, loader or first upload duration. The first PNG media callback followed the first UI callback by less than 2 ms on 20/20 final launches vs 0/20 before. Software decoded early. Component construction, window and GL setup still dominate, with an additional serial hardware cost. Cached navigation through five generated PNGs measured **9.48 / 10.58 ms** (12 cached steps, 400 ms apart), meeting the 10 ms median target. The previous wave's 9.72 ms used its own build and run.

The additional 60-launch run (`python target/wave012/final/load_run.py`, exit 0) sampled total host utilization with GetSystemTimes, including the benchmark. The 143 roughly one-second observations had median 98% and p95 100%. Main → media was 696.5/1265, 753/1174 and 1230.5/1597 ms in PNG, software and hardware order. Launch → pixels was 966.9/1576.1, 977.1/1796.6 and 1406.7/1831.6 ms. These are separate loaded-system results. Neither this run nor the main series measures an idle-machine floor. Across both final series all 120 launches completed, all 40 hardware launches transferred P010 and none hit the device timeout.

## 14. Idle CPU

One GetProcessTimes kernel + user delta per case, divided by wall time and expressed as a percentage of one logical CPU. Allowed three seconds to settle. Working set in MiB from GetProcessMemoryInfo. Small deltas are sensitive to CPU accounting resolution, pending animations and workstation activity.

| State | Seconds | CPU % of one core | Working set start → end |
| --- | ---: | ---: | ---: |
| Empty | 60 | 0.208 | 82.63 → 84.93 |
| Static image | 45 | 0.104 | 101.89 → 102.77 |
| Minimized image | 45 | 0.069 | 102.12 → 101.11 |
| Paused WAV | 60 | 1.328 | 100.99 → 105.27 |
| Paused video | 60 | 0.833 | 164.76 → 166.96 |

Paused audio remained the costliest idle case. The CPAL stream can still wake to supply silence. These intervals do not establish that every timer is necessary. The earlier wave reported 0.339% empty and 1.094% paused video under its own conditions.

## 15. RAM, GPU memory and resource stability

The 20-input release switch run produced 11 NV12 and 10 P010 decoder starts including the initial file. Working set went from 164.45 to 222.69 MiB, peak 234.77. A separate 129.43 s process received 60 alternating Page Down/Up inputs. Working set went from 166.24 to 187.75 MiB, peak 252.12. It recorded 61 D3D11VA output format lines and exited 0. An initial 54.6 s sampling gap spanned automatic EOF advancement. Counts of requests and distinct completed user-selected switches are not interchangeable.

| Input count | Handles | Threads | GPU dedicated bytes | GPU shared bytes |
| --- | ---: | ---: | ---: | ---: |
| 0 | 1051 | 47 | 23916544 | 23302144 |
| 15 | 1031 | 45 | 54677504 | 39059456 |
| 30 | 1097 | 44 | 28524544 | 23302144 |
| 45 | 1033 | 46 | 54685696 | 39059456 |
| 60 | 1097 | 21 | 28524544 | 23302144 |

Sampled GetProcessHandleCount each step, process thread count and Windows GPU process-memory counters every 15 inputs, sequentially. Cadence was about 1.01 s plus counter collection, occasionally longer. Repeated samples fluctuate with codec, EOF and caching. There was no monotonic growth across the five snapshots. The startup delay to the first visible resource-test window was 5,449 ms. This bounded observation cannot establish leak freedom or exclude slower growth.

## 16. Verification commands

Run from the repository root in PowerShell. All local compiles used BuildMgr. No project feature combinations are exposed. The [fixture instructions](TESTING.md) use the latest test executable. The actual run used the pre-existing staged prefix and the locally available Python 3.15 interpreter.

```powershell
. ./scripts/enter_msvc.ps1 target/wave011
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr/buildmgr.exe'
cargo fmt --all -- --check
& $mgr run --agent codex cargo check --locked --all-targets
& $mgr run --agent codex cargo test --locked
& $mgr run --agent codex cargo clippy --locked --all-targets -- -D warnings
& $mgr run --agent codex cargo build --locked --release
$testExe = 'target/debug/build/media-player/97c8d02c1fcda51e/out/media_player-97c8d02c1fcda51e.exe'
python scripts/media_regression.py run target/wave012/colorprobe/cases $testExe --hardware
python scripts/bench_startup.py target/wave012/final/after
git diff --check
```

Generate in a **fresh** output directory. In WSL the local FFmpeg needed a process-local PATH. The cases were generated first, then the short-audio fixtures added. The checked-in generator combines these steps. WSL printed a systemd user-session warning. Fixture generation and stream verification still succeeded.

```powershell
wsl.exe -- env PATH=/var/tmp/koma-5fbd4075-ffmpeg/usr/bin:/usr/bin:/bin python3 scripts/media_regression.py generate target/new-cases
```

| Gate | Exit | Evidence under target/wave012 |
| --- | ---: | --- |
| Format | 0 | cargo fmt --all -- --check |
| Locked check, all targets | 0 | check4.log, 49.58 s managed runtime |
| Locked tests | 0 | test4.log, 145.04 s managed runtime |
| Clippy with warnings denied | 0 | clippy4.log, 41.96 s managed runtime |
| Locked release | 0 | release3.log, 771.63 s managed runtime |
| Fixture generator and additional clips | 0 | colorprobe/generate.log, colorprobe/tail.log, gen_extra.log |
| Media runner | 0 | final/media.log |
| WSL GPU reference, X11 and surfaceless | 0 each | colorprobe/x11.log, colorprobe/surfaceless.log |
| Actual underlays and F12 | 0 | final/color.log and four PNGs under final/smoke |
| Startup harness | 0 | final/after/summary.json and samples.jsonl |
| Whitespace | 0 | git diff --check |

From the staged shell the neutral checks used `python scripts/check_main10.py target/wave012/final/color/sw.png target/wave012/final/color/hw.png` (invoked separately) and `python scripts/check_main10.py --snapshot target/wave012/final/smoke/sw_15-32-29.png target/wave012/final/smoke/sw_15-32-29-1.png target/wave012/final/smoke/hw_15-32-32.png target/wave012/final/smoke/hw_15-32-32-1.png`. For the isolated probe see the [WSL instructions](TESTING.md). Local desktop automation used `& ./target/wave012/final/run_desktop.ps1`. Its per-mode codes are in `final/results.txt`. Output directories are deliberately single-use. All 12 final desktop modes exited 0 (color, editor, smoke, meter, extra, mixed, switch, after, timing, steady, idle and switches). The pre-change discovery trial exited 1. In the intermediate series extra, after and switches exited 1 on the three stalls in §9. These failed runs remain outside the final series.

The ordinary suite had 253 passes, 0 failures and 9 ignored. Seven ignored tests require external media. The runner executed 18 exact invocations successfully on each of three runs. It covers real FLAC/MP3/Ogg/M4A decoding and seeking, a snapshot, monotonic decoder PTS, Main 10 session, pipeline, seek generations and short audio tails. Repeated invocations are not additional unique tests. The two ignored clipboard tests require a Wayland session and alter its contents. Neither was run on Windows.

## 17. Independent review

Review caught early audio EOF blocking video, stale Repeat and mixed-media state, paired PCM trimming and cancellation, unreported terminal errors and unsafe preview edits. The integrated fixes changed EOF order, generation checks, error delivery and worker ownership. A second review found stale portrait crop geometry after rotation, a clipboard failure that could strand the busy flag, a missing dirty checkpoint on first crop and synchronous eyedropper decode. These now use invalidation, bounds checks, a terminal task result, checkpoint capture and resident samples. The follow-up verified those paths and found that pressing R during Compare could bake the original over the restored crop. The editor now blocks transforms and correction changes in Compare. The new regression exercises the actual editor and verifies the crop, worker state, dirty flag and undo depth. The reviewer confirmed the guard and test cover the reported sequence. Startup review also checked that the Slint component constructor completes before device dispatch and that the CLI session waits for readiness or fallback before ui.run creates the native surface. The Slint component marker alone does not measure native visibility. This is scoped static review and regression evidence. It does not certify every asynchronous transition.

## 18–19. Changed files and decisions

| Paths | Rationale |
| --- | --- |
| `src/files.rs`, `src/batch.rs`, `src/audio/{tags,export}.rs`, `src/media/snapshot.rs` | Share staged publication, protect replacements, reserve new names, handle cancellation and test color/trim behavior |
| `src/image_editor.rs`, `src/gallery.rs`, `src/render/image_pass.rs`, `ui/main.slint` | Preserve native revisions, bound history and caches, hold dirty transitions and manage worker errors |
| `src/main.rs`, `src/render/mod.rs` | Route guarded transitions, overlap startup, apply generations, surface errors and gate redraws |
| `src/media/{ffmpeg_lazy,hwaccel,video_dec,subtitles,audio_dec}.rs` | Interruptible I/O, device ownership, fallback, serials, preroll and drain |
| `src/player.rs`, `src/audio/{output,clock,dsp}.rs`, `src/render/video_pass.rs` | Pair publication, speed and time accounting, frame scheduling, EOF, ICC and metadata |
| `scripts/bench_startup.py`, `scripts/media_regression.py` | Repeatable prebuilt desktop and decoder measurements |
| `AGENTS.md`, `BUILDING.md`, `docs/{ARCHITECTURE,DESIGN,TESTING,PERFORMANCE,COLOR_PIPELINE,ROADMAP,WAVE-01.2}.md` | Parallel ownership rules, current contracts and evidence. Historical roadmap rows retained. Design decisions live in the existing design document. |

## 20–23. Remaining issues, platforms and acceptance

| Priority | Outstanding work |
| --- | --- |
| P0 verification | Establish behavior on an actual indefinitely blocked driver after the timeout, including process exit, recovery across switches and the effect on later GL calls. The readiness budget cannot cancel native work. Confirm external writer races, recovery on real filesystems and delayed selection across every destructive UI action. Verify output on a real device across discontinuities, overlapping cues and track changes. |
| Performance gate | All three primary startup medians exceed the provisional budgets. No budget was revised. Measure native loader, window creation and presentation separately on a controlled host. Investigate high-rate drops and late individual frames before accepting scheduling. |
| P1 | Complete long-running resource checks, correct pacing at 60 fps and VFR, verify subtitle and ICC switching, tone mapping and chroma edges. Check native trash, clipboard, GL state across non-active units, non-48 kHz reopen, slow file opens, device loss, playback-rate transitions and extreme timelines. Some opens and extension sniffing can still block the UI. Review inherited command/event channels separately from the bounded media queues. |
| P2 | Retain historical Wayland file-offer size, URI and partial-read checks, packaging and wider regression automation on the [roadmap](ROADMAP.md). |

| Backend | Evidence |
| --- | --- |
| Windows x64 software | Release application and Rust decoder tests, including planar Main 10 |
| Windows x64 D3D11VA | Release P010 and NV12 output, frame ownership tests and device-failure simulations. Real device loss remains open |
| WSL CUDA and VA-API | FFmpeg CLI evidence only |
| WSL Mesa and llvmpipe | Standalone mapper only |
| Linux native X11/Wayland, macOS, ARM64, MinGW and other GPUs | Unverified in this wave |

**Keep Wave 01 open.** Continue with a focused reliability and performance follow-up. Require P0 closure, comparable performance within the existing targets or explicit user approval for revised targets, and repeat the independent and platform checks before considering Wave 02. No global installation, dependency change or user action is required to reproduce the staged Windows build.
