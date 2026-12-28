# Video trim and export

Use [Ctrl+E](CONFIGURATION.md#keyboard-controls), **Экспорт** on the video toolbar or **Обрезка и экспорт** in the context menu. Koma needs a local video with a known duration, a verified source identity and a [compatible FFmpeg CLI](../BUILDING.md#video-export-tools). Wait for track changes to finish. Apply or discard a crop in the player first.

## Choose a range and destination

1. Set **От** and **До** in seconds with up to six decimal places, using a point or comma. **Здесь** samples the current playback position for that marker. The ruler shows the selection. The end is exclusive.
2. **Применить** remembers the range when you close and reopen the panel for this session. **Сброс** selects the entire file. Submitting uses the displayed range. These markers leave A/B playback loops and source media untouched.
3. Choose Quick (**Быстрый**) or Advanced (**Расширенный**), the container and tracks. Scroll for further settings in a small window. Koma uses the active video stream and initially selects the resolved audio track. Subtitles and chapters start off. Choose at most one audio and one subtitle track. Track numbers identify streams in the input container.
4. Choose a **new filename** with **Обзор** or use the suggested sibling ending in `-export` with the selected extension. Submit with **Скопировать** or **Экспортировать**. Some checks require reopening the input on the worker. An eligible form can still fail those checks.
5. Hide the panel to continue viewing or switch media. Click the status badge to return. Use **Отменить экспорт** to stop. A native file chooser must be dismissed separately. After success, **Показать в папке** reveals the published file. When closing Koma during a job, continue in the open application or cancel and exit.

## Quick packet copy

Quick remuxes selected streams from the MOV/MP4 or Matroska/WebM families. It preserves encoded samples without decoding them for processing. The container, packet framing and timestamp representation can change. Accepted crop, rotation, reflection, aspect and color edits require Advanced. View zoom and pan have no export effect. There is no automatic conversion after an incompatible selection.

| Output | Video | Optional audio | Optional soft subtitles |
| --- | --- | --- | --- |
| MP4 | H.264, HEVC, AV1 | AAC | MOV text |
| MKV | H.264, HEVC, AV1, VP9, FFV1 | AAC, Opus, Vorbis, FLAC, MP3 | SubRip |
| WebM | VP9, AV1 | Opus, Vorbis | None |

These are compatibility checks. The local muxer and final metadata checks can restrict them further. A display matrix requires MP4 output. Whole-file copies can retain chapters in MKV when both the container and video start at zero. Global metadata, attachments and additional tracks are excluded. Koma requests the selected streams' default and forced flags. Containers can impose defaults.

**Partial copies are video only.** Choose H.264 in the MP4 family with `avc1`, four-byte NAL lengths, no B-frames and a zero start for both video and container. Disable audio, subtitles and chapters. The worker checks exact presentation and decode timestamps, packet flags and IDR slices at both boundaries. The exact stream end also qualifies as the out point. A keyframe flag alone can describe a recovery point with earlier dependencies. Unproven cuts fail without rounding to another frame. Output must start at zero and the declared duration must be within 1 ms of the selected interval. For other boundaries, select Advanced.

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

Advanced produces limited-range 8-bit SDR YUV 4:2:0. [Color policy](COLOR_PIPELINE.md#video-file-export) describes eligible inputs and supported corrections. Reset sharpening before export. Saturation, shadows, highlights, sepia and vignette can be especially slow because FFmpeg evaluates expressions for each pixel. PQ, HLG, wide-gamut and high-bit-depth material can only use compatible Quick copies. There is no HDR transcode, tone mapping or export-frame preview. Compare against decoded output separately from playback, PNG snapshots and monitor appearance.

### Sound, subtitles and chapters

Separate SRT cues with blank lines. Koma rejects malformed timing blocks and merged cues to avoid silently publishing partial subtitles.

- Choose no audio, one embedded track or a local replacement containing exactly one audio stream. Replacement time zero aligns with video time zero, even when trimming. Advanced accepts mono or stereo, resamples to 48 kHz and encodes AAC for MP4/MKV or Opus for WebM at 64–256 kb/s. It trims excess audio and pads short audio with silence to the selected output sample count. Codec priming and padding can affect decoded length.
- Choose 0.5×, 1×, 1.5× or 2×. Speed changes pitch. Separate audio and subtitle shifts accept ±60,000 ms in source time. Positive values delay a track before speed conversion. Koma excludes playback speed, delays, device, mute, volume, EQ and pitch preferences.
- Select an embedded SubRip track or an external UTF-8 SRT timed from video zero. Cues crossing a boundary are clipped, retimed and rounded to milliseconds. Empty selections fail. Soft output uses MOV text in MP4, SubRip in MKV and WebVTT in WebM. Koma requests three-letter language tags and default/forced flags where available. External SRT uses an undetermined language.
- Burn-in uses FFmpeg's subtitles filter after grading at the output size, independent of toolbar position. Styling and font selection can differ from playback. ASS/SSA, embedded fonts, bitmap subtitles and Advanced chapter retention are unsupported.

## Verification and publication

See [Wave 06](WAVE-06.md) for updated grading costs, cancellation checks and Linux limitations. A destination must support exclusive publication. A toolchain reporting a negative origin can make a packet copy ineligible even if another version accepts the same file.

The worker reopens local inputs and checks the selected stream kinds and video origin. It excludes cover art and timed thumbnails. Only the submitted paths, versions, tracks and edits participate. Later viewing or editing cannot redirect the job.

The encoder writes to an exclusively created, seekable sibling. After successful exit and sync, Koma probes the container, selected stream layout and video properties and decodes the first video frame. [Fixture checks](TESTING.md#wave-05-video-export) cover whole-file decoding separately. Koma rechecks every input version and cancellation before publishing to a new name. An existing or racing destination prevents publication. Cleanup checks stage ownership. A successful rename wins over late cancellation.

Use trusted local directories. The path checks cannot rule out every mapped drive or junction. Identity, size and modification time cannot detect every in-place rewrite or changes between final checks and rename. File sync alone cannot guarantee survival of directory changes after power loss. See the [Wave 05 record](WAVE-05.md) for tested combinations and platform gaps.

## Installed CLI discovery

KOMA_TOOLS_DIR selects a trusted absolute directory explicitly. A bad override stops lookup. Otherwise check the tools directory next to the executable and then absolute PATH directories, excluding the current directory. Video requires FFmpeg and FFprobe together. Compressed audio needs FFmpeg only. No shell, download, global PATH update or startup probe is needed. A directory name cannot establish trust. The playback DLLs remain independent. These internal candidates exclude the CLI. FFprobe 6 can omit AAC priming information and report a negative origin on the VFR fixture. Retain the origin and H.264 IDR checks. Linux tests the real no-replace operation on a disposable sibling before starting video encoding.

Advanced export reminds users that HDR transcoding and sharpening are unsupported. Quick Export retains the verified H.264 IDR restrictions. Complex grading may remain slower than real time. Windows candidates bundle playback libraries only. A compatible CLI pair is needed separately. Pending automatic installation waits for normal close approval and does not issue an export cancellation.

## Windows system profile exceptions

The earlier OpenH264 and Kvazaar rows describe the development reference. The system build uses h264_mf with software requested and hevc_mf with hardware requested, NV12 and target bitrate. Availability requires a successful encode and decode probe. Driver-specific NVENC, software AV1 and VP9 remain separate choices. The bundled tools use the same decoder adapters as playback. Missing HEVC can prevent input analysis and output verification. For release builds only the installed adjacent tools pair is used. AAC encoding is limited to tested modes. No unapproved fallback or raw frame pipe is used. Existing HDR, sharpening and IDR restrictions remain.
