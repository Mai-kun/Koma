# Video export readiness

Historical Wave 04 proposal. At that point Koma saved individual frames as PNG. See [video export](VIDEO_EXPORT.md) for the implemented contract and [Wave 05](WAVE-05.md) for verification. The sections below preserve the original design discussion.

## What to freeze at submission

| Existing source | Transfer to one immutable job | Keep with playback |
|---|---|---|
| `src/main.rs` · `VideoPrefs`, `SubSelection`, `TrackChange` | Local source path, source version, committed stream selections and separately verified external inputs. Wait for a pending track change to settle. | Requested changes, list rows, open handles and UI selection indices. |
| `src/media/video_dec.rs` · `VideoSession`, `VideoInfo`, `StreamLists`, `StreamInfo` | Confirm the absolute container index of each selected stream against the actual input. Distinguish disabled audio, resolved automatic selection, embedded subtitle and external file. | Decoder queues, hardware handles, seek serials, playback clock and stream preference defaults. |
| `src/video_tools.rs` · `VideoEditHistory::current`, `VideoEdits` | Clone the accepted edits. Include source crop, quarter turns, display-axis reflections, agreed aspect policy and supported corrections. | History, draft crop, held Compare state, zoom and pan. |
| `src/render/image_edit.rs` · `ColorAdjustment` | Copy values in their native units. The twelve fields cover brightness, contrast, saturation, gamma, exposure, shadows, highlights, temperature, tint, sharpening, vignette and sepia (`filter`). | Slider positions, cached uniforms, display ICC, user hooks and GL objects. |
| New choices needed | Explicit half-open media interval, stream policies, output raster and color target, optional rate and offsets, destination, job ID. | A/B markers, temporary sync corrections, device selection, mute and volume. |

`VideoEdits` already owns its values and can be cloned without Slint. A persistent edit schema would add a compatibility obligation before there is an export consumer. Prefer a single owned request when that consumer exists. Delivery of progress and completion should carry a job ID. Changing playback or opening a new file must neither retarget the worker nor mark unrelated edits saved.

## Probe and decide per stream

`VideoInfo::source_version` carries a `FileVersion` when the demux worker can read and reverify the source during open. Use that original identity to detect a file replaced between playback and submission. A missing stamp should require a fresh, verified open before export.

`VideoInfo` supplies container and codec descriptions, raster size, estimated FPS, optional duration and bitrate, SAR, rotation, pixel format, depth, color tags, HDR indicators, chapters and resolved audio/subtitle selections. `StreamInfo` adds language, disposition and audio characteristics. The UI projection loses information needed by a muxer. Reopen the verified source on a worker and read stream time bases, codec parameters and extradata, packet flags, display matrix and side data. Confirm the selected video index from the probe. Playback hardware availability says nothing about encoder availability.

- **Packet copy.** Check codec and container compatibility, bitstream framing, required side data and supported timestamp ranges for each retained track. Permit only transformations expressible without changing that track's samples. Unchanged audio may be copyable alongside re-encoded video. Burning subtitles, baking geometry or grading requires rendering video. Avoid silently dropping unsupported tracks.
- **Cut boundaries.** Follow the signed video start-time origin in `demux_thread` in `src/media/video_dec.rs`. Convert the requested media interval to each stream's time base using rational arithmetic. Keep decode order, PTS/DTS offsets, preroll and inter-stream alignment. Check random access and dependencies at both ends, including open GOPs and B-frames. Offer the actual safe interval for packet copy or decode from a preceding access point for an accurate cut. Check audio packet boundaries, priming and padding. Estimated FPS cannot establish VFR frame identity.
- **Rate and sync.** Default to source timing. If requested, apply signed media offsets before rate conversion, positive meaning later. Divide elapsed source time by the requested rate for the output timeline. Trim or pad at the declared interval and retime cues and chapter boundaries consistently. Require an explicit audio time-stretch or pitch policy. Playback's dropping scheduler and consumed-sample clock have no role in offline frame delivery.

## Rendering differences to verify

