# Wave 01.1 verification record

2026-12-20 · dev · baseline 13b6302eb39e1620eedcbfcc29f15df7588b1c85 plus the existing Wave 01 work and this working tree.

## 1. Executive summary

Windows x64 builds, launches, renders Main 10 correctly in the neutral SDR case and passes the locked Rust suite. Application playback, the C reference mapper and FFmpeg CLI decoding were measured separately. Verification remains pending because of a real hardware-open timeout, incomplete performance coverage and outstanding release risks. The [roadmap](ROADMAP.md) preserves the historical audit.

## 2. Review ownership

Three actual subagents covered the requested workstreams in batches. The Windows reviewer owned the pinned staging script and manifest. The render reviewer owned GL state, video rendering and snapshots. The runtime reviewer owned hardware and video decoding. The lead handled discovery, imports, integration, remaining code, builds, desktop experiments, performance and documentation. After ownership was returned, the same reviewers independently inspected the integration. No separate worktree was used for the uncommitted Wave 01 changes.

## 3. Build failure

The native host had the MSVC tools and SDK. The original development prefixes were unset. ffmpeg-sys-next 9.1.1 could not find a compatible vcpkg installation or pkg-config. The WSL runtime and an ffmpeg executable alone could not supply MSVC headers and import libraries. The previous GPU results came from a separate C program and FFmpeg CLI under WSL. There was no previous application benchmark.

## 4. Native recovery

