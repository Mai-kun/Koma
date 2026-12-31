# Video trim and export

Use [Ctrl+E](CONFIGURATION.md#keyboard-controls), **Экспорт** on the video toolbar or **Обрезка и экспорт** in the context menu. Koma needs a local video with a known duration, a verified source identity and a [compatible FFmpeg CLI](../BUILDING.md#video-export-tools). Wait for track changes to finish. Apply or discard a crop in the player first.

## Select a range on the playback timeline

- Use the single **Trim** button on the video toolbar to show or hide the two timeline grips. Drag either grip to select an interval. The existing rebindable `[` and `]` shortcuts set the start or end to the current media position and reveal the grips; they do not enable repeat. Ordinary timeline scrubbing outside the grips still seeks.
- The video session owns one exact integer-microsecond range. Its end is exclusive. A new source or replacement video session resets it to the full duration. Seeking, pausing, hiding the grips, edits and closing the export panel do not erase it. No independent export markers or editable time fields remain.
- While trim is active, the ordinary video repeat button toggles selected-range repeat without changing the selection. Enabling repeat outside the range seeks to its start; playback loops at the selected end. Ordinary repeat settings are retained for use outside trim mode. Reset restores the full interval and switches range repeat off. Range repeat requires at least 100 ms; very short videos can retain their full interval without range repeat. Audio A/B controls are separate.
- A non-full selection or actual exportable video edits highlight Export. Viewport zoom, pan, comparison, repeat alone and a full unedited interval do not. Export uses the selected interval whether or not its grips are visible.

## Export the selection

1. Open Export. The read-only start, end and selected duration reflect the current timeline. Time labels are shown to milliseconds for readability; the submitted interval retains the exact microseconds. Change the range on the player timeline, then reopen Export.
2. The simple default **Auto** form chooses a conservative, verified transcode profile up front. It prefers MP4 and H.264 where a supported encoder passes runtime capability checks, otherwise another eligible verified container/encoder. This build encodes even full-length selections because static metadata cannot prove packet-copy eligibility. Auto never attempts an unsafe copy and then silently retries as an encode.
3. Auto uses the actual selected video and active embedded audio/subtitle tracks, with original edited geometry, normal speed, zero extra shifts, no burn-in and reasonable quality defaults. Returning from manual settings does not inherit manual resize, speed, mute, delay or other export overrides. Auto supports one active audio and one active subtitle track; additional tracks are excluded from Auto and can be selected explicitly in Transcode. Explicit external subtitles require manual selection. Unsupported inputs or missing compatible capabilities fail with guidance rather than silently resizing, downmixing or dropping selected tracks.
4. Expand **Дополнительно** (Advanced options) to explicitly choose Copy or Transcode, container, available encoder, tracks, quality/bitrate, resize, speed, track shifts and other applicable options. Existing Quick packet-copy restrictions are unchanged. Some checks require reopening the input on the worker, so a form eligible at submission can still fail those checks.
5. The suggested destination is an unused sibling name ending in `-export` (or `-export-2`, etc.) with the selected extension. Use the file picker to select a different path. Auto suggestions are refreshed for the current container and subsequent submissions; an explicitly chosen path is not silently renamed or overwritten. Submit with the single **Экспорт** action.
6. Hide the panel to continue viewing or switch media. Click the status badge to return. Use the cancel action to stop. A native file chooser must be dismissed separately. After success, reveal the published file in its folder. When closing Koma during a job, continue in the open application or cancel and exit.

## Quick packet copy

Manual Copy remuxes selected streams from the MOV/MP4 or Matroska/WebM families. It accepts at most one embedded audio and one embedded soft subtitle track with zero offsets; additional selections are rejected, never dropped. It preserves encoded samples without decoding them for processing. The container, packet framing and timestamp representation can change. Accepted crop, rotation, reflection, aspect and color edits require Transcode. View zoom and pan have no export effect. There is no automatic conversion after an incompatible selection.

| Output | Video | Optional audio | Optional soft subtitles |
| --- | --- | --- | --- |
| MP4 | H.264, HEVC, AV1 | AAC | MOV text |
| MKV | H.264, HEVC, AV1, VP9, FFV1 | AAC, Opus, Vorbis, FLAC, MP3 | SubRip |
| WebM | VP9, AV1 | Opus, Vorbis | None |

These are compatibility checks. The local muxer and final metadata checks can restrict them further. A display matrix requires MP4 output. Whole-file copies can retain chapters in MKV when both the container and video start at zero. Global metadata, attachments and additional tracks are excluded. Koma requests the selected streams' default and forced flags. Containers can impose defaults.

**Partial copies are video only.** Choose H.264 in the MP4 family with `avc1`, four-byte NAL lengths, no B-frames and a zero start for both video and container. Disable audio, subtitles and chapters. The worker checks exact presentation and decode timestamps, packet flags and IDR slices at both boundaries. The exact stream end also qualifies as the out point. A keyframe flag alone can describe a recovery point with earlier dependencies. Unproven cuts fail without rounding to another frame. Output must start at zero and the declared duration must be within 1 ms of the selected interval. For other boundaries, select Transcode.

## Advanced transcoding

Koma decodes from the beginning with original timestamps, including earlier reference frames. It selects pictures whose presentation times relative to the signed video origin lie in `[start, end)`. This can take time for a short clip near the end. On the filter clock, output time is `(media time − start) / speed`. A first picture after the in point retains that initial gap. Frame spacing follows the input, including variable frame rates. Muxer rounding, codec delay and the duration of the last picture can affect reported timing. An interval with no pictures fails.

| Encoder candidates | Containers | Quality option | Faster / normal / slower |
| --- | --- | --- | --- |
| H.264 via OpenH264 | MP4, MKV | Bitrate only, frame skipping disabled | Fixed |
| HEVC via Kvazaar | MP4, MKV | QP | ultrafast / fast / medium |
| VP9 via libvpx | MKV, WebM | CRF | CPU-used 5 / 3 / 1 |
| AV1 via libaom | MKV, WebM | CRF | CPU-used 8 / 6 / 4 |
| H.264 or HEVC via NVIDIA NVENC | MP4, MKV | CQ with variable bitrate | p2 / p4 / p6 |

Only encoder and container pairs passing a short runtime trial are offered. The trial uses 320 × 192 limited-range BT.709 video. A successful trial cannot guarantee every size, preset, device state or bitrate. If hardware fails, select a software option explicitly. Other hardware encoders and x264/x265 profiles are outside this set.

Enter a target of 1–200,000 kb/s or, where available, a quality value of 1–51. Lower numbers request higher quality. Clear quality to return to bitrate. Rate targets can be missed, particularly on very short clips. Quality values are specific to each encoder.

### Picture and color

The worker takes the accepted edits even during Compare. It expands chroma before spatial edits, crops in source coordinates by flooring each pixel edge, applies the combined metadata and user quarter-turns once, then reflects along display axes. Output rotation is cleared. Mirrored or skewed source matrices are unsupported.

Leave both dimensions blank to retain the cropped and oriented raster. For Lanczos resize, enter both dimensions. Output requires even axes of 2–4096 pixels and at least 160 × 144 for NVENC. An odd crop can be retained by entering even output dimensions. Input limits are 8192 pixels per axis and 33,177,600 pixels total. Rotation and resizing account for sample aspect ratio. Auto preserves the resulting display proportions. Fixed ratios set display aspect. Window-dependent Fill is unsupported.

Advanced produces limited-range 8-bit SDR YUV 4:2:0. [Color policy](COLOR_PIPELINE.md#video-file-export) describes eligible inputs and supported corrections. Sharpening uses the final output dimensions after geometry and before point corrections. Viewport scale can change how strong an edge looks in playback. Sharpening, saturation, shadows, highlights, sepia and vignette can be slow because FFmpeg evaluates expressions for each pixel. PQ, HLG, wide-gamut and high-bit-depth material can only use compatible Quick copies. HDR transcoding and tone mapping remain unavailable. Timeline hover previews a source frame. Verify exported edits by decoding the output.

### Sound, subtitles and chapters

Separate SRT cues with blank lines. Koma rejects malformed timing blocks and merged cues to avoid silently publishing partial subtitles.

- Choose up to eight ordered audio tracks: embedded tracks or local replacements containing exactly one audio stream. Omit audio by selecting no rows; duplicate sources are rejected. Replacement time zero aligns with video time zero, even when trimming. Transcode accepts mono or stereo, resamples to 48 kHz and uses AAC for MP4 or Opus for MKV/WebM at 64-256 kb/s per track. The effective codec is disclosed before export. It trims excess audio and pads short audio to the selected sample count. Windows system AAC in MP4 adds a 1024-sample silent preroll and verifies the recorded leading skip, zero stream origin and bounded duration before publication; failure prevents publication. Codec tail padding can still affect decoded length.
- Choose 0.5×, 1×, 1.5× or 2×. Speed changes pitch. Separate audio and subtitle shifts accept ±60,000 ms in source time. Positive values delay a track before speed conversion. Koma excludes playback speed, delays, device, mute, volume, EQ and pitch preferences.
- Select up to eight ordered embedded SubRip or external UTF-8 SRT tracks timed from video zero, each with its own offset and Soft or Burn mode. At most one track can be burned; other selected soft tracks remain separate. Cues crossing a boundary are clipped, retimed and rounded to milliseconds. Empty selections fail. Soft output uses MOV text in MP4, SubRip in MKV and WebVTT in WebM. Koma requests three-letter language tags and default/forced flags where available. External SRT uses an undetermined language.
- Burn-in uses FFmpeg's subtitles filter after grading at the output size, independent of toolbar position. Styling and font selection can differ from playback. ASS/SSA, embedded fonts, bitmap subtitles and Advanced chapter retention are unsupported.

## Verification and publication

See [Wave 06](WAVE-06.md) for updated grading costs, cancellation checks and Linux limitations. A destination must support exclusive publication. A toolchain reporting a negative origin can make a packet copy ineligible even if another version accepts the same file.

The worker reopens local inputs and checks the selected stream kinds and video origin. It excludes cover art and timed thumbnails. Only the submitted paths, versions, exact range, tracks, encoding settings and edits participate. Later viewing or editing cannot redirect the job.

The encoder writes to an exclusively created, seekable sibling. After successful exit and sync, Koma probes the container, selected stream layout and video properties and decodes the first video frame. [Fixture checks](TESTING.md#wave-05-video-export) cover whole-file decoding separately. Koma rechecks every input version and cancellation before publishing to a new name. An existing or racing destination prevents publication. Cleanup checks stage ownership. A successful rename wins over late cancellation.

Use trusted local directories. The path checks cannot rule out every mapped drive or junction. Identity, size and modification time cannot detect every in-place rewrite or changes between final checks and rename. File sync alone cannot guarantee survival of directory changes after power loss. See the [Wave 05 record](WAVE-05.md) for tested combinations and platform gaps.

## Installed CLI discovery

Windows system-profile release builds require the packaged FFmpeg and FFprobe pair in the adjacent `tools` directory. They ignore PATH and `KOMA_TOOLS_DIR`. The playback DLLs remain independent.

Other builds accept a trusted absolute `KOMA_TOOLS_DIR` override. A bad override stops lookup. Otherwise Koma checks the adjacent tools directory and then absolute PATH directories, excluding the current directory. Video requires FFmpeg and FFprobe together. Compressed audio lookup can request FFmpeg alone. No shell, download, global PATH update or startup probe is needed. FFprobe 6 can omit AAC priming information and report a negative origin on the VFR fixture. Retain the origin and H.264 IDR checks. Linux tests the real no-replace operation on a disposable sibling before starting video encoding.

Pending automatic installation waits for normal close approval. Update and Restart also waits for the active export to finish or for the user to cancel it.

## Windows system profile exceptions

The earlier OpenH264 and Kvazaar rows describe the development reference. The system build uses h264_mf with software requested and hevc_mf with hardware requested, NV12 and target bitrate. Availability requires a successful encode and decode probe. Driver-specific NVENC, software AV1 and VP9 remain separate choices. The bundled tools use the same decoder adapters as playback. Missing HEVC can prevent input analysis and output verification. AAC encoding is limited to tested modes. Existing HDR and IDR restrictions remain.
