# Wave 05 · Windows integration and video export

## Scope and Git history

Started on dev at fb25c7ae00b98005277cbe4f08f91250e80357e6. Wave 04 production b6e5062 and the starting tree differ only in documentation. Treat 3ccb25c and its repair 7a030e7 as a single historical review unit. The former omitted required player accessors and callback scope changes. History was preserved.

Twenty specialists worked in batches, including separate independent review and handoff assignments. The integration lead checked staged paths and hunks, unstaged changes, index whitespace and the materialized native inputs. The following local commits preceded this report.

| Revision | Scope | Verification |
| --- | --- | --- |
| d3bbfa8 | Deterministic fixtures and independent checker | Fresh generation with frame-level tags and source checks. No change to native inputs. |
| 2174fed | Native window restore on first redraw | Locked development build, strict lint and seven-process restart |
| 578f774 | Local inputs, child ownership, packet copy and exclusive publication | Locked all-target check, 19 focused tests and separately decoded worker copies |
| 7f20f3b | Software and hardware encoding, timing, tracks, geometry, color and jobs | 41 focused tests, separately invoked CLI cases and 22 independently checked transcodes |
| 284e69b | Trim and export UI, keyboard scope and shutdown | Final native checks on staged tree 46a30695f40a4db663477e6941f9a84314ff8328, then release build at the matching commit |

The production commit is 284e69b293e5d3766292c285dca2339093155e3f. This documentation update leaves production inputs unchanged. The external bundle records final HEAD, the patch replay, all verification logs, specialist reports, source archive and checksums. No remote push.

## Wave 04 integration gate · PASS after correction

The interrupted log had no exit marker. The executable on disk matched the earlier Wave 03 base. One locked release build of fb25c7a completed in 2,988.42 seconds. It launched and shut down, opened settings without media, changed and reset F6, switched image → Symphonia FLAC → video and passed software seeks and the Main 10 comparison. A saved 794 × 601 client initially reopened at 800 × 600. Moving restoration to the first native redraw fixed the regression. Both the corrected development build and final release passed the original restart harness, including video and music resume, same-path replacement, recent history and malformed or future preferences. The release repeated the settings, shortcut and mode sequence without starting export probes.

## Windows verification

Windows MSVC, Ryzen 5 2600, GTX 1660 SUPER, driver 32.0.16.1088. Used the staged target/wave011 shell, isolated absolute KOMA_HOME and disposable fixtures. BuildMgr balanced admission and a single Cargo worker applied to compiling commands because the shared host repeatedly reported low memory headroom. The commands below record those runs. No interrupted Linux suite or historical benchmark was restarted.

| Command or fixture | Result |
| --- | --- |
| cargo fmt --all -- --check | PASS |
| cargo check --locked --all-targets -j 1 | PASS |
| cargo test --locked -j 1 | PASS · 401 passed, 16 ignored by default |
| cargo clippy --locked --all-targets -j 1 -- -D warnings | PASS |
| cargo build --locked --release -j 1 | PASS · 34 min 14 s in Cargo, 2,056.94 s managed execution |
| python -B -m unittest discover -s scripts | PASS · 19 |
| Prebuilt ignored export tests | PASS · four including discovery and real worker cases |
| Existing prebuilt media and audio cases | PASS · 20 media and three audio invocations including a virtual endpoint and invalid-device fallback |
| Original video color regression | PASS · software yuv420p10le and D3D11VA p010le. Maximum underlay error one code, F12 three codes. |

