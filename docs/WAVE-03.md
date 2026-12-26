# Wave 03 · Image and audio completion

Development starts on dev at 6bc0d935940a0a1c1907864cde9d63ec9e1e217d. Wave 02 passed its tested functional scope. The owner authorized Wave 03 with unchanged performance debt.

## Image inventory at entry

| Assignment and state | Existing implementation and entry | Existing evidence and required work |
|---|---|---|
| 01 Partial | image_pass decode, media/exif, router, Open and I | zune JPEG, PNG, WebP, BMP, JXL, HDR and auxiliary formats. Exercise grayscale, alpha, high precision, orientation, ICC reporting, oversized and truncated inputs. TGA routing exceeds decoder support. |
| 02 Partial | gallery PrefetchCache, main ImageMailbox, router Playlist, arrows, filmstrip and slideshow | LRU, invalidation and natural sort tests. Check source changes, late promotion, failed opens and bounded thumbnail generation. |
| 03 Partial | image_edit Orientation, ImageEditor transform, crop, resize, straighten, fit, zoom, pan, fullscreen | Algebra, inverse, resize and transparent edge tests. Check aspect and user rotation against oriented proxies, tiles and export. |
| 04 Partial | gfx, image_edit, ImageEditor color, histogram and eyedropper | Neutral, individual correction, sample and histogram tests. Compare combined GPU and CPU results, sharpen, alpha and revision. |
| 05 Partial | ImageEditor snapshots, Compare, reset, undo, redo, copy/paste, LeaveImage | Existing checkpoint and file safeguards. Exercise proxy, Compare and navigation around edits and cancelled saves. |
| 06 Partial | image_edit export, Save and Save As | PNG, JPEG, BMP, WebP round trips and quality tests. Verify real encoders, precision, dimensions, transparency and metadata policy. |
| 07 Partial | batch run, files StagedFile, clipboard, context menu | Cancellation, collision and source identity tests. Check per-file failures, rename, copy, trash and stale inputs on temporary copies. |
| 08 Insufficiently verified | main.slint, hud, image_tools, filmstrip, info, inspector GPS and camera | Verify narrow layout, modals, shortcuts, popovers, selection and actual desktop rendering. |

## Audio inventory at entry

| Assignment and state | Existing implementation and entry | Existing evidence and required work |
|---|---|---|
| 09 Broken edges | audio_dec open_decoder, Player, Space and timeline | Real format and loop tests. Zero initial channel count, resampling tail, decode failure and seek need coverage on WAV, FLAC, MP3, AAC, Vorbis, Opus. |
| 10 Partial | dsp process_packet, EQ, preamp, volume, speed and pitch | Sine, WSOLA and biquad tests. Exercise transitions, extremes, invalid samples and limiter. |
| 11 Missing selection | output AudioOutput, Player ensure_output | Default CPAL only. Add asynchronous selection, preserve pause and position, verify failed choices and fallback. |
| 12 Partial | router Playlist, audio sidebar, repeat, shuffle, A/B | Traversal and remove tests. Check mixed folders, identity on mutation, shuffle history and queue actions. Assess local M3U and gapless separately. |
| 13 Partial | visualizer update, waveform request_waveform, tracklist cache, cover and spectrum | FFT and peak tests. Bound long tracks and stale work, check paused rendering and lightbox. |
| 14 Partial | AudioEditHistory, trim markers, fades, gain, normalize, preview, export | Compare PCM and preview, bound history, preserve dirty work across failure and mode changes. |
| 15 Partial | tags AudioMetadataTags, export get_available_export_formats, tag and export dialogs | Verify safe metadata writes, actual WAV depths and compressed encoder availability, cancellation, clipping and output validity. |
| 16 Insufficiently verified | audio_tools, audio_playlist, HUD and context menu | Exercise keyboard, focus, narrow windows, dialogs and engine projections. |

Session and source generations own async results. Image edits use shared immutable buffers and revision checkpoints. Music edits use source time before playback speed. File workers stage before publication. UI commands read engine state. The lead integrates main.rs, shared Slint, Git and verification. Specialists own distinct modules.

## Delivery and independent review

Twenty distinct Codex specialists handled the twenty assignments in batches through three worker slots. The lead owned shared callbacks, the index, BuildMgr and release verification. The table maps assignments to integrated work. Individual outcomes and platform limits follow separately.

