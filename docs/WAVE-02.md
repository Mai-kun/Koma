# Wave 02 · Advanced video playback

## Decision

**Functional acceptance — PASS for the tested scope.** The player now steps by decoded timestamp, switches tracks asynchronously, applies signed delays and exposes chapters, live statistics and source capture. Crop drafts are reversible, edits stay in source coordinates, and the GPU color pass adds four controls. Independent review and real fixture runs led to corrections in seek buffering, caption layout and Linux driver lifetime. All mandatory Windows checks, the final fixture suites and the application interaction checks passed.

**Performance acceptance — outstanding.** Cached navigation missed 10 ms under load. Startup and sustained playback lacked sufficient admitted measurements. Wave 01 implementation correctness remains PASS. The owner explicitly allowed Wave 02 with the existing performance debt and unchanged targets. No controlled evidence establishes a new material regression or closes that debt.

**Recommendation.** Send the integrated release for architectural review. Proceed to the next functional wave only with separate authorization. Repeat the numerical gate during the dedicated performance and reliability wave. No Wave 01.5 or Wave 03 work was started.

This report covers dev from 71a0367 to production 32d0291 with separate documentation commits. The initial inventory precedes the final assignment and verification tables. The handoff adds the final Git revision, full commit history, exact invocation register, sanitized results and screenshots.

## Initial feature inventory

This is the pre-change baseline at `71a0367d97d8db9b790266c4c33f6849c3ad9b80` on dev. Status refers to the requested behavior as a whole. Verified subcases refer to prior evidence in docs/WAVE-01.4.md. Test names identify existing checks in the starting tree, without implying a new run. Rust paths below are relative to src, Slint paths to ui.