- Local development prefix under the ignored target/wave011 directory. The [clean setup](../BUILDING.md) uses target/msvc as an example. PowerShell sets process environment variables. No system installation or Cargo.lock change.
- FFmpeg 8.1.4 shared LGPL x64 with headers and seven libraries, libclang 18.1.1 and LLVM 18 builtin headers, MSYS2 UCRT64 libplacebo 7.387.0, libass 0.17.5 and transitive DLLs. SHA-256 values are in the [manifest](../scripts/msvc-packages.json). The local LLVM headers came from WSL. The installer materializes the zlib1.dll hard link. A fresh extraction from the cache and native loader smoke both exited 0.
- MSVC lib.exe generated x64 imports from the PE exports, including DATA entries. dumpbin confirmed the release imports libplacebo-387, libass-9, avcodec-62, avformat-62, avutil-60, swresample-6 and swscale-9. avfilter and avdevice are available to the default crate configuration. Windows resolves DLLs at startup. The image and Symphonia WAV runs did not log libav initialization.
- Generated bindings retain the C symbol pl_log_create_387. The loader borrow spans synchronous GL resolution per [libplacebo 7.387](https://raw.githubusercontent.com/haasn/libplacebo/v7.387.0/src/opengl/context.c). Early setup errors release initialized handles. Single-context underlay and render-thread teardown are preserved.

## 5. Files and reasons

| Files | Scope |
| --- | --- |
| build.rs, scripts/setup_msvc.py, scripts/msvc-packages.json, scripts/enter_msvc.ps1, scripts/build_windows_deps.ps1 | Local SDK and DLL discovery, imports, header isolation, ABI suffix, MSVC stack reserve and PowerShell quoting |
| src/dialog/mod.rs, rfd_backend.rs, src/paths.rs | Windows save export, filter types, drive paths, malformed escapes and remote URI rejection |
| src/media/audio_dec.rs, hwaccel.rs, video_dec.rs | Resampler pointer lifetime, hardware surface dimensions and refs, actual decoder reporting, fallback, seek and EOF invalidation |
| src/media/snapshot.rs, subtitles.rs, tests/fixtures/cover.flac | Frame size, timestamp collision safety, deterministic cover and filename tests, embedded text header and row copy |
| src/render/context.rs, gl_state.rs, image_pass.rs, mod.rs, video_pass.rs | Loader lifetime, guarded teardown and state, tile storage, presentation diagnostics, subtitle events and seek lookahead |
| src/main.rs, settings.rs, src/audio/visualizer.rs, src/video_tools.rs | Diagnostic overrides, paused redraw, shader reset, context reload, portable assertions and test setup |
| scripts/check_main10.py, AGENTS.md, README.md, BUILDING.md and docs | Reproduction, measurements, current verification status and unresolved risks |

The existing tree had extensive rustfmt drift. Running cargo fmt --all also changed formatting in unrelated Rust modules, including the audio output and DSP files. No real-time callback behavior was intentionally changed. The Wave 01 files including its fixture generator, C probe and earlier edits remain in place. Root ROADMAP.md and archive.zip were left alone. No commit, staging or destructive Git operation.

## 6–7. Findings and repairs

The first recovered check exposed six dialog errors. Initial DLL loading found a missing transitive zlib1.dll. The first release then failed before window creation with 0xC00000FD (3221225725). Changing only the stack reserve on a disposable copy with MSVC editbin /stack:8388608 allowed startup. The project now links MSVC binaries with 8 MiB reserve and 4 KiB initial commit, confirmed by dumpbin.

The independent reviews also found a split high-depth tile borrowing freed memory, an audio drain pointer taken before resize, device reference and transfer storage issues, retained shader hooks on clear, ignored software fallback state and a no-op cover-art test. Fixes keep typed tile memory alive, take pointers after resizing, require writable pool storage for reuse and distinguish a shader clear from no update. A 472-byte synthetic FLAC always exercises cover extraction. The GL guard restores the touched state including separate read/draw FBOs, unpack state, unit zero and the previously active texture. Capture restores pack state. Complete GL state equivalence during arbitrary custom hooks and failed uploads remains unproven.

A paused seek first rendered PTS 1.708 s against a 6.720 s clock. The initial pipeline test could time out after 25 seconds while passing, once ending at PTS 5.250 s. The latest destination now invalidates the previous generation immediately. Queued packets, staged video, stale audio, frame lookahead and EOF are handled across generation changes. The timer wakes on frame arrival during a paused seek. Open timeouts signal cancellation. On the final application run a paused +5 s seek changed PTS from 1.875 to 6.875 s with the clock at 6.875 s. The short-fixture test now requires complete drain. It reached EOF in 6.96 s of playback on both paths. The 240 dequeued frames include keyframe preroll. These are decoder test counts.

## 8–9. Commands and results

Run from the root with the [MSVC environment](../BUILDING.md). Every compiling Cargo row used `%LOCALAPPDATA%/BuildMgr/buildmgr.exe run --agent codex` followed by the command exactly as shown. Formatting ran directly. Durations are the final BuildMgr queue, admission and runtime in seconds.

| Command | Exit history for this wave | Queue / admission / runtime |
| --- | --- | --- |
| `cargo fmt --all -- --check` | 1 initially, 0 after `cargo fmt --all` | Direct |
| `cargo check --locked --all-targets` | 101 dialog errors, 0, 0 after final edits | 259.044 / 35.008 / 147.49 |
| `cargo test --locked` | 101 with 218 passed, 1 failed, 7 ignored. Fixed drive paths. Final 0 with **221 passed, 0 failed, 7 ignored** | 485.441 / 24.241 / 396.66 |
| `cargo clippy --locked --all-targets -- -D warnings` | 101 on casts, chunk iteration, never-loop, unused mut and test initialization, then 0 | 94.669 / 1.551 / 198.46 |
| `cargo build --locked --release` | 0 and 0 after fixes | 794.480 / 0.795 / 1216.94 |
| `git diff --check` | 0 | Direct |

[MSVC setup](../BUILDING.md) and both managed lib.exe /machine:x64 import builds exited 0. The final executable SHA-256 is `865EA16A10CB91A97E3AF5EDBC7E8670CFDC6D38F10189A1AA6ACEE056A50665`. The workspace contains one package with no application feature matrix.

Prebuilt Windows test invocations used `media_player-97c8d02c1fcda51e.exe NAME --ignored --nocapture` under target/debug/build/media-player/97c8d02c1fcda51e/out. All ten invocations exited 0 with one selected test each. The two clipboard tests remained ignored to avoid overwriting or reading the desktop clipboard. Five other ignored test names were exercised separately.

| Test | Cases |
| --- | --- |
| koma_decoder_monotonic | 48 frames each, software 0 hardware frames and D3D11VA 48 hardware frames |
| koma_main10_session | 48 frames each, expected format, BT.709 limited sRGB left, monotonic PTS, retained first frame |
| koma_repro_pipeline | Both decoders on both clips. 48 frames without seek and 240 with a 7 s seek. Maximum adjacent PTS gap 42 ms, no gaps over 100 ms within measured generations |
| snapshot_first_frame | Software H.264, crop, rotate, adjustments, PNG signature and dimensions |
| real_formats_decode_and_seek | FLAC, MP3, Vorbis Ogg and AAC M4A |

## 10. Color measurements

[Fixture and probe commands](TESTING.md) exited 0. WSL used the existing color-probe2 executable on NVIDIA D3D12 GLES 3.1 and llvmpipe GLES 3.2. The FFmpeg comparison decoded each P010 sequence to 7,077,888 bytes with identical SHA-256 `d47619bf483d516a3b4b43ed300c5cd97ed283a663e0964056b76683e233a96b`. Native Windows uses NVIDIA GLES 3.2. All errors are maximum absolute 8-bit RGB channel differences at four stripe centers.

| Surface | Planar 10-bit | P010 |
| --- | --- | --- |
| WSL standalone legacy → reference | 255 → 1 | 230 → 1 |
| Windows Koma release underlay, 800×600 | 1 | 1 |
| Native F12 PNG, 256×192 | 3 | 3 |

Underlay centers were (0,0,0), (255,255,255), (128,128,128), (205,46,0). Both PNGs were byte-identical. F12 centers were (0,0,0), (253,253,253), (126,126,126), (202,44,0). Four F12 PNGs passed, including same-second pairs. Maximum observed difference between playback and F12 was three. The checker accepted an independent swscale control and rejected an unrelated image with exit 1 and error 255. No compensation was introduced. See [capture boundaries](COLOR_PIPELINE.md) for what the test excludes.

## 11. Application results

A real Windows desktop in session 1 ran the Slint winit/FemtoVG app. An external Python/Win32 harness waited for a visible client larger than 100 pixels, sent keys only to the Koma HWND and used WM_CLOSE. An initial harness run targeted a zero-size helper window, timed out and was excluded. The normal executable ran without editbin modifications in the final series.

- `KOMA_DUMP_FRAME=0` with KOMA_DUMP set to a new PNG, KOMA_WIN=800x600, RUST_LOG=info and KOMA_DECODER_SW=1 or unset verified the two underlays. One D3D11VA launch during parallel fixture testing returned the app error “demux-поток не ответил (таймаут 5s)”. Device initialization logged after the deadline. The capture harness timed out at 45 s, exit 1. The subsequent isolated pair exited 0 with verified formats and RGB. A five-second wait on the UI and late hardware initialization remain real issues.
- KOMA_VIDEO_EDITS=br=0.7,sat=0.5,sharp=0.2 produced (102,102,102), (255,255,255), (230,230,230), (255,133,64). KOMA_PANEL=video_color plus KOMA_DUMP_UI captured neutral controls over video. Confirmed an active correction path and UI composition. Slider-by-slider and ICC parity remain open.
- Opened a PNG, rendered it with a forced 256 px tile limit and navigated 12 cached images. PageDown/PageUp alternated two video clips ten times in one window with 11 session opens and clean shutdown. F11 changed 800×600 to 1920×1080 and back. A 960×640 outer resize produced a 944×601 client. Media-only, UI, navigation, switch and F12 runs exited 0.
- The initial embedded SubRip capture lacked text. The final image visibly reads “KOMA SUBTITLE VERIFY”. libass selected DirectWrite and reported two overlay parts. Plain text, complex styling and overlap across an arbitrary seek still require coverage.
- Symphonia opened a 12 s 48 kHz WAV, CPAL selected CABLE Input (VB-Audio Virtual Cable), 48 kHz, eight channels. Space, seek, resume, F11, resize and close were sent to the audio window. Koma's WASAPI session peak changed from 0.002655 to zero and back on resume. No physical listening or loopback capture. Audible onset timing remains unverified.
- Raw local evidence is retained under target/wave011, including check*, test*, clippy*, release*, it2-*, mesa.log, cpu.log, raw.log, smoke.py, extra.py, meter.py, analyze.py and evidence/{colorrun,smokefinal,switchfinal,perf1,phototimes1,meter1}. These are ignored workstation artifacts. Use [the test guide](TESTING.md) to regenerate them. No proprietary inputs or clipboard contents were required.

## 12. Backend coverage

| Environment | Backend | Evidence |
| --- | --- | --- |
| Windows 11 x64 | Software | Compiled, unit and decoder tested, application playback, neutral rendering, seek and snapshot checked |
| Windows 11 x64 | D3D11VA | Actual D3D11 frames and P010 transfer across 48 frames, rendered RGB and PNG checked. One open timeout as above |
| WSL Ubuntu 24.04 | CPU, CUDA, VA-API via Mesa D3D12 | FFmpeg CLI only. VA-API emitted a device-info warning. Same bytes across all 48 frames |
| WSL Ubuntu 24.04 | NVIDIA GLES, llvmpipe | Offscreen C probe only. DRI3 warnings on the accelerated path. Koma disallows software GL |
| Linux native X11/Wayland, Windows GNU/static, ARM64, macOS | All | Not built or runtime-tested. No native Koma CUDA or VA-API claim |

## 13. Performance

See [measurements and limitations](PERFORMANCE.md). The startup targets were exceeded. The original unbuildable revision supplied no comparable app-level data. A change in performance relative to that revision cannot be inferred.

## 14. Remaining risks

- **P0** — Protect retained edits after GPU upload, final destination and format confirmation, duplicate outputs and mutations during delayed selection. Close the remaining seek/backpressure cases with paused audio, interrupted reads, subtitle generations, long keyframe intervals, nonzero start timestamps and sample-accurate post-seek audio. Keep playback sign-off open for the observed device-open failure.
- **P1** — Startup and frame pacing, UI wait during open, untested hardware fault injection, context recreation and untracked texture units, HDR and ICC equivalence, subtitle mode transitions, settings, audio drain and DSP behavior, proxy wakeups, platform clipboard and restore behavior. F12 collision safety does not provide atomic publication of a complete file.
- **P2** — Wayland drag-and-drop size limits, partial reads and remote URI handling in the winit patch. See the [original issues](ROADMAP.md) for reproduction cases.

## 15–17. Intervention, status and entry conditions

No global setup change or user action is required to run the local Windows build in its staged environment. Native Linux, additional GPU/driver coverage and a controlled cold-start and audio reference environment remain necessary for sign-off. **Wave 01 verification pending.** Keep Wave 02 closed until the P0 acceptance cases, repeated hardware startup, platform coverage and performance budgets are reviewed with comparable evidence. No Wave 02 features were started.
