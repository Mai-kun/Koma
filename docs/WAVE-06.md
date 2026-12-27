# Wave 06 · Performance recovery and reliability

The Windows implementation passed the verified functional scope. **Ready for platform integration with documented debt.** Controlled performance, Linux runtime compatibility and physical-device verification remain release gates. Wave 07 has not started.

## Revisions and method

Started on dev at `f17239eff9c923c11933ed364ec800d5df7665b9` with clean tracked files and index. The Wave 05 release from `284e69b293e5d3766292c285dca2339093155e3f` matched the previous SHA-256 `3960de9fe7ba14788d06dd4fae233dafc6f2ac9370d91799867056832944f493`. Candidate `8de0b662c8ff3b102d458547fe4d12e09613f0c6` produced `c5366a398cb36206a3c16fff951d12de46126e45bec50d067e7fc4b27be16fa3`. Both ran from the same staged MSVC prefix with disposable profiles and fixtures. Twenty distinct specialists completed twenty assignments. The lead owned integration, build admission, measurements and commits.

Windows 11 Pro 26300, Ryzen 5 2600, 12 logical processors, GTX 1660 SUPER 32.0.16.1088, 1920×1080 at 144 Hz, Balanced. Rust 1.100.1, libavcodec 62.28.104, libavformat 62.12.104, libplacebo API 387, FFmpeg n8.1.4-43-gfc652537fd-20261219. Default rendering, 800×600 playback and navigation, fresh processes with existing OS and driver caches. [Performance procedure](PERFORMANCE.md) and [fixture checks](TESTING.md) define the gates.

## Performance decisions

Three quiet-host checks consumed about 155 seconds. No six successive five-second samples met the 22% limit. One diagnostic pair per startup mode had zero admitted pairs, zero launch failures and zero timeouts. Neither release has admitted median, p95 or maximum. The figures below are individual rejected observations. Do not compare them to the historical controlled results as new baselines.

| Metric and target | Controlled | Diagnostic observation |
|---|---|---|
| Image ≤250 ms | BLOCKED | 453 ms baseline, 646 candidate |
| Software video ≤350 ms | BLOCKED | 410 ms baseline, 458 candidate |
| D3D11VA ≤500 ms | BLOCKED | 654 ms baseline, 665 candidate |
| Cached navigation ≤10 ms | BLOCKED | Observed PASS, 9.465 vs 9.240 ms medians, 48 hits each |
| Steady drops <0.1% | BLOCKED | Short 720p60 and 1080p60 SW and HW controls each drew 360/360 |
| Internal A/V aim ≤20 ms | BLOCKED | All four medians 10 ms and p95 17 ms. Software 1080p reached 23 ms |
| Physical sync and scanout | NOT TESTED | Requires independent instrumentation |

The candidate PNG decode completed at 34 ms and Slint construction at 506 ms. The candidate D3D11 native creation span was 232 ms after Slint. The 8K PNG decoded at 737 ms and reached media at 810 ms in a separate observation. No lower bound follows. Kept capability checks and driver ordering. No work was shifted to first interaction.

Four alternating 12-step cached runs per release used 400 ms intervals. The candidate p95 was 10.46 ms and maximum 11.25 ms against 37.21 and 125.39 ms. Background CPU varied between 30 and 65%. The difference cannot establish causation. Rapid 4K/8K requests showed that a cache-miss marker can consume an unrelated redraw. Do not use it as full-resolution latency.

The loaded nine-second playback controls analyzed [2,8) by source PTS and clock. In 720p software, 720p D3D11VA, 1080p software and 1080p D3D11VA order the startup drops were 1, 2, 1, 2 and steady clock maxima 20, 17, 23, 20 ms. Smaller 24, 25, 30, 50, 60 and variable-rate controls recorded 6, 1, 3, 2, 0, 3 late replacements. Retain all of them. No unexplained source gaps. Preserved scheduler policy and quality. CPU submission time cannot establish GPU completion or physical sync.

## Changes and evidence