Release SHA-256 is 3960de9fe7ba14788d06dd4fae233dafc6f2ac9370d91799867056832944f493. See [testing](TESTING.md#wave-05-video-export) and the external verification record for commands. Failed intermediate runs remain in the evidence. These included the original window failure, a capture driver expecting two actions from one terminating dump process, an unsuitable tempo prototype, a separate timed-out prototype, a Windows-only mutable binding, a decimal parser type error and missed synthetic UI events. An unchanged module timestamp first reused a Quick-only test binary. That result was excluded and fresh compilation verified by test names and counts.

## Supported scope and verification

[The operating guide](VIDEO_EXPORT.md) describes exact restrictions. One paired external FFmpeg and ffprobe backend preserves lazy native playback. The staged n8.1.4-43-gfc652537fd-20261219 pair passed seekable descriptor tests. This pair was absent from the ordinary shell PATH. Use a trusted launch environment. Runtime trials, mux checks and first-frame decoding guard output. Independent full fixture decodes are separate.

- **Quick · PASS for tested copies.** H.264 MP4 [1,3) retained all 40 packets. A one-microsecond shift was rejected. Whole VFR MKV retained 48 packets, selected French AAC, forced SubRip and two chapters. No transcoding fallback. Arbitrary partial copies, B-frame cuts and partial audio are excluded.
- **Advanced · PASS for tested encoding profiles.** OpenH264 and Kvazaar in MP4 and MKV, VP9 and libaom AV1 in MKV and WebM, NVENC H.264 and HEVC in MP4 and MKV. Each two-second VFR output retained 24 pictures with zero relative PTS error. MP4 AV1 lost chroma location in prototype tests and remains excluded. QSV, AMF and AV1 NVENC failed initialization trials. x264 and x265 were absent.
- **Timing and geometry · PASS on fixtures.** Tested B-frames, a +3 s start, a one-picture interval and an empty interval. Rotation with nonsquare pixels, asymmetric crop with reflection and odd input resized to 300 × 180 decoded as expected. Frame spacing and final container duration are separate. A 2× clip reported 1.025 s for a 1 s target. One VFR burn reported 1.950 s for 2 s.
- **Color · PASS for the tested SDR subset.** Two opaque RGB grids matched reference math with zero maximum code error before compression. The brightness-only encode had worst-frame thumbnail RGB mean absolute error 0.8971 codes. Eleven operations are supported. Sharpening and Fill block export. No display ICC or hooks. A desktop Quick remux of PQ FFV1 preserved all 80 packets and 10-bit BT.2020 PQ tags. HDR encoding, tone mapping and physical HDR remain outside verification.
- **Audio, subtitles and chapters · PASS for tested selections.** Replacement pulses at 250 and 1,250 ms, speed and delay pulses at 425 and 925 ms. Speed changes pitch. Checked embedded and external text, clipped cue boundaries, a decoded burn mask and selected chapter preservation. No advanced chapter retention, ASS, embedded font or bitmap support.
- **Safety · PASS on disposable fixtures.** Existing and racing destination, replaced stage, source and sidecar changes, cancellation, short writes and worker shutdown. No original media was modified. Physical disk exhaustion, abrupt power loss, every possible filesystem race and native-dialog cancellation were not verified.

## Release application and resources

**PASS for the exercised Windows scope.** Fifteen release desktop cases covered the Quick and Advanced panels, track choices, the encoder menu, a narrow client, sharpening rejection, export, failure, progress and close. A keyboard-layout error in the original automation prevented decimal entry. The corrected driver submitted 1.5–3 s and the worker rejected the non-IDR cut. The application published no file after cancellation, cancel-on-close, a destination collision or a source stamp change. Cancellation was observed within 397 ms including synthetic input delivery.

Independent release audits verified whole and partial H.264 copies, PQ FFV1, a two-second OpenH264 and AAC trim, edited geometry and NVIDIA H.264. The six cases had zero observed relative PTS error. A seventh output decoded fully after the player switched to a still during processing. The image displayed an active badge, then completion, without retargeting the export. The native file chooser and reveal action were not driven. Advanced replacement and caption policies were exercised through the production worker.

| Release fixture | Media s | Submit to publication s | Koma MiB | FFmpeg MiB |
| --- | ---: | ---: | ---: | ---: |
| H.264 Quick cut | 2 | 1.220 | 127.51 | 23.00 |
| OpenH264 and AAC | 2 | 0.642 | 133.46 | 30.17 |
| H.264 NVENC | 4 | 0.856 | 128.01 | 142.83 |
| OpenH264, shadows and vignette | 4 | 44.776 | 132.23 | 31.14 |

Single 320 × 192 observations after discovery. Memory is sampled peak working set at 100 ms by process role, excluding missed short children. The slow combined RGB expression achieved only 0.089 media seconds per elapsed second. The UI remained interactive. The worker streams through the encoder and stops UI progress polling on completion. Long-run memory and GPU utilization were not measured.

The independent reviewer checked the integrated sources, staging, release logs and output evidence. Preliminary findings about track eligibility, side data, retry and chooser status were addressed. No confirmed critical blocker remained. See [the roadmap](ROADMAP.md) for all retained debt.

**NOT TESTED** in this wave were controlled startup, cached navigation, high-rate drop acceptance, WSL2, native Linux and Wayland, physical HDR, disconnect and GPU loss. Preserve previous Linux timeout findings. Wave 06 should profile expensive RGB expressions and long-file memory, verify cancellation on slow media, extend timing and container coverage and repeat controlled performance and platform acceptance. No Wave 06 work was started.
