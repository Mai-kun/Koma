# Rendering and playback decisions

## Desktop refinements in 0.1.4

An icon-only ActionButton measures only its artwork. The 24-unit close SVG is symmetric about (12,12). Keep the glyph centered within its hit target, including in compact editors. The shared menu row uses Design body text (15 logical pixels), 13-pixel shortcut hints, 12-pixel horizontal insets and a 36-pixel minimum row at 100%. Settings and media menus inherit the window font. Windows selects Segoe UI. Wrap long labels, clamp menus to the window and scroll when the available height is short. Both playback modes use SpeedPopover. The viewport and media zoom are independent of this scale.

General opens a nested file format manager without adding a navigation category. The installed helper queries Windows on demand and again when focus returns. It preserves draft changes on refresh. Apply commits the installed selection separately from profile saves. See [format coverage](FORMATS.md) and [Windows consent](DISTRIBUTION.md#file-types-and-defaults).

## Desktop changes in 0.1.5

The manager groups related suffixes within a media category. Category and family rows show none, partial or full selection. A partial selection toggles to full. A search expands matching groups. Group and bulk actions apply only to matches, while the summary counts all eligible, selected and confirmed default extensions. A query beginning with a dot uses prefix matching on suffixes. Searching for JPEG can also find JPEG XL, which stays separate from the JPEG family.

Both General and the manager activate a fixed Settings URI through ShellExecuteW. Koma checks the Windows build, per-user registration and installed owner path before asking for the application page. The fallback is the general Default Apps page. Shell activation, handler registration and effective default detection require separate checks. Only Windows can approve a change of default.

## Shared underlay

Slint owns the window and GL context. The transparent root lets the image or video pass draw before FemtoVG. A second swapchain would break ordering. GlStateGuard must cover setup work inside the render callback as well as drawing. The renderer must release borrowed texture views before replacing their backing storage. The GL state audit remains open for non-active units and failure paths.

## Video input contract

The allowlist in `src/render/video_pass.rs` limits the descriptor mapper to known, byte-aligned storage with uniform depth. `AVPixFmtDescriptor` is authoritative for plane index, step in bytes, component offset, shift and depth. Round subsampled dimensions up and validate row pitch. Negative linesizes address the last physical row first. Upload from the lowest address and set the flip flag. The cached texture owns storage. Keep libplacebo's returned sampling map until the next upload.

| Format | Effective storage | libplacebo sample depth / color depth / shift |
| --- | --- | --- |
| NV12 / NV21 | 8-bit Y, two-byte UV / VU | 8 / 8 / 0 |
| YUV420P10LE, planar 422/444 and GBRP10LE | 16-bit words, low ten bits | 16 / 10 / 0 |
| P010LE | 16-bit Y, four-byte UV pair, high ten bits | 16 / 10 / 6 |
| P016LE | Same step as P010, all bits used | 16 / 16 / 0 |
| RGB24 / BGR24 | Three ordered bytes | 8 / 8 / 0 |

An R16 UNORM sample divides a stored word by 65535. With limited levels, planar ten-bit codes require a factor of 64, while P010 already carries that left shift. Full range uses the full code maximum. Leave normalization to libplacebo and check sampled precision at upload.

**Metadata policy.** Prefer explicit MPEG or JPEG range. Untagged RGB, gray and YUVJ default to full, other YUV to limited. RGB uses the identity system. Supported YUV matrices include 601, 709, SMPTE 240M and BT.2020 CL/NCL. Missing or unsupported YUV matrices use 709 at width ≥1280 or height >576, otherwise 601. This is a fallback and can misidentify unusual content. Chroma location defaults to left, with offsets applied only on subsampled axes. SMPTE 431 and 432 distinguish DCI-P3 and Display P3. PQ, HLG, sRGB, linear and explicit gamma values have mappings. Other transfers use BT.1886. Mastering luminance uses the rational in cd/m². Verify stream side data separately from frame metadata.

The target is full-range RGB with BT.709 primaries and sRGB transfer. Display ICC is optional. libplacebo handles conversion to SDR. Neutral adjustments and compare bypass the extra color passes. Active edits use intermediate textures, then overlays. Compare can change geometry too. Never infer HDR display output from a PQ source.

## Video presentation

`VideoEdits` holds the applied source-relative crop, quarter turns, display-axis reflections, aspect mode, view and color. The on-screen crop outline is a draft. While editing, Auto fit shows the full oriented source without viewport zoom. Apply maps the draft through inverse reflection and rotation into normalized source axes. Cancel leaves history intact. Changing orientation later keeps the same source region.

At draw time the renderer maps that region into decoded pixel coordinates. Sample aspect scales the encoded horizontal axis before the combined metadata and user rotation. Auto fits the oriented result, Fill covers the window and clips overflow, and fixed aspect overrides reshape the destination. Zoom ranges from 100% to 400% in 25-point steps. Pan moves the enlarged destination within its overflow. Click the percentage to reset zoom and pan. The subtitle layer is composed after the video geometry and color passes. [Color verification](COLOR_PIPELINE.md) describes the two draw paths.

## Capture boundary

F12 takes a reference to the current decoded frame. A worker converts via swscale to full-resolution RGBA, then crops, orients, applies CPU color math and encodes PNG. Converting before an odd crop preserves the full-frame chroma phase at the cost of a full RGBA buffer. The pool must leave referenced storage untouched. The snapshot shares SDR matrix and range selection but omits display ICC, GPU tone mapping, user shaders, sharpening and subtitle overlays. BT.2020 CL is approximated by NCL in swscale. RGB conversions can ignore range flags. A PNG is not evidence of display parity.

Shift+F12 takes the decoded raster before any crop, metadata orientation, user transformation or adjustment. It still converts to 8-bit PNG.

The context menu's **Видео без интерфейса** command requests the next successful draw of the active video underlay. Pause for a specific frame. The GL owner checks source and seek serial before a single guarded read, before Slint draws. Source changes and seeks invalidate pending reads. Only owned bytes cross to the PNG worker. A five-second timeout covers a missing draw. All three commands share two save slots, staged publication and collision retry. Close and restart wait for publication. See [the capture matrix](COLOR_PIPELINE.md#video-reference-paths).

## Image revisions and file publication

The batch panel refreshes the source count when opened, when scanning completes and when the source changes. Submission rechecks the selection. Normal close stays blocked through cancellation until the coordinator reports completion after joining its writers. A progress count cannot establish that stages have been released.

An edit snapshot shares its pixels through an Arc. Baking creates a distinct buffer even at unchanged dimensions. Undo and redo each count shared buffers once against a 256 MiB budget and keep the latest step even when oversized. This budget excludes the active image, saved checkpoint, caches and concurrent jobs. Proxy upgrades must match the source version and dimensions.

The original is the decoded, [oriented image](COLOR_PIPELINE.md#still-images). A filmstrip preview cannot supply an edit snapshot. Rotation and reflection bake a new raster on a worker. A crop draft belongs to the revision and applied crop at the start of the drag. Cancel drops the draft, and a geometry change invalidates it. Fit, zoom and pan affect viewing only. Before a direct save replaces a source needed by proxy history, the worker obtains its full original pixels. Undo can then show the original without decoding the replacement file.

Before leaving a dirty image, Cancel keeps the document, Save As starts a copy and Discard resumes the pending action. Only a successful direct save advances the saved checkpoint. Direct save requires a supported suffix matching the decoded signature. Save As requires the exact selected format and an unused destination. Rename stays within the directory and cannot convert formats.

`files::StagedFile` writes and syncs a unique sibling before publication. Image and audio exports refuse existing destinations. Batch and F12 retry name collisions with a suffix. Direct image saves and audio tag writes replace an existing source after rechecking its identity, length and modification time. The commit lock serializes cooperating workers within this process. External changes between verification and rename remain possible. A file sync alone cannot guarantee directory durability across power loss. See [test cases](TESTING.md).

The staged file has its own identity from the reservation handle. Once the writer closes, publication and cleanup also check its recorded length and modification time. Leave an exchanged temporary file untouched. Batch cancellation is cooperative. Check after encoding and before each publication attempt, including collision retries. Already published files remain. The editor shares the pending file-operation flag so a slow rename or trash operation cannot accept new edits against the outgoing file.

Batch work decodes each source independently, optionally resizes with Lanczos3 and applies the selected color and straightening settings. A long-side limit only shrinks. Fixed dimensions can change aspect. The current document's crop and manual quarter turns are excluded. Workers recheck the source version before each publication attempt. A failed item leaves the rest of the batch eligible to run.

F2 renames in place when the extension stays the same. A different supported extension opens Save As and preserves the source. Delete uses the freedesktop trash layout or `gio trash`. Native Windows Recycle Bin integration is absent. Image copy encodes the edited revision as PNG for `wl-copy` or `xclip` on Linux, or a PowerShell bitmap conversion on Windows. Delivery to a helper cannot establish what another application will paste.

## Music queue and preview

The folder playlist can contain images, audio and video. During music playback, Previous and Next wrap among audio files. PageUp and PageDown step through the mixed queue. At audio EOF, repeat Off stops at the end of the audio order, All wraps and Track repeats the current item. Shuffle retains one permutation across wrap so Previous can retrace Next. With the same current path, a folder rescan preserves surviving paths in order and appends new ones. Removing another track hides it for the current folder. Opening it explicitly or leaving that folder clears the corresponding exclusion.

Multi-file opening keeps the supplied order across folders. Ctrl+L searches the current queue by path. Sorting changes the whole order and remaps the current occurrence and shuffle history. A filter only changes visible rows. Appending or sorting creates an explicit queue independent of folder discovery. The current queue lives in memory. Playing a [saved audio playlist](CONFIGURATION.md#saved-playlists-and-color-presets) creates a separate queue. Reordering the saved list leaves ongoing playback alone.

Track transitions can contain silence. EOF waits for queued audio to drain before the UI selects a successor. Loading a new track requires a callback to acknowledge the generation change with silence. Reusing an output device alone cannot deliver sample continuity.

Speed and EQ apply to playback separately from the edit history. Preview applies gain and linear fades on the source timeline, then changes speed, then applies EQ. A new gain or EQ setting transitions over about 5 ms. EQ provides ten bands and a preamp, each within ±12 dB. The active bank soft-clips magnitudes above 0.75. Bypass skips the preamp and clamps to full scale. Output volume and mute follow DSP in the [device callback](ARCHITECTURE.md#music-playback-and-output).

## Music editing and export

The editor requires a known positive duration. Selection playback clears A/B, seeks to the start and uses the decode worker's loop. The preview silences source samples outside the selected interval before speed processing. Scheduling and seek latency can still produce gaps. Closing the panel ends the preview and retains the edit state. Undo keeps up to 128 prior states for the track. A successful export marks the submitted state as the checkpoint. Later changes stay dirty. Failure or cancellation leaves the checkpoint unchanged. When leaving with pending edits, Export opens the dialog, Cancel stays and Discard continues the requested action.

Waveform, normalization and export share the worker-only reader in `src/audio/pcm.rs`. It tries Symphonia first. An unsupported open can use a single unambiguous audio stream through the [FFmpeg fallback](ARCHITECTURE.md#music-playback-and-output). The fallback retains source rate and channels and decodes the prefix sequentially for trim accuracy. Its waveform can cover multichannel input, but editing requires mono or stereo. Normalization and export require a declared sample rate and channel count. They round the time endpoints to source frames and decode the selection from the inclusive start to the exclusive end. The selected float PCM is limited to 256 MiB, about 11 min 39 s at 48 kHz stereo. The optional speed pass also rejects an estimated result above 256 MiB, so slow playback reduces the maximum selection length. Working buffers can require additional memory.

Fade lengths range from 0 to 10 seconds. Overlapping fades multiply. Normalize measures the largest absolute sample across channels after fades, before EQ, and replaces gain with a value targeting −0.1 dBFS within ±24 dB. Silence yields 0 dB gain. This is sample peak normalization. Subsequent EQ, rate changes and lossy encoding can change peaks. Optional EQ and speed export requires stereo and uses a snapshot of EQ, speed and pitch settings. Playback volume, mute and preview gain are excluded from that snapshot. The export worker applies the edit gain once.

| Output | Encoding contract |
| --- | --- |
| WAV | Rust writes RIFF PCM16 or PCM24 with full-scale clamping and rounding, or IEEE float32 which can retain values above full scale. Odd data lengths receive one pad byte. |
| FLAC, MP3, AAC in M4A | [CLI discovery](VIDEO_EXPORT.md#installed-cli-discovery) checks encoder and muxer pairs. FLAC uses `flac`, MP3 uses `libmp3lame` and M4A uses `ipod` with `aac_mf` in the Windows system profile or `aac` in the development reference. |
| Ogg | The external encoder is `libopus` if available, otherwise `libvorbis`, with the `ogg` muxer. |

Compressed export also requires the CLI's `fd` output protocol. The worker pipes float WAV into the child and directs output to a seekable staged handle. A format listing cannot guarantee a requested bitrate or channel layout. Cancellation is cooperative. The worker can terminate the encoder, checks for cancellation and verifies the source version before publishing to a new name with the selected extension. Source tags and artwork are not copied into exports.

Saving tags is a separate source replacement. Lofty edits the primary tag on a staged copy, then reads it back and checks the editable fields and pictures before replacement. Empty fields remove values. Changed track and disc numbers must be positive integers up to 65,535. Unsupported fields can make the save fail. The check covers the displayed fields and primary artwork, leaving other metadata fidelity dependent on the format and library.

## Timing and cancellation

A hardware opener can spend its remaining budget joining the previous device lease. Recheck abandonment and the deadline after that join, before entering native creation. A call already inside the driver retains its worker and ownership until it returns.

At startup, release the clock in `AfterRendering` when the initial frame was already due. A positive first timestamp needs the clock to run earlier. Keep the two-second escape for a missing frame and respect user pause. On Windows, request a due redraw through Winit to avoid a second timer in Slint 1.18. Rendering and swap still follow Slint's normal path.

One audio callback may make multiple frames due. Select the oldest due frame within the 20 ms lateness budget, allowing 1 ms early. Skip a late frame only if a replacement is due. If all due frames are late, draw the newest of them. A repeated draw may composite UI over the same uploaded planes. Report [changes of PTS and late replacements](PERFORMANCE.md) separately from the total number of draws.

For redraw requests, interpolate only within audio already submitted. Reserve the larger of one tick at the current speed and the last observed master increment within the lateness budget. Reset the estimate across generations, speed changes, pauses and new sources. Selection and drop accounting read the original clock. This reduces the three-frame rhythm seen at 60 fps with 10 ms output buffers without changing the real-time callback.

The playback clock advances from consumed audio at the speed attached to each stereo pair. Silent video and the tail after audio ends use wall time. A seek invalidates old output immediately. The producer stops writing the old generation before requesting a drain. CPAL acknowledges after discarding queued audio. The producer waits for that generation's acknowledgement before republishing. Video seek serials separately invalidate local lookahead, pending cues and EOF. Check [open issues](ROADMAP.md) before relying on frame or sample accuracy.

When hardware transfers fail at EOF, a short tail can end before the normal failure threshold. If the recovery queue still has packets, replay that bounded GOP in software and skip the already published prefix. Simulated transfer errors exercise this branch. Real device loss and recovery beyond the retained GOP need separate verification.

### Video navigation and synchronization

Timeline hover shows the pointer timestamp immediately. After a short pause, a separate worker requests a nearby source frame. It accounts for the video's signed origin, sample aspect and metadata rotation. Long GOPs, sparse indexes and variable frame times can affect the result. The preview excludes live edits and captions. Without a usable decoder or frame the timestamp remains available. Moving away retires the request without seeking the player.

For MPEG program streams, transport streams and FLV, demux can seek to an observed key packet's decode time to preserve preroll. The requested display time stays unchanged. Presentation uses the decoder's best timestamp, then frame PTS. If both are missing, use the previous presentation timestamp plus its known duration in stream ticks. With no duration, hold the previous timestamp. Seek, flush and software fallback clear the prediction. Never substitute packet DTS for presentation time.

Timeline movement previews a local pointer position and commits one seek on release. Ordinary seeks retain the requested clock even if the frame covering it began earlier. The seek target stays below the known duration. Frame stepping starts from the last displayed timestamp and searches decoded presentation order. The backward search seeks earlier to allow preroll, then chooses the last timestamp strictly below the anchor. Forward chooses the first strictly greater timestamp. Equal timestamps cannot be distinguished. Repeated commands while the search is pending coalesce. At resume, the player seeks to the selected timestamp to invalidate preroll audio before restarting output. Unusual keyframe indexes and damaged timestamps can limit accuracy.

At 0.25×–4×, the same speed control feeds the audio DSP and the video-only clock. Pitch preservation uses WSOLA with a common alignment for both channels. The stronger channel supplies the phase match. With pitch preservation off, changing speed changes pitch. Already buffered samples retain their production speed during a rate change.

Audio and subtitle offsets use signed media milliseconds from −2,000 to +2,000. Positive plays later. At 2×, +500 ms corresponds to 250 ms of wall time. Audio alignment inserts silence or trims samples before the rate processor. A change to active audio delay seeks at the current position. Subtitle lookup subtracts the delay from the current media clock. Seeking includes preroll for delayed packets. Embedded cues crossing a seek or requiring more lookahead than the demuxer provides can still be missed. Offsets follow track replacement within a video and reset on a new file.

One loop marker alone is inert. With B at least 100 ms after A, playing through B seeks back to A, including after a seek past B. A seek before A plays forward normally. The segment takes precedence over file or playlist repeat. The loop uses a generation change and can have a gap at the boundary. With no next item or repeat the player parks the current video at zero, paused.

## Native sources checked

The legacy MinGW script pins the references below. Wave 01.1 uses [MSVC DLLs](../BUILDING.md) with generated bindings. The [7.387 OpenGL loader](https://raw.githubusercontent.com/haasn/libplacebo/v7.387.0/src/opengl/context.c) resolves function pointers during creation. Koma keeps the Slint callback wrapper alive through that call. See [color validation](COLOR_PIPELINE.md). Runtime versions can differ. Check the installed headers and generated bindings for each target.

- [FFmpeg descriptors](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n7.1.1/libavutil/pixdesc.c), [frame properties](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n7.1.1/libavutil/frame.h) and [swscale](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n7.1.1/libswscale/swscale.h)
- [libplacebo bit encoding](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/include/libplacebo/colorspace.h), [normalization and chroma](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/colorspace.c), [texture selection](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/utils/upload.c), [renderer inference](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/renderer.c) and [reference AVFrame mapper](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/include/libplacebo/utils/libav_internal.h)

## Interaction and persistence

A keyboard press resolves to a stable scoped action after the focus handler filters tool and modal input. Buttons, menus and accelerators share the existing callbacks. The player supplies relative seek origins and output levels. Settings changes project back into the overlay and relevant controls. [Preferences and recovery](CONFIGURATION.md) describe reset, defaults and storage. Active edits and stream indices remain session-local.

For playback restoration, an absolute local path locates a candidate. A matching file version and duration qualify the bookmark. A possible music bookmark holds the new clock paused until the decoder reports the source. A newer seek takes precedence. Selection of another audio output or video stream must preserve the ongoing clock independently of the bookmark. A recent-file command uses the same unsaved-edit gate as a new open.

## Offline video boundary

A [video export request](VIDEO_EXPORT.md) owns the source identity established during playback open, separately stamped external inputs, selected streams, trim interval, accepted edit snapshot, output policies and destination. The worker verifies the signed origin by rescaling the selected video's start ticks to microseconds with nearest rounding and ties away from zero. Quick checks exact packet boundaries by rational comparison. Advanced trims decoded presentation timestamps and retimes audio and cues to the same selection.

The worker launches tools by absolute path with structured arguments and restricts source protocols and demuxers. For subtitle burn-in it uses a generated relative scratch filename. User paths and cue text stay outside the filter expression. `StagedFile::write` supplies the seekable output handle. Only a verified stage can reach `publish_new`. Cancellation stops the owned child and waits for cleanup. See [publication limits](VIDEO_EXPORT.md#verification-and-publication) and the [original design proposal](EXPORT_READINESS.md).

## System actions

OS playback actions target the current session and remain subject to modal and unsaved-edit checks. Automatic installation waits for an approved close. Explicit Update and Restart requests the same guarded close after verification. Neither path cancels an active export. Default app selection always belongs to the user. See [distribution](DISTRIBUTION.md).

The empty window exposes Settings alongside Open. Settings actions have keyboard focus outlines and semantic labels. General contains Default Apps. Updates owns policy, verification status and pending installation. About links to project information. Keep cancellation distinct from disabling future checks. The interface remains primarily Russian. Accessibility semantics require separate assistive-technology qualification.

## Windows installer

Use the Koma mark from packaging/assets/Koma.svg, Segoe UI, blue selection and action colors, mint confirmation and a distinct removal action. Start with the Windows app theme and UI language. Use Russian for ru cultures and English otherwise. The theme and language controls affect only the current setup session. Keep the system frame, high-contrast palette, native control semantics, keyboard focus and a reachable action area. Wrap translation text and let the body scroll on short displays. Avoid fixed label heights.

Interactive setup uses .NET Framework 4.8 WPF. Only the trusted embedded resource dictionary can supply control templates. Show the version, media registration cards, desktop shortcut, consent explanation, update policy and license on one page. Show the fixed per-user folder and first launch settings on demand. A fresh interactive install selects all three types and offers Windows Default Apps. Registration alone does not choose a default. Preserve existing choices during upgrade. Let the user open Koma or finish after setup.

Run installation and shell operations on a dedicated STA. Keep the mutex, COM calls and rollback on that worker. The UI displays measured extraction bytes as a percentage of archive content. Use indeterminate progress for checks and other phases. Cancellation must win an atomic decision before swap, predecessor retirement, recovery or removal. Never interrupt cleanup. Silent operation must skip the presentation and keep the helper contract. See [installer verification](TESTING.md#installer-presentation).

Before publication capture the actual compiled fresh setup in light and dark themes, English and Russian, advanced options, extraction, completion, upgrade, reinstall, uninstall, conflict and prerequisite error. Capture keyboard focus and 96, 120, 144 and 192 DPI output. Distinguish rasterization tests from moving between physical monitors. Require independent visual review of spacing, contrast, truncation, action sizing, branding and control states. Correct defects and repeat affected captures. Use disposable profiles and omit private locations.

## Desktop surfaces

Use the shared Design roles in ui/controls.slint. At 100%, Settings uses 24px page titles, 17px section headings, 15px labels and values and 14px supporting copy. Windows selects installed Segoe UI. Keep the platform default elsewhere. Favor 8px spacing units, 40px controls, 24px content margins and a solid ink surface over moving media. Use blue for selection, a mint keyboard outline and pink for destructive actions. Keep technical overlays compact.

On wide and tall windows the nine categories share a 224px navigation rail. Below 780 × 540 logical pixels of panel space at normal UI scale, use the same page model in a selector. Below 490px of row space, stack labels over editors. Keep the close button and save/reset actions outside the scrolling page. Always test long Cyrillic labels at the largest text setting.

Center an icon and label as one unit. Anchor the SVG to the start of its reserved slot and center both elements vertically, even at fractional DPI. Preserve accessible names, keyboard activation, disabled states and visible focus.

Use native chrome by default. Frameless mode owns one Koma titlebar outside fullscreen. Pinning it reserves a 36px header in the HUD. Overlay mode reveals it at the top edge. Keep the native title limited to the media basename, edit indicator and Koma.