| Commits | Outcome |
|---|---|
| 75cee89, 8c34783, 46bb970 | Reject incomplete SRT blocks, impossible QOI and binary Netpbm payloads, and unsupported non-Unicode native paths before lossy conversion. |
| c95a82f, 0c25dd7, 53e9507 | Recheck abandonment after hardware lease destruction. Bound playlist, cover and device jobs. Park paused music at full ring or EOF. |
| d92e46d | Refresh batch count and hold window close until writers finish. Cancel left nine published results from 32 inputs, all originals intact, no stages. |
| 5d6990e, 8de0b66 | Copy at most five paths for prefetch, reuse owned U8 resize buffers. Preserve typed high-depth storage. Clear gallery and platform warnings. |
| 7f2c4df | Deduplicate clamped WSOLA candidates. Six alternating debug test pairs reduced median process CPU from 1.039 to 0.867 s. No release latency claim. |
| c75b5d1 | Skip inactive masks and unused channels in FFmpeg grading. Seven raw RGB grids matched exactly. |
| e9e5092, da7e8e5 | Isolate fixture profiles, validate startup marks and source frame coverage, skip unadmitted sustained cases on request. |

On the same four-second 320×192 clip with shadows 0.66 and vignette 0.35, OpenH264 MP4 at 4,000 kb/s, the observed export fell from 50.046 to 21.269 s. Sampled FFmpeg CPU fell from 44.156 to 19.625 s. All 80 decoded frame hashes matched. This single comparison includes publication after discovery. Complex grades remain slow. [Export constraints](VIDEO_EXPORT.md) include verified H.264 IDR boundaries for partial copies, no HDR transcode and no sharpening. Linux export remains unverified as a complete workflow.

Eight-second settled observations recorded 1.56% of one logical core for paused video and no additional video underlays. Empty, static, paused music, settings and minimized observations recorded no CPU ticks. Longer wakeup checks remain open. Across 90 switches private MiB rose from 216 to 334 at switch 30 and 340 at switch 90. Handles moved from 1,051 to 1,041 and threads from 48 to 43. Six 8K fullscreen transitions restored the window. Rapid large-image navigation peaked at 1,060 MiB working set. Short observations cannot establish long-term memory stability.

## Verification and release limits

Windows formatting, locked all-target check, locked tests (411 passed, 16 ignored), strict all-target Clippy and locked release build passed. Strict Clippy initially rejected a gallery expression at 46bb970. The verified tree includes the correction at 8de0b66. Python passed 23 tests. Separate runs exercised 14 ignored functions across 20 real media checks, three audio checks and four export tests. Two clipboard tests require an isolated compositor. All 12 tested encoder/container pairs decoded independently. Ten release panel cases and two supplemental exports covered success, cancellation, close, changed source, collision and invalid boundaries.

Main 10 software planar and D3D11VA P010 application probes reproduced maximum RGB differences of one for the underlay and three for F12. Neutral image comparison was exact on the opaque fixture and combined corrections reached two codes, including forced tiling. See the [gamma-one limitation](COLOR_PIPELINE.md#video-file-export). Separate-process preferences, seek keys, nine VFR steps and three loops per backend, mixed navigation and truncated PNG, FLAC and MKV checks ran. No critical regression identified in independent review.

WSL2 passed a locked offline all-target check at 8de0b66 and targeted suites of 56 and 42 tests at c75b5d1 and 46bb970. A strict Main 10 run **failed** after a 1,500 ms VA-API open timeout. The native call finished late. A separate 48-frame monotonic run used software. Historical terminal shutdown timeouts remain unresolved. WSL v9fs rejected exclusive rename. A Linux temporary volume preserved 40 cut packets, then FFprobe 6 reported a −21 ms origin for a chapter fixture accepted at zero by version 8. The guard rejected it. Publication and boundary checks stay in place.

Native Linux, WSLg visual rendering, XWayland, native Wayland, physical HDR, disconnects, device loss, permanently blocked drivers, destructive storage faults and extended resource stability remain open. See the [roadmap](ROADMAP.md) for platform and distribution work. The separate review bundle records complete Git IDs, per-assignment evidence, logs, screenshots and debt.