| ID and initial status | Existing path and entry point | Reproduction and prior checks | Change and acceptance criterion |
| --- | --- | --- | --- |
| 01 Architecture · implemented and verified for basic playback | router.rs, main.rs open_path, player.rs Player, media/video_dec.rs VideoSession, render/video_pass.rs VideoPass, video_tools.rs VideoEdits | Open mixed media. Prior desktop checks covered rapid changes and startup. | Reuse session ownership, seek serials, frame references and edit history. A late completion must never alter another file. |
| 02 Lifecycle · partial | Player::play_video, pause, resume, stop, VideoSession::take_error, main.rs report_video_error and track_ended. Open, Space, navigation | Try switching while paused and opening a failed track. Existing terminal_error_stops_both_workers_and_reports_only_once and shutdown tests cover worker errors. | Reconcile pause, opening, failure and EOF when adopting or replacing sessions. Reject stale work and preserve bounded shutdown. |
| 03 Seek · partial | hud.slint seek-to emits on click and drag. main.slint arrows, Player::seek, VideoSession::seek, VideoPass::on_seek | scripts/check_seek_keys.py already verified the live clock while playing and paused. koma_seek_generations covers seeks and timeline offsets. VFR and long-GOP scrubbing need coverage. | Keep one media-time seek path. Coalesce obsolete requests. Verify actual frame identity after rapid, paused, end and offset seeks. |
| 04 Step · broken for VFR | main.rs on_video_step, video_tools.rs step_target_us, VideoPass::begin_step. Comma, period, toolbar and context menu | With nonuniform PTS gaps a nominal frame interval can repeat or skip a frame. step_targets_are_saturating checks arithmetic only. | Choose actual neighbors in presentation order. Check first, last, keyframe boundaries and B-frames on both decoders, with silent pause and synchronized resume. |
| 05 Rate · implemented but insufficiently verified | on_video_set_speed and preserve-pitch control, Player::set_speed, audio/dsp.rs WsolaTimeStretch, audio/clock.rs, VideoPass::redraw_delay | Already 0.25–4×. speed_survives_reload_and_packet_boundaries, speed_proportional_and_dynamic_change and wall_delay_divides_by_speed exist. | Check output duration, pitch policy, clock and deadlines with and without audio across seeks, pause, loop and EOF. |
| 06 Loop and repeat · partial | main.rs video_tick and track_ended, router.rs RepeatMode, video point controls and HUD markers | Mark B before A, cross B, seek outside, reach EOF. test_loop_b_to_a_seeks_on_audio_stream covers audio only. | Define invalid or incomplete ranges. Verify restart, playlist modes and multiple A/B cycles on the actual clock with no stale generation. |
| 07 Audio tracks · partial | VideoOpenOptions.audio_pref, StreamInfo, main.rs VideoPrefs, settings.slint audio selector and reopen_video | Auto and container indices exist. No explicit disable. Synchronous reopen saves position without a pause contract. preroll_and_delayed_tracks_use_output_samples covers alignment. | Add Off, layout and disposition. Switch without blocking UI. Verify delayed, multichannel and different-rate tracks, pause, rapid changes, missing audio and errors. |
| 08 Subtitles · partial | settings.slint, SubSelection, load_external_sub, media/subtitles.rs SubtitleEngine, VideoPass::on_sub_seek | Embedded selection, Off, exact-stem ASS, SSA or SRT, attachment fonts and four rendering modes exist. srt_roundtrip, libass_renders_dialogue, rebuilding_ass_track_preserves_original_header_and_cues and serial tests exist. | Bound sidecar discovery and reads, support language suffixes and label forced/default states. Check cues after changing track, seek and edits. Identify unsupported bitmap streams. |
| 09 Synchronization · missing | No signed offset UI. Existing audio_alignment, ChannelAudioDecoder and VideoPass::update_subtitles | Try delaying a track independently. Preroll and libass timing tests only cover source timestamps. | Signed media milliseconds, positive plays later. Verify increments, reset, seek, loop, track change and rate scaling without callback waits. |
| 10 Inspector · partial | main.rs build_info_rows, refresh_info_panel, hw_status, VideoInfo, hw_flag, shown_pix_fmt, info.slint | Compare Info with Main 10 and actual decoder logs. Basic container, video, streams and backend already exist. color_description treats unknown transfer as SDR. | Distinguish missing fields, stream and active formats, selected tracks, aspect, range, chroma and fallback. Keep input HDR separate from output. |
| 11 Live diagnostics · missing UI | VideoPass::render emits koma_frame and tracks late replacements. scripts/analyze_playback.py reads traces | With HUD visible look for queue and clock details. Prior trace checks account for identities and repetitions. | Reuse counters with visible-only bounded updates. Verify pause idle, queue depth, clock and submission labels. Physical presentation remains unmeasured. |
| 12 GPU color · partial | video_tools.rs COLOR_FIELDS and ColorAdjustment, VideoPass::draw_color_pipeline, video color panel, resets, compare, history | Eight fields cover brightness, contrast, saturation, gamma, exposure, temperature, tint and sharpen. color_slider_roundtrip, color_manual_input, scripts/check_main10.py and corrected desktop draw exist. | Evaluate shadows, highlights, vignette and sepia in the existing pass. Check neutral identity, independent subtitles, paused redraw, ICC and HDR-to-SDR limits, correction cost and reset. |
| 13 Geometry · partial | AspectMode, combined_quarters, dest_rect_edits, geometry popover | Auto fit, Fill, 16:9, 4:3, 21:9, 1:1, rotation and both flips exist. dest_rect_aspect_modes and meta_quarters_direction cover math. | Verify SAR, crop, metadata rotation and high DPI together. Define zoom and pan bounds where supported. Avoid reopening or altering pixels. |
| 14 Interactive crop · broken cancel | main.rs on_video_crop_drag_end commits history before Apply. video_tools.rs CropRect is display-normalized. Toolbar overlay, handles, ratios, Apply and Cancel exist. | Drag, release, cancel and inspect history. Existing crop_drag_moves_and_clamps, rect_crop_roundtrip and crop_to_frame_rotations test geometry only. | Keep draft isolated until Apply. Preserve source rectangle across orientation, resize and reflection. Test tiny bounds, reset and undo. |
| 15 Capture · implemented but insufficiently verified | F12 and camera, VideoPass::snapshot_capture, media/snapshot.rs SnapshotJob, render_snapshot_png and write_png | F12 already references the decoded frame and applies crop, orientation, reflection and CPU color, omitting chrome and subtitles. Compare bypasses user edits. snapshot_p010_odd_crop_matches_full_frame, publication and desktop patch tests exist. | Preserve F12. Distinguish a source action from adjusted PNG and screen capture. Verify dimensions, collisions, retained buffers, failure and display-color limitations. |
| 16 Chapters and preview · missing | No chapter list or preview decoder. hud.slint has an ordinary seek bar. | Open chaptered media and hover. No dedicated tests. | Validate and sort chapter timestamps, add menu, markers and previous/next. Preview requires independent bounded cancellation or explicit P2 deferral. |
| 17 UI · partial | main.slint key dispatch, hud.slint, video_tools.slint, info.slint, settings.slint and context_menu.slint | Existing video popovers, crop, compare, step and capture. Prior resize, fullscreen and key smoke tests lack narrow and modal coverage. | Connect missing commands with consistent focus and overflow. Verify hidden controls, shortcuts, resize and mode isolation. |
| 18 Integration · partial | scripts/media_regression.py, check_main10.py, check_seek_keys.py, bench_startup.py and bench_sustained.py | Prior Windows fixture invocations, Linux unit tests and desktop groups. No complete multitrack VFR exercise. | Exercise production sessions using reproducible inputs and real desktop paths. Preserve rejected samples and compare equivalent binaries. |
| 19 Independent review · missing for this revision | Review integrated Rust, Slint, FFmpeg and GPU changes against AGENTS.md | Prior review covers Wave 01.4 only. | Verify command reachability, ownership, cancellation, serials, GL restoration, publication and idle behavior. Resolve critical findings. |
| 20 Documentation and delivery · partial | docs/ROADMAP.md, docs/WAVE-01.4.md, AGENTS.md handoff rule | Prior gate required a sequencing decision. Prior archive and checksums remain historical. | Record explicit Wave 02 authorization with unchanged debt. Match final committed tree, external report, raw results, verified archives and hashes. |

