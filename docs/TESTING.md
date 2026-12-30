# Testing Koma

## Desktop maintenance 0.1.6

On the exact packaged public 0.1.5 baseline and staged candidate, use separate output directories and a known-good 15 s+ disposable video. This targets only the test process's window, creates a fresh isolated profile, disables updates and clipboard, and does not send global input.

```powershell
python -B scripts/check_settings_close.py target/check-close-baseline $clip --exe $baselineExe
python -B scripts/check_settings_close.py target/check-close-candidate $clip --exe $candidateExe
```

The reported regression is a failed first click followed by a successful second click; the candidate must close on the first click after C during playback, reopen, allow a harmless preference change and save it, and retain the preference across close/exit. The General checkbox raster check is a narrow contrast witness, not qualification of every OS theme, DPI or nested modal. Independently review Settings/shortcut capture, the association modal and unsaved restart veto without changing real defaults. The preview cache tests prove shared allocation identity, FIFO eviction and failure behavior; repeat the existing real preview seek/cancel and source-switch checks. Production-profile benchmark commands are in [Performance](PERFORMANCE.md#016-production-profile-comparison).

## Desktop maintenance 0.1.5

See the [published Windows results](RELEASE-0.1.5.md) for the exact revision, installation tests, public update observations and remaining limits.

These are acceptance procedures. Keep results with the exact revision and binary hashes. Use disposable fixtures, a fresh absolute `KOMA_HOME` inherited by every process and a separate output directory. In the staged [Windows release codec profile](../BUILDING.md#windows-release-codec-profile) run the following from the root, stopping on each nonzero exit. Keep compilation and measurements separate.

```powershell
$mgr = "$env:LOCALAPPDATA/BuildMgr/buildmgr.exe"
$profileArgs = @('--locked', '--no-default-features', '--features', 'windows-system-codecs')
cargo fmt --all -- --check
& $mgr run --agent codex cargo check @profileArgs --all-targets
& $mgr run --agent codex cargo test @profileArgs
& $mgr run --agent codex cargo clippy @profileArgs --all-targets -- -D warnings
python -B -m unittest discover -s scripts
. ./scripts/release_paths.ps1
& $mgr run --agent codex cargo build @profileArgs --release
```

For focused reruns, set `$testExe` to the current prebuilt application test executable from Cargo. Use the candidate's private CLI pair for preview and export. Supply the following fixture directories and inspect the matched test names and counts. A zero-test run cannot establish coverage.

* `KOMA_TEST_AUDIO_VARIANTS` and `KOMA_TEST_PCM_LEGACY` contain synthetic stereo 48 kHz tones with the exact names in [offline_pcm_formats](../src/audio/waveform.rs). Set `KOMA_TEST_AUDIO_DIR` to the Wave 03 audio directory containing `03.m4a`.
* `KOMA_TEST_PCM_LAYOUTS` contains 44.1 kHz mono `mono.ac3`, 5.1 `surround.eac3` and `two.mka` with two AC-3 tracks. Check channel mapping, duration, decoded content, trim, fade, gain, normalization and cancellation against independent PCM.
* `KOMA_TEST_VIDEO_EXPORT` uses the [Wave 05 fixture matrix](#wave-05-video-export), including `cfr.mp4`, `vfr.mkv` and `bframes.mp4`. For the last command, point `KOMA_REPRO_FILE` at each one-second 25 fps fixture in turn. Use a VOB missing the final PTS and FLVs with and without a complete index. Repeat in default and forced software modes.

```powershell
& $testExe animation:: wic:: stills:: associations:: router:: collection:: playlists:: presets:: preview:: history:: diagnostics:: --nocapture
& $testExe additional_audio_variants_decode_and_seek offline_pcm_formats offline_pcm_layouts system_aac_editor_and_waveform --ignored --nocapture
& $testExe preview_seek_and_cancel rgb_filters_match_point_math --ignored --nocapture
& $testExe koma_short_video_drain_and_rewind --ignored --nocapture
```

### Packaged application

Use the [desktop procedure](#desktop-verification) with both the published 0.1.4 baseline and the candidate. Keep native-resolution captures at 100%, 110%, 125% and 150% interface scale, including narrow windows, keyboard focus and scrolling. Require an independent review. Diagnostic panel hooks can help with captures. Also exercise the actual controls.

| Area | Evidence to collect |
|---|---|
| Default Apps | In a disposable guest click both General and the manager button. Capture the actual foreground process and visible Settings page, including the fallback on unsupported Windows builds. A successful launch return cannot establish the destination. Check refresh on return, a competing handler, MP4, unknown results, JPEG aliases, partial selection, filtered actions, repair and uninstall. Never automate Windows default choices. |
| Images | Compare [format fixtures](FORMATS.md) against independent dimensions, orientation, depth, alpha and pixels. Test missing codecs, invalid headers and oversized images. For GIF, WebP and APNG compare composited frame hashes, delays, loop counts and disposal. Exercise pause, steps, zoom, media switch and current-frame export. |
| Video | Check the last displayed VOB frame, FLV paused and repeated seeks, nonzero starts, long GOP, reordered frames, VFR and EOF. Scrub above the timeline during playback, leave and switch media. Require correct timestamps, cancellation and no playback seek. Compare three PNG modes and run the original [Main 10 checks](COLOR_PIPELINE.md#application-checks). Compare export sharpening before lossy encoding. |
| Collections | Use multi-file CLI, dialog and drop across folders. Sort, filter and reorder around the active item. Exercise duplicate occurrences, missing files, relative and Unicode M3U entries, remote references, HLS rejection, export collisions and source preservation. Reopen authored lists in a second process. |
| Editing and history | Restart after saving, renaming and updating image and video presets. Check paste, incompatible ranges, undo, delete and import. Exercise all resume choices including cancellation, replacement, near-start, completion, disabled history and existing automatic profiles. |
| Privacy and reliability | Generate, refresh and copy diagnostics using synthetic path and tag markers. Confirm they never appear in the report. Compare source hashes after edits, failed saves and cancellation. Check process exit during preview and cross-mode switches, including the [targeted resource checks](PERFORMANCE.md#015-targeted-checks). |

### Upgrade from the public 0.1.4 client

Repeat the [installer and offline cases](#desktop-patch-014). In Windows PowerShell run `packaging/windows/tests/patch-compat.ps1 -Portable $zip014 -Candidate $signed015` against the original published ZIP and each signed candidate directory. Require the previous helper to reject an altered signature. Follow the [release controls](RELEASING.md) for independent attestation and authentication at each stage.

In a clean guest use the installed public 0.1.4 client and the anonymous public feed. Retain the authenticated setup hash and ready-state capture. Exercise unsaved changes, active export and cancellation before a safe **Update and Restart**. Record process identities through finalization and require exactly one automatic relaunch of installed 0.1.5. Compare history, preferences, presets, shortcuts, association selections, handler registrations, effective defaults and media hashes. Repeat from a separate 0.1.4 installation with ordinary exit and require zero relaunches. Keep laboratory results separate.

## Wave 06 hardening

Run the locked suite and the Python regressions from the root with a disposable absolute `KOMA_HOME`. In the staged Windows shell use the [performance procedure](PERFORMANCE.md#wave-06-admission-and-frame-coverage) for release observations. Keep the [Wave 05 fixture matrix](#wave-05-video-export), real device and [profile restart checks](#wave-04-profiles). Use separate output folders for each run.

```powershell
python -B -m unittest discover -s scripts
python -B scripts/check_preferences.py target/new-restart target/wave011/video/seek.mkv target/wave03/fixtures/audio/01.flac
python -B scripts/check_video_controls.py target/wave02/multitrack target/new-sw.log
python -B scripts/check_video_controls.py target/wave02/multitrack target/new-hw.log --hardware
```

On disposable copies, open the batch panel before and after a scan, check its count, start work and request window close during progress. Require the window to stay open until cancellation drains. Compare all inputs, published files and residual stages. Use tiny truncated QOI and binary Netpbm controls alongside valid boundary files. Exercise native cancellation during previous lease teardown and output reservations across navigation. Keep delayed driver simulations separate from physical faults.

## Wave 05 video export

Use [the video export guide](VIDEO_EXPORT.md) and [verification record](WAVE-05.md). Enter the staged Windows shell and use a fresh directory. Set `$testExe` to the prebuilt test executable reported by the locked suite. Run generation under BuildMgr on this workstation. The independent checks below run directly.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr\buildmgr.exe'
. ./scripts/enter_msvc.ps1 target/wave011
$python = python -c "import sys; print(sys.executable)"
$env:KOMA_HOME = Join-Path $PWD 'target/new-wave05/profile'
$env:KOMA_TEST_VIDEO_EXPORT = Join-Path $PWD 'target/new-wave05/media'
& $mgr run --agent codex $python -B scripts/wave05_fixtures.py generate $env:KOMA_TEST_VIDEO_EXPORT
& $testExe quick_copy_cases detect_staged_encoders rgb_filters_match_point_math staged_advanced_cases --ignored --test-threads=1 --nocapture
$dir = $env:KOMA_TEST_VIDEO_EXPORT
python -B scripts/wave05_fixtures.py check "$dir/copy.mp4" "$dir/Копия [1–3].mp4" --copy --start 1 --end 3
python -B scripts/wave05_fixtures.py check "$dir/vfr.mkv" "$dir/remux.mkv" --copy --audio 1 --sub 1 --chapters 2
python -B scripts/wave05_fixtures.py check "$dir/vfr.mkv" "$dir/out-vfr-soft.mp4" --start .5 --end 2.5 --audio 1 --sub 1
python -B scripts/wave05_fixtures.py check "$dir/cfr.mp4" "$dir/out-replace.mp4" --start .5 --end 2.5 --audio replace --sub external
```

The ignored cases target the staged CLI with OpenH264 and VP9. The Python checker uses track ordinals starting at zero for the generated sources. The application maps absolute container stream indices. The checker buffers thumbnails and PCM only for these four-second fixtures. Compare frame identities, presentation spacing, decode order, stream and color tags, duration, audio bursts, clipped subtitle text and source hashes. Quick must also match selected compressed packet hashes. Use a matching `--transform` reference on unrotated input for geometry. Check burn-in separately by comparing caption regions at cue boundaries.

Run the release application directly with a fresh absolute KOMA_HOME and disposable media. Open Ctrl+E at normal and narrow sizes. Exercise a rejected cut, a full copy and an Advanced trim. Hide progress, switch files and change edits. Verify that the result still matches the submitted input and edits. Cancel during processing and close with a job active. Check for child exit, stale progress, leftover stages and changed input hashes. Exercise racing destination creation, changed sources, exchanged stages and write failure on disposable copies only. Repeat the [original Main 10 application captures](COLOR_PIPELINE.md#application-checks) separately.

## Wave 02 application checks

Use [the Wave 02 verification record](WAVE-02.md) for historical results, [color verification](COLOR_PIPELINE.md) for the capture contract and [performance](PERFORMANCE.md) for paired startup runs, sustained playback and decoder throughput. The [Wave 01.4](WAVE-01.4.md), [Wave 01.3](WAVE-01.3.md), [Wave 01.2](WAVE-01.2.md) and [Wave 01.1](WAVE-01.1.md) reports and Wave 01 results below are historical. For current Windows release features see [desktop maintenance](#desktop-maintenance-015).

### Linux hardware and clipboard

Use the Linux test binary printed by the locked build. The media runner forwards an explicit `KOMA_VAAPI_DEVICE` to hardware invocations only. Test auto-discovery separately. With an invalid node, exercise software fallback in the app. A successful hardware assertion requires transferred frames. Check the process exit code after the last PNG was saved. For H.264, include the full seek fixture and both short-audio tails. On the Mesa D3D12 VA bridge set `LIBVA_DRIVER_NAME=d3d12` to select the serialized codec path. See the [WSLg evidence and limitations](WAVE-01.3.md#linux-abi-hardware-and-shutdown).

Run the two ignored clipboard tests in an isolated compositor session with wl-clipboard. They replace clipboard contents. Passing those tests alone says nothing about Slint's choice of window backend.

### Windows reproduction

Use the [MSVC prefix](../BUILDING.md) and a usable accelerated desktop. The pinned Windows FFmpeg is an LGPL build without libx265. Generate the fixture in WSL using a separate FFmpeg with libx265 and ffprobe. Use fresh output filenames. Run from the repository root. Start a clean PowerShell session with no KOMA_* overrides.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr\buildmgr.exe'
. ./scripts/enter_msvc.ps1 target/msvc
cargo fmt --all -- --check
& $mgr run --agent codex cargo check --locked --all-targets
& $mgr run --agent codex cargo test --locked
& $mgr run --agent codex cargo clippy --locked --all-targets -- -D warnings
& $mgr run --agent codex cargo build --locked --release
python -B -m unittest discover -s scripts -p 'test_*.py'
```

Stop on a nonzero result and inspect diagnostics. Cargo 1.100.1 here writes generated bindings under `target/{debug,release}/build/{media-player,ffmpeg-sys-next}/<hash>/out/`. Check the suffix on the log constructor, struct layouts, pointer constness and the DLL names. Windows MSVC uses an 8 MiB main thread stack reserve with default commit. Use dumpbin /headers to check that an old binary has not been reused.

```powershell
$dir = Join-Path $PWD 'target/wave011'
New-Item -ItemType Directory -Force $dir | Out-Null
& $mgr run --agent codex wsl.exe -- python3 scripts/color_fixture.py target/wave011/fixture.mkv
$env:KOMA_REPRO_FILE = Join-Path $dir 'fixture.mkv'
$env:KOMA_WIN = '800x600'
$env:KOMA_DUMP_FRAME = '0'
$env:KOMA_NO_CLIPBOARD = '1'
$env:RUST_LOG = 'info'
foreach ($mode in 'sw','hw') {
    $env:KOMA_DECODER_SW = if ($mode -eq 'sw') { '1' } else { $null }
    $env:KOMA_DUMP = Join-Path $dir "$mode.png"
    & ./target/release/media-player.exe $env:KOMA_REPRO_FILE
    if ($LASTEXITCODE) { throw "Launch failed for $mode" }
    python scripts/check_main10.py $env:KOMA_DUMP
    if ($LASTEXITCODE) { throw "Capture failed for $mode" }
}
$env:KOMA_DUMP = $null
```

Check the log for actual `backend="software" output_format=yuv420p10le` or `backend="d3d11va" output_format=p010le` fields. Missing hardware is a separate outcome. The hardware assertion in `koma_main10_session` fails if fallback occurs. Use a fresh name per capture. F12 reads the current decoded frame. Press twice and run `python scripts/check_main10.py --snapshot PATH1 PATH2`. KOMA_NO_CLIPBOARD skips writing to the system clipboard during F12 tests. KOMA_SHOT=N counts successful video renders from 1. KOMA_SHOT_PATH specifies a PPM file. KOMA_DUMP_FRAME=N skips N successful media renders before PNG capture. KOMA_DUMP_UI_FRAME uses AfterRendering with KOMA_DUMP_UI. Use only one auto-exit capture per run.

### Windows performance checks

Record the release executable and fixture hashes before each comparison. Finish builds and stress runs before launching the prebuilt release. Keep instrumented diagnostic builds separate. Retain every launch, rejected pair and failed preflight with the CPU samples and actual decoder. Use Rust `main` to first media `AfterRendering` for startup. Report process creation to matching client pixels separately. The [hidden first draw](ARCHITECTURE.md#windows-startup-boundaries) can finish before the window appears.

For each 60 fps fixture, verify both software YUV420P and D3D11VA NV12 on the final release. Check changed timestamps, repeated draws, drop reasons and queue depths over the uninterrupted media-clock interval [2, 62) seconds. Report median, p95 and maximum absolute PTS–clock difference. Keep physical presentation and audible sync separate from internal timestamps.

### Keyboard seek after startup

Use the 12 s seek fixture described below in the staged Windows shell. Keep the pointer away from controls so the HUD can hide. The [desktop check](../scripts/check_seek_keys.py) sends Right and Left after 4.5 s, first paused and then in a separate playing session. Use fresh log paths.

```powershell
python -B scripts/check_seek_keys.py target/paused.log target/wave011/video/seek.mkv
python -B scripts/check_seek_keys.py target/playing.log target/wave011/video/seek.mkv --playing
```

Each generation's first draw must follow the prior playback clock by the requested ±5 s within 200 ms for key delivery and frame quantization. The clock must remain stationary between the two paused seeks and advance during the playing test. The test allows time for auto-hide. It cannot verify cursor placement or control visibility directly.

### Video controls and variable frame rate

Use a fresh output directory. Generate the 20 s fixture inside WSL with FFmpeg, libx264 and ffprobe. The generator limits encoding to two video workers. Run each desktop check on the prebuilt release in the staged Windows shell. The commands below assume the default WSL distribution has those tools.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr/buildmgr.exe'
. ./scripts/enter_msvc.ps1 target/wave011
& $mgr run --agent codex wsl.exe -- python3 -B scripts/video_controls_fixture.py target/new-controls
python -B scripts/check_video_controls.py target/new-controls target/new-controls/sw.log
python -B scripts/check_video_controls.py target/new-controls target/new-controls/hw.log --hardware
```

The [fixture](../scripts/video_controls_fixture.py) has reordered H.264 frames separated by 40 or 80 ms, four chapters, two audio streams, two embedded subtitle tracks and a language-suffixed sidecar. The [desktop check](../scripts/check_video_controls.py) compares paused steps around the 5 s keyframe against decoded timestamps from ffprobe. It checks clock progression on resume, three returns to A and actual software YUV420P or D3D11VA NV12 decoding.

For the short-packet regression, use the staged FFmpeg with libopus. With the manager on this workstation run `& $mgr run --agent codex ffmpeg -v error -n -nostdin -i target/wave011/video/seek.mkv -map 0:v:0 -map 0:a:0 -c:v copy -c:a libopus -frame_duration 2.5 -threads 1 target/new-controls/short.mkv`. Point KOMA_REPRO_FILE at the result and run `TEST_EXE koma_paused_short_packets --ignored --nocapture` with and without KOMA_DECODER_SW=1. The test seeks to seven seconds with +2,000 ms audio delay and caps consumption at 125 ms of media.

Use the multitrack clip for these additional checks. Report each exercised path separately.

- While paused and playing, cycle A through Off, stereo and delayed 44.1 kHz mono. Switch rapidly, then open a different file during a switch. Check position, pause intent, edits and the active stream in I. Verify U selects embedded French and the external sidecar and S changes display mode. Check signed offsets, direct entry, reset, seek, loop and rate changes. Confirm Off clears the subtitle.
- Check G and Ctrl+PageUp/PageDown against the chapter table. Compare D with the logged clock and queue counters, then close it and measure paused idle. Drag the timeline rapidly and check for one committed seek per release.
- Apply rotation and reflection, then resize and cancel a crop. Check that the previous crop survives. Apply another crop, change orientation, zoom and pan. Verify the adjusted F12 and source Shift+F12 PNG dimensions and marker orientation. Use `KOMA_NO_CLIPBOARD=1` during automation. Keep captures and fixtures outside Git.
- Check 0.25×, 1× and 4× on audio-backed and silent media. Include paused speed changes, pitch enabled and disabled, short audio tails and playback after EOF. Verify the clock against elapsed time away from startup, transitions and buffering. Signal tests cannot establish audible quality for every input.

For app-only visual evidence set `KOMA_DUMP_UI` to a new PNG path, `KOMA_DUMP_UI_FRAME=10` and `KOMA_PANEL` to one of `stats`, `chapters`, `settings`, `info`, `video_geo`, `video_crop` or `video_color`. Use a clip with chapters for that list. Check the resulting PNG for a fully visible panel before retaining it. Inspect upright ASS positioning over zoom, crop and reflection and check Plain Text and Off while paused. Keep diagnostic capture out of timing runs.

### Additional media checks

Use a prebuilt test executable from the same locked test run and set KOMA_REPRO_FILE to the absolute fixture path. Run each name with `TEST_EXE NAME --ignored --nocapture`. Confirm exactly one test executed. If compilation is needed, use `& $mgr run --agent codex cargo test --locked NAME -- --ignored --nocapture` on this workstation.

- Run koma_decoder_monotonic, koma_main10_session and koma_repro_pipeline in both modes. Remove KOMA_DECODER_SW for hardware. The short clip exercises EOF without a seek.
- For a seek, generate a 12 s 640×360 testsrc2 clip at 24 fps with libx264, GOP 96, two or three B frames, AAC 48 kHz and an embedded SubRip cue spanning 0–10 s. Repeat koma_repro_pipeline with KOMA_REPRO_NOSEEK absent. The harness seeks to 7 s after 2 s and requires short clips to drain. Run snapshot_first_frame on this detailed clip for crop, rotation and PNG size.
- Generate FLAC, MP3, Vorbis Ogg and AAC M4A from a 12 s stereo 48 kHz sine. Set KOMA_TEST_AUDIO_DIR and run real_formats_decode_and_seek. The checked-in 472-byte tests/fixtures/cover.flac contains 100 ms of silence and one 16×16 test pattern. The cover test runs unconditionally.
- Use disposable media for PageDown/PageUp switching, F11, resize, Space, arrow seeks, rapid F12 and teardown. Check the content of subtitle captures. Check the first new frame after seek against the target, including backward and paused seeks. Log distinct PTS with `RUST_LOG=info,koma_frame=trace`. Compare KOMA_VIDEO_EDITS=br=0.7,sat=0.5,sharp=0.2 with neutral and KOMA_PANEL=video_color. Repeat image navigation with KOMA_NAV=12, KOMA_NAV_MS=400 and KOMA_NAV_EXIT=1. KOMA_MAX_TEX=256 forces tiling on a 1280×720 image.

### Regression cases

The [fixture runner](../scripts/media_regression.py) builds disposable media and invokes the prebuilt test executable. In WSL use FFmpeg with x264, x265, MP3 and Vorbis encoders and ffprobe on PATH. Use a new directory. In the staged Windows shell take the executable path from the latest successful `cargo test --locked` output. Omit `--hardware` for software-only coverage. The hardware pass requires actual Main 10 transfers. Keep the two interactive Wayland clipboard tests separate.

```powershell
& $mgr run --agent codex wsl.exe -- python3 scripts/media_regression.py generate target/new-cases
python scripts/media_regression.py run target/new-cases $testExe --hardware
```

- Check the 15 s and 30 s clips with only one second of AAC. The session must deliver all 360 and 720 video frames respectively and reach EOF. Separately run the 30 s clip in the player and observe clock progression past the end of the audio.
- Apply a crop, hold Compare, press R and release Compare. The crop and undo history must survive. The ordinary suite exercises this sequence and checks direct save, Save As, collisions, undo and a changed source on disposable Unicode paths.
- On the 12 s H.264/AAC/SubRip fixture above, run the ignored `koma_seek_generations` test in both modes. Repeat with a nonzero start. It fills paused queues, submits 17 seeks, then checks drain at 7, 2.5 and 11.5 s. PCM duration tolerance is 80 ms. Check actual first displayed PTS, cue visibility and device output independently. With a paused session, seek near EOF and back, resume, switch tracks and close.
- Check the ordinary suite for late or cancelled device opens, ten failed transfers with software replay, stale EOF, paused ring drain and speed changes. Simulated failures cover control flow. Require real transfers and separate [underlay and F12 checks](COLOR_PIPELINE.md) for hardware acceptance.
- Check `device_loss_at_eof_replays_only_the_missing_tail` for exactly one copy of each frame after partial success. Check quantized audio timestamps and late replacements across a long VFR interval. Measure continuous playback separately from pause, seek and EOF recovery.
- Exercise a staged file exchanged after sync, a Windows sharing violation, cancellation before batch publication and edits during a pending rename or trash operation. Check both file contents and session state. Keep device-loss simulation, OS file-operation probes and interactive application coverage separate.
- Use disposable copies with recorded hashes. Bake a same-size flip, rotate and resize, force tiling, undo and redo, then compare exported pixels. Exercise Cancel, Save As and Discard on navigation and close. Delay a selection, request Delete, Rename or Save and verify the prior file remains unchanged. Test a changed source, unsupported direct-save suffix, existing output, duplicate batch stems, two F12 presses and write failure. Inspect source hashes, final names, decodability, temporary files and trash restoration metadata against the [publication rules](DESIGN.md#image-revisions-and-file-publication).

## Wave 01 evidence

Baseline on 2026-12-20, branch `dev`, HEAD `13b6302eb39e1620eedcbfcc29f15df7588b1c85`. Initial status had only untracked `ROADMAP.md` and `archive.zip`. Three reviewers worked in read-only batches covering groups 02–06, 07–10, 11–14 and documentation inventory. The coordinator covered build, fixtures, integration and documentation. After contract review the color reviewer changed only snapshot.rs. The coordinator owned video_pass.rs throughout.

- Windows 11 Pro 10.0.26300, NVIDIA GeForce GTX 1660 SUPER, driver 32.0.16.1088. rustc 1.100.1 (20ddd0171), LLVM 23.1.5, Cargo 1.100.1 (3acc79c0c), only the Windows MSVC x86-64 target installed. Locked ffmpeg-sys-next 9.1.1. No configured FFMPEG_DIR, LIBPLACEBO_DIR or LIBASS_DIR, no default MSYS2 or vcpkg prefix, no pkg-config in PATH.
- WSL2 Ubuntu 24.04, libplacebo 6.338.2, libass 0.17.1, libavcodec 60.31.102, libavformat 60.16.100, libavutil 58.29.100, libswscale 7.5.100. No WSL Cargo in PATH. FFmpeg and ffprobe 6.1.1-3ubuntu5 were unpacked to a temporary directory after matching Ubuntu's package SHA-256. No system installation.
- [Native contract](DESIGN.md) checked against installed headers and the script's pinned upstream sources. Windows generated binding compatibility remains unverified.

### Commands and results

| Command | Outcome |
| --- | --- |
| `git status --short --branch`, `git rev-parse HEAD`, `rustc -Vv`, `cargo -V`, `cargo metadata --locked --no-deps --format-version 1` | Exit 0 |
| `cargo check --locked` | Exit 101 during ffmpeg-sys-next discovery. FFMPEG_DIR unset, vcpkg found no FFmpeg, pkg-config executable missing. BuildMgr queue 0.017 s, admission 3.892 s, runtime 2334.78 s. Koma code was never type-checked. |
| `cargo test --locked` | Not run. The same mandatory Windows FFmpeg build script blocks test compilation. |
| `cargo clippy --locked --all-targets -- -D warnings` | Exit 101, same missing FFmpeg error. BuildMgr queue 165.322 s, admission 2.291 s, runtime 6.96 s. Clippy never reached application code. |
| `cargo build --locked --release` and Koma GPU smoke | Not run. Missing native Windows development prefixes. |
| `git diff --check` and `rustfmt --edition 2024 --emit stdout` per changed Rust file | Exit 0. Parser checks only. |
| WSL `python3 -` calling installed libplacebo and libswscale via ctypes | Exit 0 for each calculation below |
| `python3 scripts/color_fixture.py NEW_FILE.mkv` and software decode | Exit 0. See the decode comparison below. |
| Native reference probe below | First build exit 0. BuildMgr queue 1476.485 s, admission 2.457 s, runtime 4.15 s. First run exit 2. GLES rejected host-readable texture creation. Switched to an EGL pbuffer and direct FBO readback. Rebuild exit 0, queue 528.568 s, admission 0.769 s, runtime 34.18 s. Both final executions exited 0. |

No successful Koma launch means no before/after startup, idle, frame pacing, resident memory, screenshot or audio measurements. No app performance claim follows from a standalone probe.

## Original build and verification

From the repository on this Windows workstation, use balanced BuildMgr. Set up compatible native headers and libraries using [BUILDING.md](../BUILDING.md) first.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr/buildmgr.exe'
& $mgr run --agent codex cargo check --locked
& $mgr run --agent codex cargo test --locked
& $mgr run --agent codex cargo clippy --locked --all-targets -- -D warnings
& $mgr run --agent codex cargo build --locked --release
```

On native Linux run the Cargo commands directly. Inspect `target/.../build/media-player-*/out/{placebo,libass}_bindings.rs` and `ffmpeg-sys-next-*/out/bindings.rs` before adjusting FFI. Check both header versions and loaded library versions. On this host prefix local WSL compilation with BuildMgr too.

## Color reproduction

The measured baseline isolates the defect with the old renderer's inferred 16/16/0 UNORM encoding. WSL libplacebo `pl_color_repr_decode` was evaluated on nonlinear BT.709 limited-range triples divided by 65535. Clamp the transformed values to [0,1] and round to bytes. With explicit 16/10/0 the normalization multiplier was 64. With 16/10/6 and each P010 word shifted left six, it was 1.

| Planar Y, Cb, Cr | Baseline RGB | Corrected planar and P010 RGB | Independent BT.709 reference |
| --- | --- | --- | --- |
| 64, 512, 512 | 0, 76, 0 | 0, 0, 0 | 0, 0, 0 |
| 940, 512, 512 | 0, 80, 0 | 255, 255, 255 | 255, 255, 255 |
| 504, 512, 512 | 0, 78, 0 | 128, 128, 128 | 128, 128, 128 |
| 324, 360, 800 | 0, 76, 0 | 205, 45, 0 | 205, 45, 0 |

For the reference, use Y′ = (Y − 64)/876, Cb′ = (Cb − 512)/896 and Cr′ = (Cr − 512)/896. R′ = Y′ + 1.5748 Cr′, B′ = Y′ + 1.8556 Cb′ and G′ = (Y′ − 0.2126 R′ − 0.0722 B′)/0.7152. Clamp before rounding. This isolates matrix and normalization. It does not model a display profile.

The native swscale check converted a 16×8 YUV444P patch (100, 90, 190) with 32-byte input pitch to RGBA. Defaults and limited 601 both yielded (197, 62, 21). Explicit limited 709 yielded (209, 73, 18), full 709 yielded (198, 78, 29). All channels were within two codes. The Rust snapshot tests repeat this experiment and cover reversed RGB rows and odd P010 crops.

### Repeatable artifacts

`scripts/color_fixture.py` requires Python 3 and FFmpeg CLI with libx265 and ffprobe. Use a new destination. The script generates 48 frames of 256×192 Main 10 HEVC, verifies tags and checks first-frame patch centers within two ten-bit codes. It sets left chroma, limited BT.709 matrix, BT.709 primaries and sRGB transfer to isolate the conversion.

```sh
python3 scripts/color_fixture.py /tmp/koma-709.mkv
ffmpeg -v error -threads 1 -i /tmp/koma-709.mkv -f null -
```

The local trial artifact is `target/wave01/koma-709-main10.mkv` (ignored build output). `ffprobe -count_frames` exited 0 with 48 frames. Recreate it with the generator after cleaning. Container bytes can vary across encodes. The original 256×128 trial failed CUDA setup because the decoder requires at least 144 lines. The final 256×192 fixture passed ffprobe tags. First-frame luma at the four centers was 64, 941, 504 and 324. Chroma matched the requested codes. On the same WSL host, run the following against a new fixture with fresh output paths.

```sh
ffmpeg -v error -n -threads 1 -filter_threads 1 -i /tmp/koma-709.mkv -vf format=p010le -f rawvideo /tmp/koma-sw.raw
ffmpeg -v error -n -threads 1 -filter_threads 1 -hwaccel cuda -hwaccel_output_format cuda -i /tmp/koma-709.mkv -vf hwdownload,format=p010le -f rawvideo /tmp/koma-cuda.raw
cmp /tmp/koma-sw.raw /tmp/koma-cuda.raw
```

Measured using the same options with `pipe:1` and Python byte comparison. Software and CUDA exited 0 with identical 7,077,888 bytes each (48 frames). VA-API with `-hwaccel vaapi -hwaccel_device /dev/dri/renderD128 -hwaccel_output_format vaapi` initially exited 251 without a driver. A temporary copy of Ubuntu mesa-va-drivers 25.2.8-0ubuntu0.24.04.5, matched against the package digest and linked to installed libgallium, enabled the d3d12 driver. With `LIBVA_DRIVERS_PATH` pointing to that temporary dri directory, `LIBVA_DRIVER_NAME=d3d12 GALLIUM_DRIVER=d3d12 MESA_D3D12_DEFAULT_ADAPTER_NAME=NVIDIA LD_LIBRARY_PATH=/usr/lib/wsl/lib`, VA-API exited 0 and matched all software bytes. Mesa warned it failed to retrieve device information, but verbose FFmpeg reported VA-API 1.20 on the GTX 1660 SUPER. After hwdownload, showinfo confirmed P010LE, left chroma, TV range, BT.709 matrix and primaries, and sRGB transfer. Software `scale=in_color_matrix=bt709:in_range=tv,format=rgb24` returned (0,0,0), (253,253,253), (126,126,126), (202,44,0) at first-frame centers. These FFmpeg results are independent of Koma's own hardware negotiation, copy and rendering paths. Native D3D11VA remains untested.

The optional C probe constructs AVFrames directly, runs libplacebo on an EGL pbuffer and samples the centers of four patches. It isolates the old planar bit setting and P010 byte step, then uses the native descriptor mapper as a reference. It checks swscale independently. It does not load Koma or decode hardware frames. The probe allows software GL explicitly. Koma disables software GL.

```powershell
& $mgr run --agent codex wsl.exe -d TsundokuPhase33B -- gcc -std=c11 -O1 -Wall -Wextra scripts/color_probe.c -o /var/tmp/koma-color-probe -lplacebo -lavcodec -lavformat -lavutil -lswscale -lEGL -lGLESv2 -lm
wsl.exe -d TsundokuPhase33B -- env EGL_PLATFORM=surfaceless LP_NUM_THREADS=1 /var/tmp/koma-color-probe
wsl.exe -d TsundokuPhase33B -- env EGL_PLATFORM=x11 GALLIUM_DRIVER=d3d12 MESA_D3D12_DEFAULT_ADAPTER_NAME=NVIDIA LD_LIBRARY_PATH=/usr/lib/wsl/lib LP_NUM_THREADS=1 /var/tmp/koma-color-probe
```

### Offscreen results

Maximum absolute RGB error across the four patch centers, in eight-bit codes. The legacy column reproduces the relevant upload settings in C. The reference column uses libplacebo's native AVFrame mapper. No ICC, tone mapping, user hooks, correction passes or subtitles were involved. The tolerance was three codes to allow rounding and dither.

| Input | Legacy → reference texture formats | NVIDIA GLES 3.1 legacy → reference | llvmpipe GLES 3.2 legacy → reference |
| --- | --- | --- | --- |
| YUV420P10LE | R16 × 3 → R16 × 3 | 255 → 1 | 255 → 1 |
| P010LE | R16 + R16 → R16 + RG16 | 230 → 1 | 230 → 1 |
| NV12 control | R8 + RG8 → R8 + RG8 | 0 → 0 | 1 → 1 |

The NVIDIA run used Mesa 25.2.8 over WSL D3D12. EGL warned that DRI3 was unavailable. GL_RENDERER identified D3D12 (NVIDIA GeForce GTX 1660 SUPER). Software GL used llvmpipe LLVM 20.1.2. Legacy planar white was (0,80,0) on both, corrected white (255,255,255). Default swscale's maximum error fell from 16 to 3 with explicit coefficients in all three formats. The NV12 control shows that incomplete upload metadata alone did not establish a visible NV12 defect on this host. These probes cannot verify Koma's Rust bindings or its Slint framebuffer.

## Original Wave 01 application acceptance checklist

The historical timing goals and sample counts below apply to the original audit. Use [the current performance protocol](PERFORMANCE.md) for Wave 02.

1. Set `KOMA_REPRO_FILE` to the generated clip. Run `cargo test --locked koma_decoder_monotonic -- --ignored --nocapture` with `KOMA_DECODER_SW=1`, then with that variable removed. This override now applies to the app and the three decoder tests. Confirm actual decoder, surface type, transferred format and side data. Run `koma_repro_pipeline` and `snapshot_first_frame` as separate ignored tests. The snapshot test expects a detailed file with a large PNG, so use a non-uniform sample for that test.
2. Start the app with the same clip and a clean, neutral configuration. Disable ICC, custom hooks and corrections. `KOMA_SHOT=N` defaults to `koma-shot-N.ppm` in the system temporary directory. Use a free path. Sample patch interiors at native scale and compare against the table with a three-code per-channel tolerance for output quantization and dither. Measure raw PNG separately. Record actual metadata and inspect chroma edges with left and centered variants. Do not equate constant-patch results with spatial alignment.
3. Repeat with compare held, non-neutral edits, ICC and known HDR metadata separately. Use an independently color-managed reference for each transfer and tone map. Test BT.601 SD, untagged HD, full range, odd dimensions, padded and reversed rows, NV21, P016 and RGB. Check GL state before and after the underlay, including failed uploads.
4. Record cold and warm runs separately on the same host, build profile, driver, clip and window size. With `RUST_LOG=info`, collect at least ten runs and report median and p95. `src/prof.rs` measures main entry to first AfterRendering. Record first presented media and audible output separately. Startup targets are 15–25 ms for photos/audio and 35–50 ms for video. Measure 60 seconds of idle CPU, wakeups and resident memory after background work settles, paused and empty. Compare to the same HEAD baseline with identical instrumentation.
5. Exercise the [audit cases](ROADMAP.md) on disposable copies. Report each platform and backend separately, including VA-API, D3D11VA, native Windows, Wayland and X11.

## Wave 03 media checks

Use a fresh disposable directory per generation. Run generation under BuildMgr on the Windows workstation, with the staged environment active. Use the actual Python executable under the manager. Run independent checks and prebuilt test binaries directly.

```text
python -B scripts/wave03_fixtures.py generate target/wave03/fixtures
python -B scripts/wave03_fixtures.py codecs target/wave03/codecs
python -B scripts/wave03_fixtures.py check target/wave03/fixtures
python -B scripts/wave03_fixtures.py check rotated.png --size 359x641 --reference target/wave03/fixtures/images/alpha.png --transform transpose=clock
```

Use the prebuilt test executable reported by Cargo. Set KOMA_TEST_AUDIO_DIR to the generated fixtures/audio directory and pass `real_formats_decode_and_seek music_output_switch_real_device export_all_advertised_formats --ignored --nocapture --test-threads=1`. The output test requires CPAL hardware or a virtual endpoint. It selects a device, then exercises default fallback with an invalid ID. Keep physical disconnect separate. The export test independently decodes each available format. Waveform and edit checks use synthetic PCM and temporary files. Leave real clipboard mutations to isolated sessions.

Use KOMA_EDIT=rot90 and KOMA_EXPORT=rotated.png:png:90 with alpha.png. Compare the independent decode to the transposed reference. Test unchanged RGBA16 against all reference bytes. Compare KOMA_DUMP_FRAME=0 underlay RGB with CPU export at a one-to-one viewport, with and without KOMA_MAX_TEX=256. Compare opaque sources separately from alpha composition. Report maximum and mean absolute channel error. KOMA_DUMP_UI captures the composed window and is unsuitable for numeric pixel comparisons.

For file safety, try navigation and close after a rotation or music edit. Cancel must retain edits. Discard must leave the source byte-identical. Use a malformed neighbor to test restoration, and verify pending rename and overwrite commands cannot transfer to the restored source. Keep all destructive actions on disposable copies.

## Wave 04 profiles

Run the new [restart harness](../scripts/check_preferences.py) directly in the staged Windows environment against the prebuilt release. Use fresh output paths. The harness copies a 12-second or longer seekable video and the 16-second FLAC from Wave 03. It creates a private KOMA_HOME and uses only its own application windows.

```powershell
python -B scripts/check_preferences.py target/new-restart target/wave011/video/seek.mkv target/wave03/fixtures/audio/01.flac
```

Check its results.json and individual logs for migration on an actual shortcut command, the saved logical window size, positions on pause and reopen, rejection after same-path replacement, and read-only recovery. For other manual launches set KOMA_HOME to a fresh absolute directory. Both state and preferences are local JSON and may contain private information. Never point destructive tests at a personal profile. Startup, playback, seek and VFR scripts create an isolated profile for each process.

Run the locked test suite, including preferences, storage, shortcuts, window_state, history, equalizer, resources, player and image_pass. Include a normal music device open and a deliberately invalid stored ID. The latter exercises fallback without unplugging hardware. Test reset with a disposable profile. Use the same synthetic entries to check clear, disabled history and conflict messages. Compare changes against the [reference](CONFIGURATION.md).

## Wave 07 packages

Use [DISTRIBUTION.md](DISTRIBUTION.md) and [UPDATES.md](UPDATES.md). Run python -B -m unittest discover -s scripts. Compile packaging/windows/UpdateTests.cs with GitHub.cs, Trust.cs and SemVer.cs as in scripts/candidate.ps1. Compile Shell.cs with SHELL_TEST and Microsoft.CSharp to test the installed extension list against a unique temporary registry key. Never point tests at a real profile, registration or installation. Test-only offline helpers replace GitHub.cs with tests/Offline.cs, define UPDATE_TEST and embed a public key from tests/TestSigner.cs. Keep those helpers out of all packages. Use separate disposable roots and verify the installed hashes before and after each failure.

## Windows release gates

Run the locked checks, prebuilt fixtures and color probes in the staged environment. Run `python -B -m unittest discover -s scripts` and `./scripts/sign_update.ps1 -Action SelfTest`. Run the candidate workflow described in [distribution](DISTRIBUTION.md) and `python -B packaging/windows/tests/lifecycle.py SETUP FRESH_DIRECTORY`. This last test uses an isolated setup root. Verify prerequisites, missing runtime, delayed helper after uninstall, duplicate update, interrupted extraction, creation failure on restart, interrupted swaps, rollback, refusal of unrelated files and preservation at uninstall. Test SHELL_TEST only in its synthetic registry tree.

Production requires fresh Windows without developer tooling or private credentials. Obtain the previous published client anonymously, authenticate it independently, install and check Start Menu, Installed Apps, Explorer, Open With and consent for each category. Leave update preferences untouched. Exercise the [current upgrade procedure](#upgrade-from-the-public-014-client), playback, export and uninstall. Repeat negative authentication and downgrade cases with isolated lab keys. An offline feed cannot complete the production test. See [Wave 08](WAVE-08.md) for the historical RC exercise.

Test installer provenance with the [independent verifier](RELEASING.md#installer-provenance). Reject a different installer, tag, repository, workflow, self-hosted builder, commit or absent attestation. Record actual hosted verification separately. Test downloaded installers and subsequent updates with SmartScreen and Smart App Control unchanged. A local copy cannot establish internet-download behavior.

## Windows codec qualification

Run the system and reference builds in separate prefixes. Use `python -B scripts/check_system_video.py REF_TOOLS SYSTEM_TOOLS SHORT_FIXTURE ...` for timestamped synthetic AVC and HEVC fixtures. Compare every frame hash, dimensions, time base and stream tags. Check a long raw Annex B input separately by counting frames through EOF. Run scripts/check_video_controls.py with --system for the actual Media Foundation NV12 path. Run the existing media checks and the system_aac_editor_and_waveform ignored test on isolated audio fixtures. Keep separate results for reference D3D11VA and system CPU transfer. Inspect both codec registries in the extracted ZIP and repeat media tests in a clean Windows guest.

## Published Windows 0.1.1

The [protected tag build](https://github.com/Mai-kun/Koma/actions/runs/52358263682) used commit `501068c2f04374d55e321a91ea4b38a003dd8aaa` after the [same-commit rehearsal](https://github.com/Mai-kun/Koma/actions/runs/52350496035). The [public installer](https://github.com/Mai-kun/Koma/releases/tag/v0.1.1) has SHA-256 `983e7be0701a4ef18bbfa144125d18cca75fe68ce9cad6b1f4c64ba1b378fa5e`. Independent provenance verification passed before signing the update manifest, at draft and after anonymous download. All eight public assets matched the reviewed inputs including the detached signature and final checksum list.

Both original RC helpers discovered 0.1.1 on the live Preview feed. In a fresh Windows Sandbox, the installed RC2 client downloaded the verified installer automatically and upgraded after a normal close. Restart retained the volume, EQ preset, shortcut, five history entries, source hashes and 41 registered extensions. A fresh installed 0.1.1 profile selected daily automatic checks, download and installation on safe exit. Separate processes retained manual, notification-only and approval preferences.

The guest used the Microsoft VC++ x64 prerequisite and silent installation. The test invoked RC2’s own shell registration routine for all three categories. Windows Shell Open launched PNG, FLAC and MP4 in installed Koma before and after the upgrade. This check covers registration and opening. Windows still requires user consent to replace another default. Uninstall preserved the synthetic preferences, state and media. Interactive setup, changing protected defaults and physical hardware qualification remain separate checks.

## Published Windows Preview

Both protected Windows x64 tag builds passed the system-profile gates including 422 default Rust tests, 55 Python regressions and package assembly. The release manager verified GitHub Artifact Attestations on the hosted setup, draft and anonymous download against the approved workflow, tag, digest and full commit. Both release manifests carry production RSA signatures. Each release includes its own corresponding source, checksums and notices.

| Release | Commit | Setup SHA-256 |
|---|---|---|
| [RC1](https://github.com/Mai-kun/Koma/releases/tag/v0.1.1-rc.1) · [run](https://github.com/Mai-kun/Koma/actions/runs/52319272322) | a1016f694846400627e9eadf49ca08ca52636449 | 8ab4aeb2915299d2e8cd43a4e0046f65d819327cf65113c898591972921a55e5 |
| [RC2](https://github.com/Mai-kun/Koma/releases/tag/v0.1.1-rc.2) · [run](https://github.com/Mai-kun/Koma/actions/runs/52329419483) | f8e7712a8c9eb25783acbae304b060d32f903dd5 | 582e4e6199c764e5f3cda4de5ea3a681b1a2e7c399de501c8af957cdb0b6405d |

A fresh online Windows Sandbox used the Microsoft VC++ x64 prerequisite and downloaded RC1 directly from GitHub with no account, developer credentials or signing key. Windows showed an unknown-publisher warning. The installed client retained the defaults on a synthetic profile. On its first due check after RC2 publication, it fetched the exact attested installer and upgraded after a normal close. The next launch retained the volume, shortcut, EQ preset, five history entries, input hashes and associations. Windows Shell Open invoked installed Koma for PNG, FLAC and MP4 before and after the upgrade. Uninstall preserved the profile. This covers one Windows environment. Other default applications were not overwritten, and the test did not simulate user consent. The Windows Sandbox installation lacked HEVC in the separate offline qualification. See [codec limits](WINDOWS_CODECS.md).

## Installer presentation

Use the matching candidate from scripts/candidate.ps1 on an interactive Windows desktop. Compile packaging/windows/tests/Presentation.cs as a separate x64 console test using Framework64 v4.0.30319 csc, referencing System.Xaml.dll and the WPF subdirectory assemblies PresentationCore, PresentationFramework, WindowsBase, UIAutomationTypes and UIAutomationProvider. Use BuildMgr for compilation. Keep this runner outside the payload.

Run python -B packaging/windows/tests/presentation.py with the runner, setup, a fresh disposable output folder and the original published 0.1.1 setup as positional arguments for the 0.1.2 release. It loads the real assembly in an STA process per case, uses --test-root, operates native automation peers and saves actual WPF client captures. Run packaging/windows/tests/lifecycle.py separately on the setup and a fresh root. Check a normal process launch separately and compare shell integration only in an isolated guest. [Review the screenshots](DESIGN.md#windows-installer) before publishing. The DPI captures rasterize the controls at scaled resolutions and cannot certify a physical display transition.

The 0.1.3 compatibility check used the pinned 0.1.2 portable client. The [current test](#upgrade-from-the-public-014-client) pins the new predecessor.

## Published Windows 0.1.2

The [rehearsal](https://github.com/Mai-kun/Koma/actions/runs/52381069528) and [protected tag build](https://github.com/Mai-kun/Koma/actions/runs/52386895455) passed on `3498e4a01d73fae6e19813bd2b3b13c3dd5f0cfd`. The [published installer](https://github.com/Mai-kun/Koma/releases/tag/v0.1.2) SHA-256 is `b81ebe30780de8174e869c4d1f2fad7c0a5bbf9f0dd585becc4d76ed4c02ec28`. The hosted, draft and anonymous copies passed provenance and signed-manifest checks. The published 0.1.1 helper rejected a modified signature. All 19 setup lifecycle cases and the interactive test-root suite passed. Independent review accepted 22 hosted captures. Physical DPI transitions, screen readers and Windows 10 remain unverified.

An isolated Windows 11 Sandbox with Microsoft VC++ x64 installed 0.1.1 from an anonymous GitHub download. The application downloaded 0.1.2 itself, installed it silently on normal exit and retained the previous installation. The restarted client preserved the test preferences, five history entries, EQ preset, shortcut, 41 registered extensions and five source hashes. Windows Shell Open invoked installed Koma for PNG, FLAC and MP4 both times. Uninstall preserved preferences, state and media. These checks cover registration. The user still chooses defaults in Windows. Separate interactive launches of Internet-marked installers stopped at the Windows unknown-publisher prompt. No security prompt or default-app consent was automated.

## Desktop verification

On Windows run python -B scripts/check_windows_console.py against the extracted Koma.exe. Repeat with --settings and --media pointing to a disposable file. Use --baseline only for the historical console build. Check the PE subsystem, key launch events and child consoles. Verify redirected diagnostics, cancellation, safe exit and actual installed shortcuts in an isolated account.

With a separate absolute KOMA_HOME, use KOMA_PANEL=settings and KOMA_SETTINGS_PAGE=0 through 8 for General, Appearance, Images, Audio, Video, Shortcuts, History, Updates and About. Capture the compiled application window at native resolution. Review both frame modes, fullscreen, narrow rows, empty actions, playback, image tools and keyboard focus. Change scale through Appearance and restart without the panel. Inspect 100%, 125%, 150% and 200% monitor scaling where available and record any simulated scale separately. Check the larger Settings and empty-state sizes independently of image zoom and crop.

## Desktop patch 0.1.4

Use the system prefix, isolated absolute KOMA_HOME and the [desktop procedure](#desktop-verification). Compare native General captures at ui_scale 0–3. Exercise KOMA_PANEL values trans, view, file, menu, speed, video_speed and video_geo on disposable media. Check the manager in a narrow window and verify search, category expansion, selection, refresh and keyboard dismissal. Test 0%, 50% and 100% on both media paths, including a separate process and the ignored music_output_switch_real_device test where supported.

Compile Shell.cs with SHELL_TEST and run on the package inventory. Run `python -B packaging/windows/tests/associations.py SETUP_EXE FRESH_DIRECTORY` and the full lifecycle suite. The temporary registry key used for simulation is isolated from live Windows defaults. Require a disposable Windows guest for effective-handler, competing-app and Explorer tests.

For offline restart, use a fresh TestSigner key for the lab manifest and compile a separate UPDATE_TEST helper with Offline.cs replacing GitHub.cs. Run packaging/windows/tests/restart.ps1 in PowerShell 7 with -PreviousSetup, -Helper, -Feed and a new -Out directory. Check for one new installed process on restart and zero for install. Verify modified files, open handles, cancellation and rollback. Never package a laboratory helper. A successful lab exercise cannot establish published-client delivery.

## Published Windows 0.1.3

The [rehearsal](https://github.com/Mai-kun/Koma/actions/runs/52423105756) and [protected tag build](https://github.com/Mai-kun/Koma/actions/runs/52426574263) passed on `0b1c0ee7aabd3a91c6a8dfcdd388243eb6a5abca`. The [published installer](https://github.com/Mai-kun/Koma/releases/tag/v0.1.3) SHA-256 is `38c5b8ea06d9d2b5083a9bb418339c84537ab38705094d83a75e599fcc9c5032`. The anonymous download matched the attested installer and authenticated manifest. The prior client rejected a changed signature. Independent review covered 39 application and 22 setup captures. The host ran at 96 DPI. Higher scales were simulated. Physical monitor transitions, assistive technology and Windows 10 remain unverified.

In Windows 11 Sandbox the installed public 0.1.2 client downloaded 0.1.3 automatically and installed it silently on normal exit. Preferences, five history entries, an EQ preset, a shortcut, 41 registered extensions and five source hashes survived. Shell Open launched installed Koma for PNG, FLAC and MP4, with a second check after an early process lookup failed. Windows still requires user consent to select defaults.

The installed application changed from console subsystem 3 to GUI subsystem 2. One instrumented Start Menu launch stayed alive after its window closed. With the observer waiting for process initialization and exit, all five launches exited normally without an observed console, including the scheduled update check. Uninstall removed both versions and owned registrations while leaving preferences, state and media unchanged.

## Published Windows 0.1.4

The [verification run](https://github.com/Mai-kun/Koma/actions/runs/52583524563), [rehearsal](https://github.com/Mai-kun/Koma/actions/runs/52583441887) and [protected tag build](https://github.com/Mai-kun/Koma/actions/runs/52595838868) passed on `d7805b7cfe07101e044123b325fa447e768e0bd1`. The [published setup](https://github.com/Mai-kun/Koma/releases/tag/v0.1.4) has SHA-256 `39f3ea2abb8c5bd602ed1ffb2b7c646f4373d5250259ae1e9c64cc9c9d73574f`. All eight anonymous downloads matched the draft. The [installer attestation](https://github.com/Mai-kun/Koma/attestations/88556964) verified at all three stages. The published 0.1.3 helper accepted the production manifest and installer and rejected an altered signature.

In Windows 11 Sandbox the installed public 0.1.3 client fetched the update from GitHub without credentials. It installed silently on normal exit, retained the predecessor and stayed closed. A new launch confirmed the saved volume, EQ preset, keyboard shortcut, five history entries, update policy and five unchanged media files. The Start menu and desktop shortcuts pointed to the installed executable. All 41 registrations remained and six additions stayed unselected. Windows reported Koma for 39 of the 41, including MP4, and two were unknown. Shell Open launched Koma for PNG, FLAC and MP4 before and after the upgrade. Uninstall preserved the profile and media. A competing MP4 default and human consent in Windows Settings remain unverified.

Independent review covered native captures of the hosted app at four interface scales and 22 installer views. Physical monitor transitions remain unverified. The original Main 10 test passed on both application paths with maximum channel error 1. Explicit restart produced one relaunch in the isolated 0.1.4 to test-only 0.1.5 exercise. The public upgrade exercised ordinary exit.