| Assignment | Integrated work and reproduction |
|---|---|
| 01 Image sources | c5c1a22. Apply all eight EXIF orientations before previews, check dimensions, metadata bounds and channel lengths. Use an asymmetric RGBA16 fixture. |
| 02 Gallery | 522f798, 1567ab9. Bound neighbor work, invalidate thumbnails and restore the last clean image on failure. Navigate rapidly to a corrupt neighbor. |
| 03 Geometry | 1b5306a, b75e622. Align rotation direction, filter in premultiplied alpha, keep crop anchors inside the previous crop. Check single-pixel axes and aspect locks. |
| 04 GPU and sampling | bbb2a16. Share the sharpen rule for CPU export and sampling, move vignette to a uniform and include sharpen in histogram input. Test transparent borders, highlight masks and tiled output. |
| 05 Edit state | b75e622. Push history on successful worker completion and account for full-resolution replacements. Undo a bake after changing color. |
| 06 Encoders | 1a62211. Verify PNG low bytes and alpha, BMP V5 fields and lossless round trips. |
| 07 Batch and files | dd2899b, df59465. Recheck source identity and cancellation before publication. Test full progress queues and duplicate stems. A changed F2 suffix now opens Save As. |
| 08 Image UI | df59465. Inspector, filmstrip and modal adjustments. Exercise narrow views and file actions. |
| 09 Audio decoding | 795558a. Map multichannel inputs to stereo, handle invalid samples and finish resampling. Seek across the end of real tracks. |
| 10 DSP | 94c8d11. Smooth EQ transitions, check nonfinite input and packet boundaries with deterministic signals. |
| 11 Devices | 473bcb8. Open on a worker and adopt only the active request. Select an endpoint while paused and playing, then request an invalid ID. |
| 12 Queue | 580f84f, 5f6aa37. Keep music transport audio-only. Remove an inactive row and traverse shuffle after mutation. |
| 13 Visualization | 4c6a242. Bound waveform and artwork work and validate FFT bins. Replace a file while peaks are cached. |
| 14 Music editor | 318e807, 94c8d11, 0f53277, 9e3c97b. Check source-time fades, selection playback, trim entry and dirty state across export and undo. Compare actual WAV samples. |
| 15 Tags and export | 9e3c97b, 9a1e2c3. Check primary tags and artwork before replacement. Decode each advertised export with an independent tool. |
| 16 Music UI | 9a1e2c3, 5f6aa37, 473bcb8. Check scrollable dialogs, bitrate, output picker and queue removal. |
| 17 Integration | 1567ab9, 473bcb8. Revoke stale jobs, clear outgoing panels and reject failed open state. Alternate mixed-folder next and previous. |
| 18 Verification | 731af2d. Generate odd, oriented, transparent and high-depth inputs, tagged audio, multiple codec variants and independent references. |
| 19 Independent review | Reviewed the integrated changes and history through df59465. Findings and corrections below. |
| 20 Documentation and handoff | c6a49c9 and the final wave report. Reconcile workflow limits, prepare both review matrices and verify the external package with the lead. |

The reviewer found that an open request could lend its filename to F2 and overwrite commands before decode completed. An error could then redirect a dialog to the restored source. File commands now wait for a decoded identity and restoration closes both dialogs. Further findings concerned output adoption during source changes, stale audio metadata, selection resume near EOF, sharpening order, an output gear that skipped discovery and hidden panels that retained the HUD timer. The lead corrected these paths. The review also identified EOF replay reopening a replaced pathname. Reader recovery now rewinds a duplicate of the original session handle on the decoder worker. A deliberate replacement with a different sample rate exercises that case.

## Processing and scope