### Integration contracts identified during discovery

- Commands read the active Player or displayed VideoFrame. HUD values are projections. Carry session identity across opens and serial across seeks. Distinguish Auto, Off and explicit stream index.
- Convert stream PTS to the shared media origin once. Use media microseconds for seek, loop and frame selection. Audio sample time or the video-only clock drives media time. Convert the remaining media interval to wall time at the playback rate. Apply signed user delays once in media time.
- Keep VideoEdits independent of controls. Resolve orientation and sample aspect once for draw, crop and capture. The crop draft must have a reversible mapping to source pixels. Compare and undo must retain the original.
- Keep the decoded frame reference alive on the capture worker. Source pixels, adjusted PNG, underlay, composed UI and physical display are distinct outputs.
- Wave 04 can reconcile persistent preferences, key bindings and per-file defaults. A new generalized state machine or export graph is unnecessary for these contracts.

## Integrated feature and assignment matrix

Twenty distinct Codex subagents handled assignments 01–20 in batches of up to three. The lead owned the index, shared session and UI contracts, integration, machine admission and final evidence. Numbers below map to the discovery table, including initial paths, reproduction steps and exit criteria. Each row describes the implementation outcome. Test coverage and exceptions below distinguish source review, automated checks and actual desktop exercise.

| ID | Delivered behavior and integration | Checks and remaining limits |
| --- | --- | --- |
| 01 | Inventory and contracts before overlapping changes. Retained Player, VideoSession, VideoPass and VideoEdits. | No new framework. Persistent per-file preferences belong with Wave 04. |
| 02 | 22c9234 reconciles open failure, pause, EOF and UI controls. 1af07e4 guards adoption by session identity. | Terminal-error, shutdown and rapid navigation checks. A stuck native call can outlive bounded shutdown. |
| 03 | 22c9234 keeps the live-clock keyboard fix. The HUD previews a time locally and issues one seek on release. Ordinary seeks retain a requested clock between decoded frames. | Seek generation, offset and hidden HUD checks. A separate fast keyframe command would change the semantics. Malformed timestamps remain a limit. |
| 04 | 22c9234 uses decoded PTS for comma and period. Keeps at most the neighboring candidates while draining a seek and realigns audio on resume. | VFR unit cases and ffprobe oracle in accb3e5. Equal timestamps form one step. Pending commands coalesce. A coarse or damaged index may miss the preceding frame. |
| 05 | 0288ecf routes 0.25×–4× through the shared speed control. WSOLA matches the stronger stereo channel and applies one alignment to both. | Right-only pitch and length regression, dynamic speed and deadline tests. Pitch follows speed with preservation disabled. No perceptual guarantee for arbitrary music. |
| 06 | 22c9234 binds A/B to media time. One marker is inert. A valid B is at least 100 ms after A. Crossing B, including from beyond it, returns to A while playing. | Bracket keys and HUD markers. Before A, playback continues normally. Segment takes priority over current-file and playlist repeat. Generation changes can produce a gap. |
| 07 | 1af07e4 adds audio Off and asynchronous replacement with pause and position retention via Settings or A. | Stream metadata includes codec, layout, rate and dispositions. Workers own decoder channels, so a change reopens this file. One active open and one latest pending choice. Failure before adoption preserves playback. |
| 08 | 1af07e4, c2286fa and 0addf94 cover U track selection, S mode, embedded text, fonts and bounded sibling search. | Sidecar precedence, SRT, ASS rebuild and seek tests. Bitmap subtitles unsupported. Cues spanning seeks and very large scripts can lose content. |
| 09 | 4082a2e adds signed Settings entries, increment, decrement and reset. Positive delays playback by up to 2,000 media ms. Track replacement retains the values. A new file resets them. | PCM alignment, subtitle lookup and paused preroll checks. Audio changes invalidate queues at the current position. Subtitle-only changes adjust lookup without changing the clock. |
| 10 | 73126ad extends I with container and streams, source geometry, color tags, active decoder and output information. | Actual transferred format and backend take precedence over a requested preference. Unknowns stay unknown. HDR input and SDR mapping do not establish physical HDR. |
| 11 | 73126ad exposes D statistics using the existing video tick, counters and queue. Visible refresh is normally limited to four times per second. | Frame PTS, media clock and underlay timing measure application work. Repeated draws can reuse frames. Hidden diagnostics add no timer. |
| 12 | 10a0659 adds shadows, highlights, vignette and sepia to the cached uniform pass. The original eight adjustments and Compare remain. | Color mapping, neutral Main 10 and adjusted draws. ICC, custom hooks and HDR require separate visual references. |
| 13 | 3cf1863 combines metadata and user rotation, sample aspect, display reflections, Auto, Fill, fixed ratios and 100–400% zoom with bounded pan. | Destination and orientation tests. Fixed aspect changes presentation, leaving source pixels intact. |
| 14 | 3cf1863 isolates the crop draft. Apply maps the outline to normalized source coordinates. Escape cancels. Undo restores the previous applied view. | Tiny or stale bounds, handles, constrained drag, resize, orientation and round-trip tests. Crop precedes subtitles and never writes media. |
| 15 | 680edd8 preserves F12 and adds Shift+F12. The context menu exposes both. Two slots bound retained decoded buffers and asynchronous PNG jobs. | Collision, publication, crop and color tests. Wait for save confirmation before exit. Display-matched GPU capture deferred. |
| 16 | 2082810 adds G, Ctrl+PageUp/PageDown, context menu and timeline marks. The worker validates and sorts chapter times. | Origin and invalid-entry tests. Up to 4,096 chapters and 256 marks. Hover shows time. Thumbnail previews are P2. |
| 17 | 714ce4 integrates track shortcuts, popovers, menu and narrow toolbar access within the existing Russian UI. | Keyboard, app captures and mode changes. Full keyboard-layout, accessibility and per-monitor DPI coverage remain open. |
| 18 | accb3e5 adds deterministic multitrack, B-frame and VFR fixtures with an independent presentation timestamp oracle. | Regression and performance evidence below. Existing image retention and audio checks exercise shared code. |
| 19 | Independent review identified subtitle storage and stale caption risks, gain and fade carryover, GPU error cleanup, GLES precision and short-packet backpressure. | c2286fa, eda556c and 0addf94 address caption, preview and GPU findings. b2cacd0 adds a bounded queue for short packets and a dedicated paused-seek regression. Further VA lifetime review is documented below. |
| 20 | Reconciled roadmap, usage, design, architecture, color and verification records. Prepared Git and evidence packaging with integrity checks. | The external report includes exact revisions, files and checksums. No submodules. Native dependency staging remains external. |

