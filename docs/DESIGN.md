# Rendering and playback decisions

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

Shift+F12 takes the decoded raster before any crop, metadata orientation, user transformation or adjustment. It still converts to 8-bit PNG. Both actions use the same staged publication and collision retry logic. Two save slots bound outstanding frame references and PNG workers. Wait for save confirmation before closing the application.

## Image revisions and file publication

An edit snapshot shares its pixels through an Arc. Baking creates a distinct buffer even at unchanged dimensions. Undo and redo each count shared buffers once against a 256 MiB budget and keep the latest step even when oversized. This budget excludes the active image, saved checkpoint, caches and concurrent jobs. Proxy upgrades must match the source version and dimensions.

Before leaving a dirty image, Cancel keeps the document, Save As starts a copy and Discard resumes the pending action. Only a successful direct save advances the saved checkpoint. Direct save requires a supported suffix matching the decoded signature. Save As requires the exact selected format and an unused destination. Rename stays within the directory and cannot convert formats.

`files::StagedFile` writes and syncs a unique sibling before publication. Image and audio exports refuse existing destinations. Batch and F12 retry name collisions with a suffix. Direct image saves and audio tag writes replace an existing source after rechecking its identity, length and modification time. The commit lock serializes cooperating workers within this process. External changes between verification and rename remain possible. A file sync alone cannot guarantee directory durability across power loss. See [test cases](TESTING.md).

The staged file has its own identity from the reservation handle. Once the writer closes, publication and cleanup also check its recorded length and modification time. Leave an exchanged temporary file untouched. Batch cancellation is cooperative. Check after encoding and before each publication attempt, including collision retries. Already published files remain. The editor shares the pending file-operation flag so a slow rename or trash operation cannot accept new edits against the outgoing file.

## Timing and cancellation

At startup, release the clock in `AfterRendering` when the initial frame was already due. A positive first timestamp needs the clock to run earlier. Keep the two-second escape for a missing frame and respect user pause. On Windows, request a due redraw through Winit to avoid a second timer in Slint 1.18. Rendering and swap still follow Slint's normal path.

One audio callback may make multiple frames due. Select the oldest due frame within the 20 ms lateness budget, allowing 1 ms early. Skip a late frame only if a replacement is due. If all due frames are late, draw the newest of them. A repeated draw may composite UI over the same uploaded planes. Report [changes of PTS and late replacements](PERFORMANCE.md) separately from the total number of draws.

For redraw requests, interpolate only within audio already submitted. Reserve the larger of one tick at the current speed and the last observed master increment within the lateness budget. Reset the estimate across generations, speed changes, pauses and new sources. Selection and drop accounting read the original clock. This reduces the three-frame rhythm seen at 60 fps with 10 ms output buffers without changing the real-time callback.

The playback clock advances from consumed audio at the speed attached to each stereo pair. Silent video and the tail after audio ends use wall time. A seek invalidates old output immediately. The producer stops writing the old generation before requesting a drain. CPAL acknowledges after discarding queued audio. The producer waits for that generation's acknowledgement before republishing. Video seek serials separately invalidate local lookahead, pending cues and EOF. Check [open issues](ROADMAP.md) before relying on frame or sample accuracy.

When hardware transfers fail at EOF, a short tail can end before the normal failure threshold. If the recovery queue still has packets, replay that bounded GOP in software and skip the already published prefix. Simulated transfer errors exercise this branch. Real device loss and recovery beyond the retained GOP need separate verification.

### Video navigation and synchronization

Timeline movement previews a local pointer position and commits one seek on release. Ordinary seeks retain the requested clock even if the frame covering it began earlier. The seek target stays below the known duration. Frame stepping starts from the last displayed timestamp and searches decoded presentation order. The backward search seeks earlier to allow preroll, then chooses the last timestamp strictly below the anchor. Forward chooses the first strictly greater timestamp. Equal timestamps cannot be distinguished. Repeated commands while the search is pending coalesce. At resume, the player seeks to the selected timestamp to invalidate preroll audio before restarting output. Unusual keyframe indexes and damaged timestamps can limit accuracy.

At 0.25×–4×, the same speed control feeds the audio DSP and the video-only clock. Pitch preservation uses WSOLA with a common alignment for both channels. The stronger channel supplies the phase match. With pitch preservation off, changing speed changes pitch. Already buffered samples retain their production speed during a rate change.

Audio and subtitle offsets use signed media milliseconds from −2,000 to +2,000. Positive plays later. At 2×, +500 ms corresponds to 250 ms of wall time. Audio alignment inserts silence or trims samples before the rate processor. A change to active audio delay seeks at the current position. Subtitle lookup subtracts the delay from the current media clock. Seeking includes preroll for delayed packets. Embedded cues crossing a seek or requiring more lookahead than the demuxer provides can still be missed. Offsets follow track replacement within a video and reset on a new file.

One loop marker alone is inert. With B at least 100 ms after A, playing through B seeks back to A, including after a seek past B. A seek before A plays forward normally. The segment takes precedence over file or playlist repeat. The loop uses a generation change and can have a gap at the boundary. With no next item or repeat the player parks the current video at zero, paused.

## Native sources checked

The legacy MinGW script pins the references below. Wave 01.1 uses [MSVC DLLs](../BUILDING.md) with generated bindings. The [7.387 OpenGL loader](https://raw.githubusercontent.com/haasn/libplacebo/v7.387.0/src/opengl/context.c) resolves function pointers during creation. Koma keeps the Slint callback wrapper alive through that call. See [color validation](COLOR_PIPELINE.md). Runtime versions can differ. Check the installed headers and generated bindings for each target.

- [FFmpeg descriptors](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n7.1.1/libavutil/pixdesc.c), [frame properties](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n7.1.1/libavutil/frame.h) and [swscale](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n7.1.1/libswscale/swscale.h)
- [libplacebo bit encoding](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/include/libplacebo/colorspace.h), [normalization and chroma](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/colorspace.c), [texture selection](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/utils/upload.c), [renderer inference](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/renderer.c) and [reference AVFrame mapper](https://raw.githubusercontent.com/haasn/libplacebo/v7.351.0/src/include/libplacebo/utils/libav_internal.h)