The [image pipeline](COLOR_PIPELINE.md#still-images) covers source precision, preview, export, metadata loss, sampling and alpha. The [music contract](DESIGN.md#music-editing-and-export) separates trim, overlapping linear fades, gain and peak normalization from playback EQ and speed. Explicit opt-in is required to include EQ and speed in stereo export. Output volume stays local to playback. The [architecture](ARCHITECTURE.md) describes the workers. No persisted device registry or second media engine was added.

Local M3U import and export remain deferred because a sorted directory queue cannot faithfully round-trip repeated paths, arbitrary order and relative entries across directories. True gapless needs prebuffered next-track ownership and sample-continuous handover. Current track replacement can have a gap. There is no arbitrary queue reordering or cover replacement UI. The source tag editor preserves primary artwork and rejects unsupported readback. Animated and multipage viewing, physical HDR and perceptual loudness normalization are outside the verified feature set.

## Verification

The integrated Windows release at `3c39436bfe677f0ab5b86551616368078889ae93` has SHA-256 `52dd9be6df048cda9fd1637eab0a853baa14c1dc017808e515a1a42a9186ca6d`. An independent review of the final delta confirmed that playback after replacement stays on the original handle and found no unresolved critical defect. All measurements below use generated inputs. All mutations used temporary copies or new output names.

| Check | Result and boundary |
|---|---|
| Windows Rust | Formatting, strict all-target Clippy, release build and 337 tests passed. Twelve ignored. Locked all-target check passed before the final two lint changes. BuildMgr declined the additional repeat after 1,369.622 s queued and 300.558 s admission. Cargo did not start for that repeat. |
| Windows fixtures | 20 media invocations plus three music invocations passed, including explicit CPAL output and invalid ID fallback, four real formats and seven export choices. The two clipboard mutation tests stayed isolated on Linux. |
| Windows desktop | Color, smoke, unsaved editing and mixed-mode groups passed. The release ran both ordinary and rapid navigation. Nine VFR steps and three A/B loops each on software and D3D11VA. No claim of physical presentation timing. |
| Video regression | Software YUV420P10LE and D3D11VA P010 application PNGs byte-identical. Maximum RGB error 1 on screen capture and 3 for four source snapshots. |
| WSL2 | 339 passed, 12 ignored with the replay fix. Two isolated Wayland clipboard tests passed. WSLg/XWayland debug app passed seven scenarios on repeat including software, VA-API P010 and NV12, invalid device fallback and audio. First audio capture timed out. The Linux tests preceded the final two lint-only edits. |
| WSL2 media | Two runs reached software fallback and a native shutdown timeout on the first hardware case. With LP_NUM_THREADS=2, all 18 cases passed, including 48 of 48 hardware frames in the short decode probe. Host load also changed. The timeouts remain a reliability investigation, with no established cause. |
| Python | 19 regression tests passed. Generated fixtures were checked independently with FFmpeg and ffprobe. |
| Unavailable | Native Linux desktop, native Wayland application, physical audio disconnect, physical GPU loss and physical HDR. XWayland in WSLg and virtual CPAL endpoints do not establish those behaviors. |

### Image and music evidence

The Windows app decoded and exported eleven independent 73 × 49 rasters (BMP, Farbfeld, Radiance HDR, JPEG XL, PAM, PFM, PGM, PNG, PPM, QOI, WebP). Separate fixtures verified oriented JPEG dimensions of 359 × 641, a clockwise rotation with exact alpha and color bytes, and exact 257 × 129 RGBA16 PNG samples. This does not certify every codec variant or round-trip precision for floating-point formats.

On the 1280 × 720 opaque reference, the initial GPU dump included frosted toolbar pixels. Every difference above three codes was confined to the toolbar rectangle. Opening the resize modal disables that glass pass before capture without changing the source or resizing it. Full-frame comparison then gave zero neutral error and mean absolute error 0.01904 with maximum 2 across 2,764,800 combined-correction RGB channels. Exactly 158 channels differed by two. The 256-pixel texture limit gave the same results. Alpha and EXIF checks are separate. See [the pipeline](COLOR_PIPELINE.md#still-images) for differences at other scales.

The release used Symphonia for stereo FLAC, MP3, AAC in M4A and Vorbis. Mono Opus used lazy FFmpeg fallback. Its Symphonia-only waveform was unavailable. The audio tests exercised stereo edit preview versus exported WAV, multi-rate resampling, finite samples, EQ, limiting, pitch and source replacement. The CLI independently decoded WAV16, WAV24, WAV float, FLAC, MP3, M4A and Ogg. This does not establish exact lossy priming, listening quality or tag fidelity across all containers. The device test found four CPAL endpoints and exercised a virtual cable and invalid selection with default fallback.

A separate Windows interaction run paused, resumed, advanced from FLAC to MP3, then used the actual music editor to change gain. Closing and cancelling kept the edit. Discard left the input hash unchanged. The review package includes 17 image and music captures and a video regression view. These show selected states at normal and narrow sizes. They do not verify every focus path, monitor scale or screen reader.

## Decisions

- **Image PASS for tested scope.** The checks cover decode, orientation, gallery, history, crop, inspection, GPU parity at 1:1, encoding and failed publication. ICC names remain informational. Exact display matching under arbitrary scaling, GPS launch, physical high-DPI multi-monitor interaction and native trash on Windows are unverified.
- **Music PASS for tested scope.** Bounded waveform and edit state, stereo preview, transport, metadata, device switching and the available encoders passed their checks. Physical hotplug, audio latency, unusual layouts and lossless propagation of every unknown tag remain unverified. Missing waveform and editing on FFmpeg-only input are explicit limits.
- **Cross-mode PASS for tested Windows behavior.** The integrated release, strict Clippy and tests passed. A repeat standalone check was blocked at admission. WSL2 results are qualified by the native timeouts above. No unresolved critical finding from independent review.
- **Performance BLOCKED for controlled comparison.** All 75 startup pairs were rejected. Cached navigation missed 10 ms in loaded diagnostics. The [comparison](PERFORMANCE.md#wave-03-release-comparison) keeps inherited debt visible. The host data neither confirm nor exclude a new material regression.

The next decision belongs to the owner. Consider Wave 04 for session and preference boundaries after reviewing these qualifications. Preserve failed samples and investigate WSLg recovery and loaded navigation in Wave 06. No further wave was started.