## Processing and ownership

The demux worker resolves metadata and chapters on the shared media timeline. The current session keeps playing while a replacement opens. A changed serial invalidates buffered packets, frames, subtitles and EOF within that session. An identity check on the serial allocation rejects a replacement belonging to an older file. Reopening on a background worker avoids reassigning live decoder and resampler ownership. The UI can still wait during an initial file open.

The audio clock advances from consumed samples at their production rate. Silent video uses a scaled wall clock. The scheduler converts remaining media time to wall time. At 2×, +500 ms means 250 ms later on the wall clock. Audio alignment inserts silence or trims before rate processing. Subtitle lookup subtracts its delay. No callback sleep implements an offset. Stepping pauses output, seeks with preroll and chooses a decoded timestamp strictly before or after the last shown one. Playback resumes with a fresh seek to that selection.

The renderer interprets source planes and metadata through libplacebo on the shared OpenGL context. It maps crop, sample aspect and orientation into the viewport. The output is SDR with optional display ICC. In the neutral path libplacebo draws directly with ASS overlays. Active edits use an RGBA8 intermediate, optional sharpening, then point adjustments including the vignette. ASS is composited separately after corrections. Captions stay upright inside the visible viewport, above the visible transport controls. Slint draws plain text and controls last. This keeps corrections off subtitles, though authored ASS positioning may differ after zoom or rotation.

