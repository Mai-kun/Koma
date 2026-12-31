# Koma development roadmap

## 0.1.11 candidate scope (in development)

Advanced Export prepares an explicit ordered manual selection of separate audio and subtitle tracks (up to eight each, at most one subtitle burn-in), with independent offsets, audio bitrates, and per-output stream mapping. Auto retains its compact active-playback selection and does not inherit manual overrides; Quick retains the conservative copy eligibility restrictions rather than dropping additional selected tracks. Transcode uses AAC for MP4 with verified Windows system AAC priming compensation, and Opus for MKV/WebM; the effective codec is disclosed before submission. The provisional native fixture passed all four speed routes with three audio and three subtitle tracks, including clipped leading audio, and independent decoded-output checks for MKV and MP4. Final exact stable qualification remains required. Unsupported styled/bitmap subtitles, incompatible stream layouts, invalid selections, stale inputs, and unsafe publication fail closed. Explicit HDR10 preservation is unavailable pending independent proof of ten-bit samples, decoded static metadata and the absence of unsupported dynamic metadata; there is no silent SDR conversion or HDR capability claim. See the [design](superpowers/specs/2026-12-30-advanced-export-design.md) and [implementation plan](superpowers/plans/2026-12-30-advanced-export.md). This source candidate is based on the exact published 0.1.10 revision. Complete the exact managed tests, actual multi-stream fixture and desktop review, and all release gates before publication.

## 0.1.10 published scope