1. `VideoEdits::apply_crop` maps the oriented draft into normalized source edges. Use `frame_crop` at decoded width and height once. Define rounding and subsampled chroma alignment, including odd edges. Apply `combined_quarters` for metadata plus user turns, then display-axis flips. Clear baked rotation metadata. Account for SAR when swapping axes. Resolve fixed aspect overrides explicitly as output SAR or scaling. Fill depends on a viewport and needs an explicit target rectangle.
2. Follow the [live color contract](COLOR_PIPELINE.md#live-video-processing). The corrected path in `src/render/video_pass.rs` uses libplacebo's SDR rendering with optional display resources, an RGBA8 intermediate, optional sharpening, then point adjustments and vignette. Validate range, matrix, primaries, transfer, chroma siting, HDR mapping and output tags independently. PQ or HLG identifies HDR input. BT.2020 alone is insufficient. Neither a generic FFmpeg filter nor the monitor's ICC establishes equivalence.
3. Offer explicit omit, compatible soft-track copy, or burn policies. Burn after grading, using output coordinates, resolved fonts, timing and crop. Handle cues spanning trim boundaries. The live ASS layer can avoid the toolbar and is capped by the viewport. Plain text is Slint content. Neither defines an export raster.
4. `VideoPass::snapshot_capture` and `src/media/snapshot.rs::render_snapshot_png` demonstrate frame lifetime and worker ownership. F12 converts before cropping, applies orientation and supported CPU corrections. Shift+F12 keeps source raster geometry. Both yield 8-bit PNG and exclude subtitles, GPU sharpening, display ICC, hooks and GPU tone mapping. Repeated PNG capture would lose timing and precision.

## Worker and publication

For in-process work, enter `src/media/ffmpeg_lazy.rs::FfmpegRuntime::get` on demand. Reuse applicable input RAII wrappers and the `IoInterrupt` pattern with independent cancellation state. The live renderer owns the shared GL context. Keep it out of export workers. Bound frames, packets and progress delivery. Drain delayed frames and finalize the muxer before reporting success.

`src/audio/export.rs::export_audio_async` demonstrates explicit options, source checks, a worker cancellation flag, optional external FFmpeg capability checks, a seekable staged handle, and child termination and reaping. Its selected-slice PCM buffer has a 256 MiB budget. Use streaming chunks for video-length jobs. Test protocol, muxer and encoder support in the distributed environment before offering a format.

Use `src/files.rs::FileVersion` for each input before processing and again before publication. This compares file identity, size and modification time. Fail closed if identity cannot be established or changes. Write through `StagedFile::write` in the destination directory. After finalization verify output, recheck inputs and cancellation, then use `publish_new` to reject a racing collision. Start with new files only. Drop uncommitted stages on failure and acknowledge a completed publication even if cancellation arrives afterward. A native call can remain blocked despite cancellation, so never require playback or UI teardown to free an export worker's live native resources.

## Proposed implementation order and owners

| Sequence | Specialist ownership | Evidence required before widening scope |
|---|---|---|
| 1 | Input identity, probe and stream mapping | Replaced input, pending track switch, disabled audio, multiple languages and missing sidecars. |
| 2 | Packet timing, muxer, cancellation and publication | Independent demux and decode of long GOP, B-frame, nonzero start, VFR and multi-track cuts. Include collision, disk failure and cancellation before commit. |
| 3 | Video geometry, color and independent reference checks | Compare odd crops, non-square SAR, rotated fixtures, SDR patches and Main 10 output against declared targets. Record excluded effects. |
| 4 | Audio processing, subtitles and chapter timing | Verify sample boundaries, retained sync, rate changes, embedded fonts, crossing cues and chapter clipping. |
| 5 | UI, platform packaging and independent safety review | Concurrent playback, stale completion, shutdown, memory bounds and unavailable encoder recovery on each supported platform. |

Decisions still needed include in-process versus external encoding, initial container and codec set, copy-cut rounding, SAR policy, HDR retention versus SDR conversion, unsupported effects, overwrite permissions and close-during-export behavior. Start implementation only after owner authorization.