F12 converts the full decoded raster before applying crop, orientation, reflections and supported CPU color math. Compare bypasses user edits. Shift+F12 preserves encoded raster dimensions and bypasses metadata orientation too. Both deliver 8-bit PNG, omit subtitles, viewport scaling, chrome, sharpening, ICC, GPU hooks and GPU tone mapping. An HDR source can yield an inaccurate SDR PNG. Neither action modifies the video. A display-matched capture needs a separate render and readback contract. Timeline thumbnails similarly require a cancellable independent decoder and a bounded cache. Neither was added to the playback path.

## Verification and independent review

The starting tree on dev was 71a0367d97d8db9b790266c4c33f6849c3ad9b80. Final production is 32d0291a6d4f7630d0bb5fd21f2f72387325967d. The preserved executable matches Wave 01.4 production 5d5dfe6 by SHA-256. The final Windows release SHA-256 is 0eec22c1353866a185281ebcb71cc0a95d4a985d20b88e81c4b972bcce66cdf7. No changes were made to dependencies, driver configuration or benchmark thresholds.

### Build and test results

Windows 11 Pro build 26300, Ryzen 5 2600, 12 logical CPUs, 16 GiB RAM, GTX 1660 SUPER, driver 32.0.16.1088, 1920×1080 at 144 Hz. Rust 1.100.1, CPython 3.15.2, MSVC DLL environment from target/wave011, FFmpeg n8.1.4-43-gfc652537fd, libplacebo ABI 387 and libass ABI 9. BuildMgr balanced admission covered compilation and generation. Prebuilt desktop and fixture runners launched directly. Times below are seconds from the launcher, including the final queue and admission delays separately.

| Windows command | Exit and result | Queue / admission / runtime |
| --- | --- | --- |
| cargo fmt --all -- --check | 0 | direct |
| cargo check --locked --all-targets | 0 | 310.085 / 9.438 / 170.08 |
| cargo test --locked | 0 · 284 passed, zero failed, ten ignored | 717.270 / 61.001 / 416.25 |
| cargo clippy --locked --all-targets -- -D warnings | 0 | 772.332 / 3.887 / 659.95 |
| cargo build --locked --release | 0 | 1178.601 / 3.098 / 1186.41 |
| python -B -m unittest discover -s scripts -p 'test_*.py' | 0 · 19 passed | direct |

The first generator invocation lacked FFmpeg. A fresh WSL run with the staged libx264 tools produced 300 frames, 40 and 80 ms intervals and four keyframes at 0, 5, 10 and 15 seconds. Initial Clippy exit 101 identified two constant-size chunk iterators. 8f681cf converted them to typed stereo slices. Neither case required weakening validation.

- Windows ran 18 standard media fixture invocations plus two short-packet seeks, all passing. Coverage includes real audio formats, source offsets, rapid seek generations, delayed PCM, EOF tails, hardware transfer and snapshot ownership. The decoder test transferred 48 of 48 hardware frames and the Main 10 session confirmed D3D11VA P010. The Opus check caps audio consumption during a paused seven-second seek at +2,000 ms. Its hardware request alone cannot establish the transfer backend.
- Under WSL2, the offline locked all-target check passed during integration. The final two-worker Linux test run passed 286 with ten ignored. The locked debug app built successfully. All eight media tests ignored by default on each platform ran on fixtures. Two clipboard tests remained excluded on the live Windows desktop. Both passed separately in a private headless Sway session under WSL2 with XWayland disabled.
- The final WSL2 suite passed 18 standard fixture invocations, two Opus seeks and another decoder run. The first hardware-requested monotonic decode in the suite used software. Main 10 subsequently transferred VA-API P010. The separate decoder run transferred 48 of 48 hardware frames with one codec thread. Seven WSLg XWayland application launches produced PNGs and exited zero, covering image, software, hardware, audio, H.264, invalid-device fallback and statistics. The 800×600 software and VA-API Main 10 captures were byte-identical with maximum RGB error one.
- Native Linux and native Wayland desktops, direct Wayland application rendering, physical HDR and physical GPU loss were not tested. WSLg uses the Windows host GPU. Clipboard tests do not establish native desktop compatibility.