Playback & Reliability adds a conservative native gapless transition for compatible local PCM WAV and FLAC using the same sample rate/layout, neutral DSP, normal speed, one bounded prepared successor, and the same output ring, gain and fractional clock. The callback commits at the first successor frame; exact queue occurrence/revision, source identity, stale preparation, seek/device/queue guards and nonterminal starvation prevent an unsafe or false transition. Other formats/settings retain ordinary end-of-track navigation. The source also repairs repeated output recovery state and separates known terminal padding from genuine partial starvation. See the [design](superpowers/specs/2026-12-30-playback-design.md) and [implementation plan](superpowers/plans/2026-12-30-playback.md). [0.1.10 was published](https://github.com/Mai-kun/Koma/releases/tag/v0.1.10) on 2026-12-31 at `9af8050`. Exact local Windows system-profile verification passed (536 Rust tests, 0 failed, 23 ignored; 73 Python; strict Clippy); the separate real synthetic FLAC duplicate-occurrence callback test also passed against native reference PCM. Hosted verification passed 536 Windows and 523 Ubuntu Rust tests (23 ignored on each), plus 73 Windows Python tests. All eight public assets passed fresh anonymous identity verification; production signature and attestations passed. Genuine public 0.1.9 to 0.1.10 ordinary exit and explicit restart updates both passed, preserving profiles and shell associations. Ubuntu CI does not qualify a native Linux release. Physical acoustic continuity, display cadence and quiet-host performance or endurance remain unqualified; no broad-format gapless claim is made.

## 0.1.9 published scope

Media & Library adds explicit local ZIP/CBZ viewing for safe static JPEG/PNG members, a separate local mixed-media collection store, and optional per-mode toolbar groups. Archives are one physical read-only media source even for a single page; selected-page Copy or exclusive Save As never replaces the archive. Mixed collections retain duplicate occurrences and missing entries, operate on a queue snapshot, and never rewrite the existing authored audio store on open. Toolbar defaults preserve the full controls, and essential actions stay reachable. See the [design](superpowers/specs/2026-12-30-media-library-design.md) and [implementation plan](superpowers/plans/2026-12-30-media-library.md). RAW and CBR remain unqualified; native decoder availability is not proof of actual RAW support. [0.1.9 was published](https://github.com/Mai-kun/Koma/releases/tag/v0.1.9) on 2026-12-31 at `355e3e9`. Exact local Windows system-profile verification passed (520 Rust tests, 0 failed, 22 ignored; 73 Python; strict Clippy). Hosted verification passed 520 Windows and 507 Ubuntu Rust tests (22 ignored and one focused test on each), strict Clippy and formatting, and 73 Windows Python tests. The protected Windows release passed 520 Rust tests, the focused test, 73 Python and 83 offline updater tests, plus native installer (19), visual (20) and Settings (3) checks and archive/library/toolbar interactions. All eight public assets passed fresh anonymous identity verification; production signature and attestations passed. Ubuntu CI does not qualify a native Linux release. Genuine public 0.1.8 to 0.1.9 ordinary exit and explicit restart updates both passed, with profile and shell associations preserved. Quiet-host performance qualification remains open.

## 0.1.8 published scope

Windows WIC classic TIFF navigation, selected-page identity and orientation, bounded page count, immutable multipage source, explicit new-image export. See the [TIFF design](superpowers/specs/2026-12-30-tiff-pages-design.md) and [plan](superpowers/plans/2026-12-30-tiff-pages.md). Owner-approved video additions: ordinary-wheel viewport zoom with a current-frame minimap, pan rectangle, slider and reset; reachable crop grips and directional cursors; a unified trim selection with independently draggable endpoints, explicit range repeat and export intent highlight; compact Auto export with verified upfront encoding, optional manual controls and themed dropdowns. See [video view](superpowers/specs/2026-12-30-video-view-design.md) and [video trim/export](superpowers/specs/2026-12-30-video-trim-design.md). [0.1.8 was published](https://github.com/Mai-kun/Koma/releases/tag/v0.1.8) on 2026-12-31 at `e41c7a2` after local system-profile verification (502 Rust passed, 22 ignored, 71 Python, strict Clippy) and actual native interface checks. Hosted verification on Windows passed 502 Rust tests, Ubuntu passed 489 (22 ignored on each; each also passed one focused test), and both ran 71 Python tests. The protected Windows release passed 502 Rust tests (22 ignored), the focused test, 71 Python and 83 offline updater tests, plus native installer (19), visual (20) and Settings (3) checks. All eight public assets passed fresh anonymous identity verification; production signature and attestations passed. Ubuntu CI does not qualify a native Linux release. Genuine public 0.1.7 to 0.1.8 ordinary exit and explicit restart updates both passed. ZIP/CBZ, mixed-media saved lists and optional toolbar groups subsequently shipped in 0.1.9; RAW remains separate.

## 0.1.7 published scope

Preserve the accepted 0.1.6 desktop design and playback behavior. This increment addresses the owner-reported thin/pixelated toolbar glyphs, small tooltip and menu text, and clipped video-color help. Use the existing Slint Design roles, shared readable tooltips with viewport-aware wrapping, scoped SVG optical corrections, and responsive color controls; no new dependencies or renderer replacement. Verify before/after native screenshots on identical synthetic media at normal and fractional Koma interface scaling. Record Windows DPI separately. Check readable Cyrillic, keyboard navigation, one-click Settings dismissal, narrow windows, tooltip dismissal, and all 12 color controls. [0.1.7 was published](https://github.com/Mai-kun/Koma/releases/tag/v0.1.7) after owner acceptance, hosted Windows and Linux verification, exact candidate native tests, production signature and public artifact hash checks. Genuine public 0.1.6 to 0.1.7 ordinary exit and explicit restart updates both passed.

Media & Library follow-up: page-aware read-only TIFF navigation using Windows WIC shipped in 0.1.8; see its published scope above. Keep ZIP/CBZ, RAW, mixed-media saved lists and broader toolbar customization separate until their dependency, ownership and compatibility contracts are reviewed. Long-session playback, true gapless and HDR transcoding remain open. No item is marked complete without evidence.

## 0.1.5 maintenance scope

This section supersedes earlier sequencing plans and feature deferrals. The historical sections below retain their original release context. See the [published results](RELEASE-0.1.5.md) and [acceptance procedures](TESTING.md#desktop-maintenance-015).

| Area | Changes in the source | Remaining work |
|---|---|---|
| Windows integration | Both Default Apps paths verified in a Windows guest, format families, partial selection and separate registration and default counts | Extend competing-handler coverage across Windows versions. Improve native checkbox contrast in light system themes. |
| Images | [Additional still formats](FORMATS.md) and bounded GIF, WebP and APNG playback with current-frame editing | Qualify more Windows codec combinations, high-depth HEIF and transparency. Multi-page navigation, OpenEXR and full animation export remain outside scope. |
| Playback | Additional music and video routes, shared offline music decoding, missing presentation timestamp recovery, observed seek anchors and independent timeline thumbnails | Expand long-GOP, broken-index and device-change fixtures. Require representative streams, distribution review and working seek before adding more containers or decoders. |
| Collections | Multi-file queues, sorting, search, [authored audio playlists and local M3U interchange](CONFIGURATION.md#saved-playlists-and-color-presets) | Saved mixed-media lists and streaming playlists are outside the local audio policy. |
| Editing | Named color presets, undoable application, display PNG and SDR export sharpening | Resolve the signed-channel sepia edge with a common reference. Verify high-resolution filter cost and additional color profiles. |
| Recovery and diagnostics | Optional resume prompt, periodic bookmarks and a local diagnostic report | Reopening media is manual. Unsaved edits have no durable recovery journal. Investigate shutdown hangs with per-worker completion traces when reproducible. |

### Remaining engineering work

* **Gapless audio.** The current load handoff drains the ring and acknowledges a generation with a silent callback. A successor needs bounded preparation, cancellation on queue or device changes and an exact sample boundary for clock and gain ownership. Verify concatenated output against unsplit PCM before adding priming, resampling, DSP and speed changes. Ordinary advance and crossfade do not demonstrate continuity.
* **Export.** Keep partial remux restricted to proven IDR cuts. HDR transcoding needs a defined transfer, mastering and output validation contract. Multi-track audio and richer subtitles need independent stream mapping, timing, language, font and attachment tests through cancellation and publication.
* **Platform and reliability.** Measure extended RAM and VRAM use during repeated switches, disconnect real audio hardware and exercise physical GPU loss. Reproduce Linux shutdown and VA-API timeouts on native X11 and Wayland. Verify native dialogs, clipboard, publication semantics and HDR output independently.
* **Maintenance.** Move more file-operation and session bindings out of the application entry point only with focused guard, cancellation and ownership tests. Preserve the [performance targets](PERFORMANCE.md) and rejected observations.

## Public updates

[0.1.4](TESTING.md#published-windows-014) shipped desktop menu changes, individual registrations, opening volume and explicit restart. Its genuine predecessor upgrade used ordinary exit. The separate restart exercise used a laboratory successor. The [public 0.1.4 to 0.1.5 upgrade](RELEASE-0.1.5.md#public-upgrade) subsequently verified the restart button with a production signature.

[Koma 0.1.1](https://github.com/Mai-kun/Koma/releases/tag/v0.1.1) shipped for Windows x64. Both released RC helpers discovered it. The [installed RC2 upgrade](TESTING.md#published-windows-011) passed in Windows Sandbox, including automatic installation on exit, restart, profile and file registration checks.

Regular public releases use MAJOR.MINOR.PATCH. PATCH covers fixes and compatible improvements, MINOR covers substantial functional development and MAJOR marks major product or compatibility milestones. Reserve prerelease suffixes for explicitly authorized exceptional tests. Windows 0.1.1 moves both RC clients to the numeric feed while retaining their chosen policy. The controlled system profile and accepted residual distribution risk are unchanged. Existing performance targets and reliability work remain open.

## Windows Preview qualification

[RC1 and RC2](TESTING.md#published-windows-preview) shipped as Windows x64 prereleases. The installed RC1 client upgraded automatically from the anonymous public feed and retained its user data. Windows Shell opening passed in the guest. Switching an existing user’s default choices remains a Windows consent step. Numeric Windows releases followed. Linux desktop qualification remains open.

The public Windows x64 profile uses installed Media Foundation codecs for AVC, HEVC and AAC. A compatible HEVC component is optional. [Compatibility and limits](WINDOWS_CODECS.md) distinguish this profile from development and Linux. The owner accepted the identified residual distribution risk for this exact Preview configuration. Preserve the [release controls](RELEASING.md) and ship matching source.

The qualification machine passed frame and timestamp comparisons, the Main 10 underlay and snapshot checks, VFR stepping, AAC editing and twelve export pairs. Two HE-AAC samples with unspecified channel configurations were rejected. Keep installer provenance, clean installation, actual Default Apps consent, anonymous signed upgrades and stable acceptance separate. Existing performance targets, device loss, physical timing, long-session and native Linux desktop checks remain open.

## Wave 06 engineering decision

[Verification and limitations](WAVE-06.md) support platform integration with explicit debt. Release sign-off remains open.

| Area | Result and next requirement |
|---|---|
| Startup | No admitted Windows pairs. Repeat the three unchanged targets on a quiet machine. |
| Gallery | Observed 9.24 ms for cached steps. Confirm under controlled load and tie cache-miss logging to the selected content. |
| Pacing and clock | Short primary controls accounted for every source frame. Verify 60 seconds per cell and investigate late controls and clock outliers. |
| GPU | Main 10 and still parity probes passed on the fixtures. Measure GPU duration, presentation and the signed sepia edge separately. |
| Real-time audio | Reduced WSOLA search work. Measure callback deadlines, endpoint latency and disconnect recovery. |
| Export | Sparse grade faster, still slow. Wave 06 excluded HDR transcoding and sharpening. See the [current export contract](VIDEO_EXPORT.md). |
| Idle | Paused music can park. Trace wakeups and paused video CPU over longer intervals. |
| Memory | Worker counts bounded in changed paths. Extend the 90-switch study to longer RAM and VRAM runs. |
| Hardware recovery | Abandoned opens checked after teardown. Physical loss and permanently stuck native calls remain open. |
| Linux | Reproduce VA timeouts on native hosts, test filesystem publication and FFprobe origin differences. |
| Data safety | Batch close guarded. Verify real storage exhaustion, power loss and remaining destructive races on disposable volumes. |
| Malformed media | Added payload, subtitle and native path checks. Expand the bounded decoder corpus. |
| Platform coverage | Verify native Linux X11 and Wayland, WSLg separately, HDR and physical A/V timing. |

Wave 07 prioritized clean-machine dependency and CLI checks, third-party licensing, distribution, signatures and reproducible release gates. The 0.1.5 maintenance scope above revisits deferred desktop features.

## Wave 05 implementation

[Wave 05](WAVE-05.md) records verification decisions, failures and platform coverage. The [video export guide](VIDEO_EXPORT.md) describes the supported combinations. The earlier plans and results below preserve the history of each wave.

| Area | Scope and remaining work |
| --- | --- |
| Wave 04 integration | Windows release and desktop gate exposed a restart geometry failure. Restoration moved to the first native redraw and the seven-process restart check passed on the corrected development build and final release. |
| Quick Export | Whole-file remux with compatible tracks. Partial copy requires verified H.264 IDR boundaries and video only. |
| Accurate trim | Advanced uses presentation timestamps and retains variable frame spacing. Extend sparse timing and long-GOP coverage. |
| Software export | Trial-gated OpenH264, Kvazaar, libvpx VP9 and libaom AV1 profiles. |
| Hardware encoding | NVIDIA H.264 and HEVC passed separate worker trials on the GTX 1660 SUPER. Other backends and physical device loss remain open. |
| Geometry | Applied crop, quarter-turns, reflections, resize and fixed display aspect. Window-dependent Fill is excluded. |
| Color processing | Wave 05 included eleven SDR point adjustments. Later work adds export sharpening and a separate display PNG. |
| HDR | PQ FFV1 packet copy verified in MKV. No HDR encode or tone mapping. |
| Audio | One track, removal or replacement. Advanced supports mono and stereo with pitch-changing speed and signed offsets. |
| Subtitles and chapters | Advanced SubRip conversion or burn-in. Chapter retention is restricted to compatible whole-file MKV copies. ASS, fonts and bitmaps remain open. |
| Output safety | Version checks and exclusive publication. Extend failure testing on slow storage, disk exhaustion and interrupted writes. |
| Export UI | Session-local trim and export panel, progress and cancellation. A separate export-frame preview remains deferred. |
| Performance | Controlled startup, cached navigation and high-rate playback acceptance remain open. |
| Platforms | Windows evidence only for this wave. WSL2 timeouts, native Linux and Wayland remain open. |

For Wave 06, repeat controlled measurements on a quiet host. Keep median first render at or below 250 ms for images, 350 ms for software video and 500 ms for hardware video, cached navigation at or below 10 ms and representative steady drops below 0.1%. Profile the slow per-pixel RGB filter on representative material and compare against the pre-encode grid before changing it. Measure Koma and encoder memory separately during longer jobs, delayed cancellation and concurrent high-rate playback. Investigate Linux shutdown timeouts and verify dialog, child and stage cleanup on native desktops. Physical HDR, audio disconnect and GPU loss still need dedicated hardware tests.

## Wave 04 review snapshot

The owner authorized [architecture and persistence](WAVE-04.md) and later requested the report before further testing. Earlier sequencing decisions below are historical. The independent architecture review found no remaining critical issue. Configuration and storage passed targeted checks. Commands and configurable shortcuts are integrated. Final acceptance for these areas and cross-mode restoration awaits separate Windows application launches and UI verification. WSL2 compilation was interrupted by request. Retain the Linux timeout and physical platform gaps.

[Performance](PERFORMANCE.md) remains outstanding for Wave 06 with unchanged numerical gates. No Wave 04 measurements were completed. The [export design](EXPORT_READINESS.md) is available for review. Verify the release before deciding on Wave 05. Start with immutable input selection and packet-boundary eligibility, then validate timestamp and color parity before encoding. Wave 05 has not begun.

## Wave 03 authorized

The owner authorized [image and audio development](WAVE-03.md) following Wave 02 functional acceptance for its tested scope. Wave 01 correctness passed. Startup, navigation and playback performance remain outstanding at the original targets. Wave 06 owns controlled acceptance and extended reliability tests. Wave 04 architecture and persistence require separate authorization.

### Wave 03 result

[Image and audio](WAVE-03.md) passed for the tested scope. Cross-mode Windows desktop checks passed. The repeat standalone Cargo check was blocked at admission after lint cleanup. Strict Clippy, tests and release build passed. WSL2 and WSLg/XWayland remain qualified by intermittent audio capture and native shutdown timeouts. Native Linux desktop, native Wayland application, physical hotplug, HDR and GPU loss remain open.

[Performance](PERFORMANCE.md#wave-03-release-comparison) remains unaccepted. No startup pairs qualified and cached navigation measured 10.64 ms under load. Preserve the numerical gates below. Wave 06 should repeat on a quiet host, compare paused music and spectrum cost, exercise large-image memory and investigate Mesa startup and shutdown under pressure.

For Wave 04, separate session-owned state from saved preferences, validate versioned defaults on load and publish updates transactionally. Keep transient edit history, pending workers, playback generations and dirty checkpoints out of global settings. Treat saved output IDs as preferences and revalidate them against current endpoints. Consider moving the file and output completion handlers behind focused session methods with tests. No authorization to start Wave 04 is implied.

Wave 03 left gapless audio and local M3U open. The later playlist design separates saved order and duplicate occurrences from sorted folder discovery.

## Wave 02 authorized

The owner authorized advanced video playback and presentation tools after [Wave 01.4](WAVE-01.4.md). Wave 01 implementation correctness passed. Performance acceptance remains outstanding. This sequencing decision supersedes the earlier pending decisions below. There is no Wave 01.5.

The dedicated performance and reliability wave will repeat the [controlled checks](PERFORMANCE.md). Keep startup medians ≤250 ms for images, ≤350 ms for software video and ≤500 ms for D3D11VA, cached navigation ≤10 ms, steady drops <0.1% and the 20 ms clock aim. The last controlled startup medians were 346 / 352 / 578 ms. Navigation reached 12.54 ms under load and sustained playback lacked quiet admission. Investigate confirmed new regressions in the wave introducing them.

[Wave 02](WAVE-02.md) records its video feature matrix, verification and review findings. Hover decoding and display capture were deferred at that point.

### Historical Wave 01 audit

Evidence refers to baseline `13b6302eb39e1620eedcbfcc29f15df7588b1c85` before local edits. Line numbers are for that revision. See [testing](TESTING.md) for what actually ran. The original top-level planning file and archive are untouched. P0 blocks release, P1 affects correctness or usability and P2 covers lower-priority robustness. Reproduction steps below are proposed checks unless linked to a measurement.

## Wave 01.4 decision pending

The [final review](WAVE-01.4.md) passed implementation correctness and failed performance acceptance. Live-clock keyboard seeking is fixed. Keep the Slint WGL probe and serialized hardware initialization. The bypass experiment moved driver work into glutin and gave no reliable release benefit.

The final release measured 12.54 ms for cached navigation against 10 ms. Startup admitted only 1 / 2 / 0 pairs. None of the four 60 fps runs qualified. Retain the [targets and quiet-host protocol](PERFORMANCE.md). The engineering recommendation is to allow functional development with recorded performance debt by explicit user decision. Wave 01 stays open and Wave 02 closed pending that decision or successful verification.

## Wave 01.3 verification pending

The [verification record](WAVE-01.3.md) compares recovered `8589fc0` with integrated `b91ad28`. The admitted PNG, software and D3D11VA pairs (20 / 23 / 21) measured **346 / 352 / 578 ms** on the integrated release. All three miss the unchanged 250 / 350 / 500 ms medians. Cached navigation passed at 8.93 ms. Preserve rejected launches and the [benchmark protocol](PERFORMANCE.md). The earlier pacing build `cb01671` passed the software startup goal in a different time window.

The four 60-second primary traces at `cb01671` stayed below 0.1% steady drops with 17 ms p95 clock difference. Under contention the integrated build exceeded the drop target on both 720p paths. Check the [final traces](WAVE-01.3.md#integrated-playback) before drawing conclusions about presentation. Continue investigating WGL window setup and D3D device costs without overlapping the two driver calls.

Retain the [file safeguards](DESIGN.md#image-revisions-and-file-publication), late transfer replay and bounded shutdown. WSLg app, isolated clipboard and Mesa D3D12 VA tests are separate from physical Linux, native Wayland and real device loss. Keep Wave 01 open and Wave 02 closed pending verification or explicit user decisions on the targets.

## Wave 01.2 verification pending

Use the [Wave 01.2 evidence](WAVE-01.2.md) for results. The following tables preserve earlier findings and reproductions. Keep Wave 02 closed until the P0 checks and [performance targets](PERFORMANCE.md) pass.

Windows x64 passed the locked gates, 253 ordinary tests and 18 fixture invocations. The final startup runs completed 120/120 launches, including 40 confirmed D3D11VA transfers after sequencing Slint component creation ahead of device open. Three intermediate launches stalled despite decoder fallback. Keep late native calls under review. All three startup targets were missed. Investigate 60 fps and variable-rate drops, output latency and the remaining file and edit transition risks in the [acceptance record](WAVE-01.2.md).

| Area | Implementation and remaining verification |
| --- | --- |
| 02–06 | Hardware open can time out to software. Recovery retains a bounded compressed GOP. Exercise late device return, transfer failure with oversized GOPs, real hardware switches and retained snapshot references. Keep ICC, HDR, chroma edges and GL state checks open. |
| 07–10 | Seek serials, interruptible demux, audio drain acknowledgements and speed-tagged stereo pairs address stale output. Verify real device onset, nonzero starts, track switches, subtitle overlap, paused EOF, loops and repeated shutdown. |
| 11–14 | Native image revisions survive upload. Dirty transitions, staged outputs, source checks and trash metadata protect mutations. Exercise delayed selection, proxy upgrades, undo after save, external file changes and failed writes on disposable data. Verify recovery on each filesystem and native OS integration separately. |
| 01, 15–16 | Repeat locked builds and application runs on supported systems. Compare client pixels, playback drift, navigation and retained memory under matched conditions. |

## Wave 01.1 — Windows recovery and verification

The [verification record](WAVE-01.1.md) supersedes the earlier evidence for the tested Windows configuration only. Keep the Wave 01 tables below as the original audit, with line numbers relative to the original HEAD. Wave 02 has not started.

| Area | Wave 01.1 disposition |
| --- | --- |
| 01 | Local x64 MSVC DLL setup, import libraries, DLL load check, rfd exports, versioned libplacebo entry point and main stack reserve implemented. [Build instructions](../BUILDING.md) and [locked checks](TESTING.md). MinGW static linkage and native Linux still require independent builds. |
| 02–06 | [Neutral SDR and Main 10](COLOR_PIPELINE.md) checked separately through the reference probe, decoder sessions, actual underlay and F12. The GPU and snapshot paths have different output contracts. Preserve open ICC, HDR, non-active GL units, chroma edges and fault injection work. |
| 07–10 | Latest seek replaces the bounded command backlog. Generation tags extend through EOF. The render pass discards old lookahead and schedules delivery while paused. Test decoder errors, long GOPs, A/V preroll, nonzero starts, track switches, subtitle overlap and seeks at EOF before closing these areas. |
| 11–14 | Typed storage survives split uploads. F12 reserves names exclusively, including same-second collisions. Desktop paths accept Windows drives. Edited pixel retention, final export paths, wrong-file actions and OS integration remain open. |
| 15–16 | [Performance](PERFORMANCE.md) and application evidence apply to the stated host and fixtures. Retain the original results below as history. |

**Gate stays pending.** Resolve remaining P0 risks and establish comparable performance and supported platform results before authorizing the next wave. A working development build alone does not clear the release blockers.

## Changes requiring application validation

| Area | Finding at baseline | Change and acceptance test |
| --- | --- | --- |
| 02 · P0 | `src/render/video_pass.rs:535–563,1740–1761,2115–2125` P010 UV step 2, one declared component for packed planes, 8-bit GBRP10/16, floor dimensions and reconstructed mapping | Use FFmpeg descriptors and preserve the returned plane. Verify packed RGB/BGR, NV12/NV21, P010/P016, planar 10-bit and reversed/padded 5×3 rows. |
| 03 · P0 | `video_pass.rs:644–695,2097–2167` missing effective depth, fixed +0.5 offsets and untagged YUV treated as unknown | The native GLES probe reproduced green on neutral planar 10-bit and reduced maximum error from 255 to 1 with the reference mapping. Specify storage, depth, shift, siting and fallbacks. Compare [patches](TESTING.md) and chroma edges. |
| 04 · P1 | `video_pass.rs:733–739,1300–1353` divides mastering minimum by 10,000 again and updates hooks before guard | Use rational cd/m² directly and guard earlier. Feed minimum 1/200, expect 0.005. Compare neutral vs compare mode with ICC off and on. |
| 05 · P0 | `src/media/hwaccel.rs:390–402,476–500`, `src/media/video_dec.rs:761–813` a snapshot can outlive a slot, properties can be lost and the failure counter resets before transfer | Replace shared buffers, return slots on errors, require property copy and reset consecutive failures after success or seek. Independent WSL VA-API and software decodes matched all 48 frames. Hold a Koma snapshot while reusing a slot. Inject ten failed frame transfers and verify software recovery. |
| 06 · P1 | `src/media/snapshot.rs:77–117` offsets measured in pixels used as bytes, no explicit color coefficients | Convert to RGBA using shared SDR metadata before cropping. Compare odd crops to their full-frame regions and verify limited/full 601/709 results. |

## Open release blockers

| Area | Evidence and trigger | Next change and verification |
| --- | --- | --- |
| 01 · Build | `build.rs:28–49,76–105`, `Cargo.toml:10–11`, `scripts/build_windows_deps.ps1:36–38,83–92`. Windows needs native prefixes. The locked FFmpeg crate defaults include avdevice and avfilter. Script targets FFmpeg 7.1.1 with devices and filters disabled. | Validate headers, link libraries, static transitive dependencies and signed ABI types together. Run the locked suite and start a release binary on each platform. Script flags alone do not prove ABI compatibility. |
| 07 · Backpressure | `src/media/video_dec.rs:506,594,604–614,987,1467,1573,1717–1739`. Pause with 256 queued audio packets and issue 17 seeks. Stop with eight frames queued at EOF. Command and EOF sends can block indefinitely. | Coalesce pending seeks, interrupt sends on generation change, make EOF quit-aware. Assert bounded seek and shutdown with paused consumers. |
| 07–08 · Seek and time | `video_dec.rs:1468–1495`, `src/render/video_pass.rs:1142–1145,1381–1397,1497–1522`, `src/player.rs:284–298`. Seek backwards with lookahead or EOF pending, including nonzero-start long GOP clips. | Invalidate local queues on request, tag EOF and subtitle data, include start offsets and trim audio preroll. Check first displayed PTS and audible marker after each seek. |
| 11 · Tile safety | `src/render/image_pass.rs:2124–2165,2187–2197`. Split U16/F32 tiles retain a byte copy while passing a pointer into a dropped typed vector. Incomplete rows can be skipped. | Hold the original allocation through upload. Reject truncated rows. Force a 2-pixel texture limit with 3×2 RGBA16 and float fixtures. |
| 12 · Edited pixels | `src/image_editor.rs:1743–1756,1994–2023`, `image_pass.rs:263–275,2065–2067`. A baked edit can lose its pixels and reload the original with edited dimensions. | Retain revision-specific data, check dimensions and test asymmetric rotate, flip, resize, undo and export after GPU upload. |
| 12 · Overwrite | `image_editor.rs:1586–1594,1727–1756,2207–2216`, `src/batch.rs:101–120,221–245`, `snapshot.rs:266–272,307–314`. Unsupported extensions default to PNG, output extensions can change after confirmation and same-second shots can collide. | Confirm final paths, reserve unique outputs and publish completed files atomically. Use copies for QOI save, duplicate stems, two F12 presses and simulated disk errors. |
| 13 · Wrong file | `src/main.rs:1705,1903–2003,2275,5673–5683`, `ui/main.slint:2380–2381`. During a cache miss the title can say B while Delete still targets A. Editor state can survive navigation. | Match selection, displayed revision and worker generation before mutations. Test delayed A → B then Delete, Undo or Save on disposable files. |

## Further validation and fixes

| Area | Priority, evidence and next experiment |
| --- | --- |
| 04, 14 · Settings | P1. `src/settings.rs:172–203,226–240`, `video_pass.rs:1197–1207,2577–2615`. Empty shader update is indistinguishable from unchanged. Source change can destroy ICC and hooks without reloading. Distinguish clear, retain context resources and test load → clear → second clip. Add versioned atomic settings persistence and corrupt-file recovery later. |
| 04 · GL | P1. `src/render/gl_state.rs:71–88,129–155`. The patch restores the read FBO, depth and stencil flags, and both states of blend and scissor. Verify every touched texture unit and flag across render and failure paths. Test an asymmetric HUD clip and compare before/after GL state. |
| 05 · Negotiation | P1. `hwaccel.rs:168–171,189–227`, `video_dec.rs:1119–1128`. Review initial device reference ownership, fallback format selection and actual decoded surface against reported mode. Test unsupported hardware with repeated opens. |
| 08 · Playback | P1. `src/main.rs:1342–1352,4041–4059`, `video_pass.rs:1053–1055,1224–1273,1435–1452`, `player.rs:673–685`. Step across alternating 40/120 ms intervals with hidden HUD, pause silent video for five seconds and put B near EOF. Wake on frame delivery, step to adjacent PTS, reset wall baseline and loop on audible position. |
| 09 · Audio | P1. `src/audio/output.rs:132–193`, `player.rs:497–505,660–705`, `src/audio/dsp.rs:422,468–470,525–530,627–653`. Test interrupted stereo writes and clear requests, reload at 2× and compare chunked vs contiguous 4×. Publish pairs, acknowledge after drain and preserve WSOLA speed and hop debt. |
| 10 · Subtitles | P1. `video_pass.rs:1789–1805,1902–1914,1981–2066,2524–2532`, `src/media/subtitles.rs:244–260,391–400,464–469`. Drain embedded events before mode dispatch. Copy bitmap width only. Test PlainText after Off, padded rows, rotation, alpha and ICC with corrections enabled. |
| 11–13 · Images and UI | P1. `main.rs:1631–1639,1768–1843,2332,2435`, `image_editor.rs:781–791`, `image_pass.rs:1116–1132,2002–2005`. Balance completion counters and invalidate on media switch. Move reloads off UI. Measure idle wakeups after proxy upgrade and reject a late photo after opening video. |
| 12 · Corrections | P1. `src/render/gfx.rs:304–311,479–523`, `src/render/image_edit.rs:418–425,1139–1156`. Match mask bounds and sharpen order. Compare a 0.75 gray input at +1 EV with highlights −0.5 and a straightened edge. |
| 14 · Platforms | P1. `src/files.rs:17–35,114–124`, `src/clipboard.rs:25–34,143–164`. Prepare restoration data before moving. Test unwritable trash metadata, relative paths and native Windows integration. P2. `patches/winit/src/platform_impl/linux/wayland/dnd.rs:237–304,511–534`. Bound reads, wait for complete URIs and reject remote authorities. Test split escapes and oversized offers. |
| 15–16 · Evidence | Keep [fixtures and measurements](TESTING.md) repeatable, review documentation against changed code and track performance distributions on fixed hardware. |

## Sequence after Wave 01

Finish P0 verification first. Complete existing toolbars, inspector, A/B, tracks, geometry, gallery, editor, DSP and playlist behavior before splitting bindings by domain. Video export needs a separate immutable job design, capability checks, remux vs transcode semantics, cancellation, safe publication and output decode tests. Release work includes native Windows and Linux X11/Wayland runs, packaging, licenses, CI and regression budgets. macOS remains unverified. No release sign-off while P0 issues, unexplained regressions or data loss risks remain.

## Wave 07 and first release

The [Wave 07 matrix](WAVE-07.md) tracks Windows DLL provenance, portable ZIP, installer, file associations and SMTC separately from Linux build, Wayland, X11, dialogs, DnD, MPRIS, VA-API and packages. It also tracks filesystem and FFprobe compatibility, CI, licenses, clean-machine coverage, performance and reliability. Preserve P01–P10, R01–R09 and D01 until each has its own acceptance evidence.

The [release controls](RELEASING.md) now govern hosted verification, authentication, public delivery and upgrades. Preserve the distinction between registering available handlers and choosing effective defaults in Windows.

## Wave 08 · Windows preview qualification

See [Wave 08](WAVE-08.md) for the earlier internal builds. The [published Windows preview](TESTING.md#published-windows-preview) and subsequent numeric releases supersede its private-remote and first-publication plan. Keep P01–P10, R01–R09 and D01 tied to their individual evidence. Controlled timing, physical hardware and long-session verification remain open. Native Linux desktop, VA-API and Linux distribution require independent qualification.