### Failure investigation

The first WSL fixture run omitted the staged VA driver path. A strict hardware assertion correctly rejected software fallback. With the driver path restored, a late device-open worker outlived the native shutdown budget, then crashed during exit. e73c161 reports Linux shutdown timeout and terminates with exit 1 after the join budget. Its child-process regression passed. The next hardware run still crashed before that deadline. GDB identified SIGSEGV on the video-device thread during teardown. The backtrace alone could not identify the unloaded library.

Review found the opener could release its last VA device reference on the same thread that still needed driver code for native thread cleanup. 32d0291 retains an independent reference through join on all successful device creations, including late delivery, codec failure and failure to allocate a second reference. A successor takes ownership only after it has started. The corrected suite exercised both fallback and hardware transfers with clean exits. One finished opener reference can remain until another attempt or shutdown. The Linux terminal timeout path skips user-space exit handlers. A permanently blocked driver cannot be repaired by cancellation.

The independent reviewer checked the integrated sequence through 32d0291, including late-device lifetime, bounded queues, stale commands, GL cleanup, subtitle storage and snapshot publication. The remaining allocation-failure path was corrected before the final build. No unresolved confirmed critical issue remained. Initial desktop captures also exposed clipped delay resets, faint statistics and toolbar overlap with captions. 11b1e23 fixes the layout and uses the visible toolbar height for caption placement.

### Windows application evidence

All checks here use the staged Windows release at 32d0291. Earlier exploratory runs are retained separately. The app supplied the UI screenshots through its own AfterRendering capture. No screenshot measures physical presentation.

| Path | Observed behavior |
| --- | --- |
| VFR and looping | Both software YUV420P and D3D11VA NV12 followed all nine step commands around the five-second keyframe, matching ffprobe across B-frames. The selected frame and paused clock agreed. Both resumed from 5.2 s and returned to that A point three times over 16 observed generations each. Separate software steps reached 0 and 19.920 s and stepped back to 19.840 s at the tail. |
| Seeking and chapters | A mouse drag released at 10.067568 s issued one seek. The 10.000 s frame covered the target. Choosing Part 3 requested 10.000 s and drew that frame at a 10.010 s clock. |
| Tracks | Paused audio Off, stereo, delayed 44.1 kHz mono, subtitle Off, two embedded languages and player.eng.srt all retained 180 ms on both decoders. Rapid playing changes ended at audio stream 1. Perceptual alignment across every format remains unverified. |
| Delays | Actual Settings clicks produced audio/subtitle pairs in ms of (+50, 0), (+50, −50), (0, −50) and (0, 0). Signed lookup, audio lengths after ±250 ms and a +2,000 ms seek with short Opus packets have separate automated coverage. |
| Presentation | The four patch centers agreed between software and D3D11VA on reflection, edited color and cropped reflection. The graded gray patch became RGB (164, 150, 124). PQ and HLG clips drew with and without corrections on both paths. These are output-change checks, without a calibrated HDR or ICC reference. |
| Crop and PNG | On a 480×270 video, Cancel retained 480×270. Apply after the same handle drag produced 386×226. Source capture from the menu retained 480×270 despite a half-width crop, quarter turn and sepia. Adjusted F12 on the Main 10 test with crop, rotation, reflection and sepia gave 192×128. |
| Accessibility of controls | App captures cover the normal and 460×500 toolbars, Settings, inspector, statistics, geometry, color, crop, chapters and context menu. The final Settings image shows both reset buttons. The caption sits above the visible toolbar. Open popovers can still cover the picture. |

Both hidden-HUD keyboard seek runs passed. The late track replacement test reached image mode without an obsolete adoption. Windows Main 10 underlay PNGs were byte-identical across software YUV420P10LE and D3D11VA P010. The maximum channel error remained one RGB code. Two F12 shots on each backend produced four distinct, collision-safe 256×192 files with maximum error three. Color tests sampled patch centers. This preserves the original 10-bit regression check without claiming accuracy at all chroma boundaries.

The audio-backed VFR clock measured 0.2500×, 0.9990×, 1.5017× and 4.0059× for the requested 0.25×, 1×, 1.5× and 4×. With audio disabled the corresponding 0.25×, 1× and 4× results were 0.2497×, 1.0000× and 3.9998×. These short tests use trace time and exclude startup and EOF. The pitch check used a deterministic right-channel signal. Additional combinations of live rate changes, distorted inputs, seeks, tracks and loop points still merit listening tests.

The smoke runs exercised audio and image opening, fullscreen, resizing and navigation. The editor guard held unsaved changes for three decisions on copies and verified original bytes. Mixed and rapid checks logged three and seven mode changes. The test scripts disable clipboard writes during Windows automation.

## Performance assessment

The owner authorized functional development while Wave 01 performance acceptance remains outstanding. The implementation correctness decision for Wave 01 remains PASS. These Windows measurements used the existing numerical targets and the preserved binary with SHA-256 b1c021e19217104e1a0c723a52c56cd429149dd179d01ea9f5e7b56c4ff4f0af. Trials used a shared host with naturally warm caches. The project completed its builds before the release measurements. Host contention was substantial.

| Metric | Inherited controlled result | Wave 01.4 comparison | Wave 02 | Decision |
| --- | --- | --- | --- | --- |
| Image ≤250 ms | 346 ms | 519 ms | 798 ms | BLOCKED |
| Software video ≤350 ms | 352 ms | 1,549 ms | 723 ms | BLOCKED |
| D3D11VA ≤500 ms | 578 ms | 1,290 ms | 1,476 ms | BLOCKED |
| Cached image navigation ≤10 ms | 8.93 ms | 10.605 ms | 10.700 ms | FAIL under load |
| Steady drops <0.1% | Incomplete | See below | See below | BLOCKED |
| A/V error aim ≤20 ms | Incomplete | See below | See below | BLOCKED |

The startup columns compare **one validated but rejected launch per build per mode**, in ms from Rust main to first media AfterRendering. They cannot establish medians. A/B order alternates by round. The initial pair exhausted the client pixel timeout on both executables despite internal renders. A separate ownership check subsequently matched all three sampled pixels three times for both image and hardware input. A fresh series kept the original 25% CPU limits, 800×600 fixtures and polling intervals, with the original 60 s extra admission wait already consumed. One round validated, at 58–100% pre-launch CPU and 62–95% background CPU. The second image pair timed out on pixels again. Both series stopped per protocol. All ten processes exited zero, with zero hardware timeouts. Zero of the required 20 pairs per mode were admitted. The intermittently missing client pixels remain unexplained. Timestamps, rejection flags and launch traces are preserved in pairs and recovery.

Four alternating navigation pairs yielded 48 cached observations per executable. Nearest-rank p95 and maximum were 44.30 / 98.34 ms on Wave 01.4 and 33.38 / 62.82 ms on Wave 02. Background CPU ranged from 59.25% to 77.98%. The 0.095 ms difference between medians does not establish a regression. The separate 12-item smoke run measured 10.095 ms.

Empty and paused-video CPU measured 0.052% and 0.964% of one logical core over 60 seconds each, compared with earlier Wave 01.4 observations of 0.000% and 0.677%. The paused trace had no continuing underlay draws through the idle sample. Neither comparison is a controlled CPU regression test.

On the 480×270 VFR clip with software decoding at 1×, first underlay CPU times were 35.088 ms neutral and 56.485 ms with shadows, highlights, vignette and sepia. Median times after 0.2 s of media were 1.595 and 1.037 ms. These two short runs occurred at different host loads. They show startup work and usable playback, with no reliable estimate of a steady incremental cost. Shader programs are retained for subsequent uniform changes.

### Steady playback

The Windows release was traced first. A follow-up used the preserved binary on identical files and settings. This is a sequential diagnostic comparison. The input is H.264 8-bit 4:2:0 at 60 fps with software YUV420P or D3D11VA NV12, neutral rendering, diagnostics hidden and an 800×600 window. The media interval is [2, 62) seconds and the process CPU measurement spans 64 seconds. Each matrix shared a bounded 160 s preflight allowance. Admission required six consecutive five-second samples ≤22% host CPU before launch and ≤25% background CPU during the run. A final reverse-order 1080p hardware diagnostic allowed 35 seconds per launch under the same thresholds. All admission budgets including startup total 450 seconds, below 20 minutes.

Dropped frames are late replacements. The denominator is changed timestamps plus drops within the interval. Boundary quantization can differ by one frame from 3,600. Clock columns are absolute differences between selected frame PTS and media clock in ms. CPU render timing excludes compositor presentation and physical scanout.

| Build and case | Drops / total | Clock median / p95 / max | Render p95 µs | Background CPU | Admitted |
| --- | --- | --- | --- | --- | --- |
| Wave 02 SW 720p60 | 8 / 3600 | 9.0 / 15.0 / 23.0 | 1369 | 80.52% | No |
| Wave 02 D3D11VA 720p60 | 45 / 3599 | 10.0 / 17.0 / 47.0 | 1651 | 83.27% | No |
| Wave 02 SW 1080p60 | 40 / 3601 | 10.0 / 17.0 / 39.0 | 2055 | 84.18% | No |
| Wave 02 D3D11VA 1080p60 | 134 / 3600 | 10.0 / 17.0 / 750.0 | 2741 | 90.81% | No |
| Wave 01.4 SW 720p60 | 38 / 3600 | 10.0 / 17.0 / 210.0 | 1393 | 89.95% | No |
| Wave 01.4 D3D11VA 720p60 | 17 / 3600 | 9.0 / 16.0 / 29.0 | 1244 | 90.86% | No |
| Wave 01.4 SW 1080p60 | 36 / 3600 | 10.0 / 17.0 / 40.0 | 2390 | 88.42% | No |
| Wave 01.4 D3D11VA 1080p60 | 19 / 3600 | 9.0 / 15.0 / 29.0 | 1513 | 87.88% | No |

All eight runs exceeded the background cap and failed quiet preflight. The matrix drivers correctly returned 2. All observed drop rates exceeded 0.1%. The 15–17 ms clock p95 values coexist with much larger maxima. The earlier Wave 01.4 report recorded 6 / 0 / 3 / 2 drops in this order on the same fixtures, also without controlled admission.

The largest excursion was at 28.300 s on Wave 02 D3D11VA 1080p60. A 940.091 ms gap separated selected frames. The following draw took only 1.494 ms, the selected PTS was 27.550 s and seven frames were pending. The media clock advanced through the gap. This supports a scheduling or presentation stall somewhere between draws. The trace cannot distinguish host descheduling, a blocked graphics call outside the timed section or another event-loop delay. It provides no physical display timing.

A reverse-order follow-up on 1080p hardware yielded 37 / 3,601 drops on Wave 01.4 and 8 / 3,600 on Wave 02. Clock median / p95 / max were 10 / 17 / 50 and 10 / 17 / 23 ms. The longest selected-frame intervals were 83.183 and 73.476 ms. Neither sample qualified, at 85.50% and 67.56% background CPU respectively. The long stall did not recur. These conflicting comparisons do not establish a sustained regression, a gain or a controlled pass.

**Decision.** Wave 02 performance is BLOCKED for controlled startup and playback, with a measured navigation FAIL under load. Wave 01 debt remains outstanding. Repeat on a host meeting the unchanged admission policy. No further tuning follows from these diagnostic samples.

## Remaining work

1. Recheck startup on an unobstructed desktop and sustained playback on a quiet host. Retain the same fixture hashes, admission limits and targets. Investigate long inter-draw gaps with system-level timing if they recur under admission. Physical presentation remains unmeasured.
2. Broaden coverage for sparse VFR timestamps, unusual keyframe indexes, corrupted media, audible alignment across rate and track changes, very short packets with missing timing metadata, and embedded cues crossing seeks. The tested matrix covers representative combinations. It does not exhaust playlist permutations or Unicode keyboard layouts.
3. Validate native Linux and Wayland desktops, per-monitor DPI changes, physical HDR and actual device loss separately. Preserve the staged WSL Mesa and Windows D3D11VA safeguards.
4. Keep hover thumbnails as P2. A display-matched capture needs offscreen rendering with explicit output color and subtitle semantics. Hold settings persistence for Wave 04 and export for Wave 05. No media transcoding, persistent service or playback architecture replacement was introduced.
