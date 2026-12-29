# Color pipeline verification

## Still images

The [router](../src/router.rs) supplies the [format inventory and decoder requirements](FORMATS.md). The [decoder](../src/render/image_pass.rs) checks the bytes. Static encoded input and a single packed RGBA frame each have a 1 GiB limit. Decoder allocations, auxiliary buffers and concurrent jobs are additional.

The supplemental still path handles TGA origin and alpha, PBM polarity, integer Netpbm samples and ICO representations. ICO ranks depth first and area second. Windows Imaging Component supplies the first TIFF page and compatible AVIF or HEIF stills. Koma applies primary TIFF orientation before previews, preserves native Gray16 samples by expanding them directly and delegates HEIF transforms to the decoder. Declared alpha or depth that the installed decoder cannot deliver can cause rejection.

GIF, animated WebP and APNG use composed RGBA8 frames. APNG above eight bits per channel is rejected. Test frame timing, transparency, blend and disposal with partial updates. Playback skips proxy reduction. Editing freezes a frame. Save As exports that frame only and batch conversion rejects animated sources. See [animation limits](FORMATS.md#selection-and-decoding-limits).

The decoder expands samples to straight RGBA at 8-bit, 16-bit or float32 precision. It applies the primary EXIF orientation in JPEG, PNG and WebP before computing thumbnails and dimensions. JPEG XL relies on its decoder's codestream orientation. The information panel can report an embedded ICC name when the decoder exposes the profile and a description can be parsed. The image pass assumes BT.709 primaries, sRGB for integer images and linear transfer for float. It does not apply the embedded ICC profile. A float raster marked HDR does not establish HDR display output.

| Path | How to interpret the result |
| --- | --- |
| Preview | The renderer maps the applied crop into tile coordinates, accounting for proxy scale. Alpha-bearing images and adjustments use a transparent intermediate. The GPU can sharpen the premultiplied layer before straightening, applying point corrections and compositing over the chosen background. Upload can fall back to RGBA8 while the CPU revision retains native samples. |
| Histogram | The editor applies sharpening and point adjustments to a whole-image RGBA8 thumbnail up to 256 pixels per side. The distribution is approximate and can include regions outside a live crop. |
| Eyedropper and magnifier | Window coordinates map back to the full CPU raster. Sampling includes sharpening and corrections and returns RGBA8. A proxy alone cannot supply a reading. Scaling, crop boundaries, vignette coordinates, interpolation and background blending can change the displayed pixel. |
| Export and image copy | A worker reads full-resolution pixels including baked edits, applies any remaining crop, sharpens at source scale, straightens within those dimensions and applies point adjustments. Fit, pan, view zoom and the window background are excluded. Copy uses the PNG encoder. |

Both sharpening implementations weight the 3×3 neighborhood by alpha and retain center coverage. The point pass applies exposure, contrast and brightness, saturation, shadows, highlights, temperature, tint, gamma, sepia and vignette. Both paths sharpen before straightening. The GPU operates at display scale and can differ from the source-resolution export. Compare opaque patches at 1:1 first. Check alpha separately over contrasting backgrounds and by decoding saved samples.

| Image output | Precision and transparency |
| --- | --- |
| PNG | RGBA16 for 16-bit integer revisions, otherwise RGBA8. Check low bytes and alpha on round trip. |
| WebP | Lossless RGBA8. The JPEG quality setting has no effect. |
| BMP | 32-bit top-down BGRA with explicit alpha mask. Reader support for alpha varies. |
| JPEG | Lossy 8-bit color, no alpha. Direct Save uses quality 92. |

The [image writer](../src/render/image_edit.rs) builds a fresh raster without copying EXIF, GPS or embedded profiles. Float export clamps to [0, 1] and rounds to 8 bits even for PNG. Other formats reduce 16-bit integer samples to their high byte. The encoder does not preserve HDR range. Follow the [publication safeguards](DESIGN.md#image-revisions-and-file-publication) for direct saves and batch copies.

## Video reference paths

[Design](DESIGN.md#video-input-contract) specifies the accepted layouts, depth triples, range and matrix defaults and the SDR target. [Testing](TESTING.md) separates the C reference mapper, FFmpeg CLI output and the Rust application. The comparison below assumes neutral adjustments, no ICC, no hooks, no subtitles, square pixels, BT.709 primaries, sRGB transfer and limited BT.709 YUV.

| Stage | What can be compared |
| --- | --- |
| FFmpeg CLI | Decode the four vertical stripes from the [fixture](../scripts/color_fixture.py). The centers must stay within two 10-bit codes of their input. Compare all 48 downloaded frames in P010 to test decode equivalence. |
| C EGL probe | Supply synthetic frames to the native mapper. R16 UNORM stores planar 10-bit samples in the low bits. P010 uses the high bits and an RG16 UV texture. A mismatch in storage depth, effective depth, shift or bytes per UV pair can turn neutral pixels green. |
| Koma video | Trace actual input format, backend, transferred format and side data. The Rust pass obtains the component map from pl_upload_plane, checks texture depth, then passes the source metadata and chroma offsets to libplacebo. KOMA_DUMP samples the draw target after successful rendering and before the Slint overlay. |
| Koma UI | KOMA_DUMP_UI samples AfterRendering. A compositor, display profile or physical display can still change observed output after this point. |
| F12 | The [snapshot worker](../src/media/snapshot.rs) takes a reference to the current decoded frame. It converts at full decoded resolution before cropping, applies orientation, flips and supported CPU adjustments, and writes an 8-bit PNG. Compare mode uses default edits. Output dimensions follow the crop and quarter turns. Pixel aspect and viewport fit do not rescale the PNG. |
| Shift+F12 | Source raster PNG. The same conversion keeps the decoded dimensions and orientation, bypasses crop and adjustments and adds `_source` to the filename. This still converts high-bit-depth samples to 8-bit output. |
| Видео без интерфейса | Display PNG with `_display` suffix. Reads the next successfully drawn video viewport before Slint composition. Includes letterboxing, effective crop, rotation, reflection, aspect, zoom, pan, SDR mapping, active ICC, hooks, sharpening, point corrections and libass overlays as drawn. Compare reflects the current bypass state. |

The F12 and Shift+F12 raster actions exclude the UI, subtitles, ICC, GPU hooks, sharpening, display scaling and GPU tone mapping. An HDR source can therefore give a misleading SDR PNG. The swscale path approximates BT.2020 CL with the BT.2020 coefficient table and cannot establish HDR parity. The app forwards frame mastering data and light levels when available. Stream-only metadata, spatial chroma siting, ICC and non-neutral HDR need separate reference tests.

The display PNG uses the physical viewport dimensions, with a total limit of 8192 × 4320 pixels. A worker reverses GL row order and writes opaque eight-bit pixels. The PNG carries the rendered RGB values without embedding the monitor profile or HDR metadata. Plain text subtitles, controls, window chrome and desktop contents are excluded. OS compositing and physical panel calibration happen outside this capture. Pause before comparing the saved pixels with the matching KOMA_DUMP underlay.

## Live video processing

The [source contract](DESIGN.md#video-input-contract) governs sample interpretation and fallbacks. PQ and HLG transfer tags indicate HDR input. BT.2020 primaries alone do not. The target remains SDR. With neutral color, libplacebo renders the oriented region, including ASS overlays, directly to the shared target. Hold Compare to bypass user geometry and adjustments while retaining source rotation.

With corrections, libplacebo renders the cropped and oriented video into an RGBA8 intermediate using the selected quality, hooks, SDR mapping and optional display ICC. The GPU applies optional sharpening followed by a single point adjustment pass. Its cached uniforms control exposure, contrast and brightness, saturation, shadows, highlights, temperature, tint, gamma, sepia and the final distance-based vignette. This math operates on the rendered values. The vignette follows the video destination rectangle. F12 evaluates its vignette in the oriented output raster. The renderer composites ASS overlays separately over the corrected result before copying to the shared framebuffer. Plain text and application controls are Slint content drawn afterward. Verify independently with both subtitle display paths.

ASS layout uses the visible intersection of the video destination and the viewport, capped at 4,095 pixels per axis. Visible transport controls reduce the available height. The captions remain upright across rotation, reflections, crop and zoom. This display-relative placement can differ from a subtitle author's intended source alignment. Plain text uses the UI layout. Switching subtitle mode while paused refreshes the current caption without advancing the clock.

## Application checks

Recheck the backend and output format for each launch. Hardware startup can fall back to software, and recovery can switch paths after transfer failures. Count only actual D3D11VA → P010 transfers toward the hardware Main 10 check. Run the four-center comparison on both the underlay and the [published F12 PNG](DESIGN.md#image-revisions-and-file-publication). The three client samples in the startup benchmark only detect when content appears. The H.264 playback fixtures use 8-bit 4:2:0. Repeat the Main 10 capture separately and compare the maximum error with the [Wave 01.2 baseline](WAVE-01.2.md) of one RGB code for the underlay and three for F12. Record both errors in the [current wave](WAVE-03.md), even when the checker succeeds. Preserve [Wave 02](WAVE-02.md) results. Under WSLg distinguish VA-API P010 from automatic fallback to software YUV420P10LE. Confirm the application exits cleanly after each capture. A PNG alone cannot verify driver teardown.

For the generated neutral clip run `python scripts/check_main10.py CAPTURE.png` and `python scripts/check_main10.py --snapshot F12.png`. Both check the four centers against RGB (0,0,0), (255,255,255), (128,128,128) and (205,45,0) with a maximum per-channel error of three. The second command also requires 256 × 192. Black bars are excluded using Auto aspect. The checker uses FFmpeg only to unpack the PNG. A constant stripe cannot detect chroma misregistration, time drift, or every wrong row order.

## Saved renderer choices

Quality, debanding, dithering and subtitle mode seed the live settings before a video opens. External display ICC and user shader paths are [bounded preferences](CONFIGURATION.md). The reader drops superseded results on selection changes. The GL owner still parses and destroys resources. Use a fresh isolated profile for neutral comparisons. Saved image background choices leave decoded and exported pixels unchanged.

## Video file export

Wave 06 specializes FFmpeg expressions for the active corrections. A plane only needs its own corrected channel when sepia is off. Active luminance masks still use source RGB. Seven pre-encode grids matched the reference on the tested builds. The existing gamma-one negative-channel edge remains. For saturated red at saturation 2.8 and sepia 0.64, export and the still shader clamp before mixing while the CPU reference and video shader can retain signed channels. Do not extrapolate ordinary fixture parity to this range.

[Quick](VIDEO_EXPORT.md#quick-packet-copy) compares the probed video codec, raster, pixel format, matrix, primaries, transfer, range, chroma location, display matrix, mastering, content light and Dolby Vision configuration records across the remux. Stream-level checks cannot establish per-frame metadata retention or physical HDR behavior.

Advanced accepts limited-range 8-bit YUV 4:2:0 with left chroma or YUV 4:4:4, BT.709 primaries, BT.709 or sRGB transfer and a BT.709 or SMPTE 170M matrix. Missing values default to limited range, left chroma, BT.709 primaries and transfer. An absent matrix uses BT.709 at source width ≥1280 or height >576, otherwise SMPTE 170M. PQ and HLG identify HDR. BT.2020 primaries alone can also describe wide-gamut SDR. Both groups, full range, higher bit depths and unsupported stream side data are rejected for transcoding.

After geometry, active adjustments use encoded source-transfer RGB. For sharpening above 0.001 through 2, the worker computes a 3×3 uniform mean per plane with replicated borders. It adds strength times the center-minus-mean difference to the center, then clamps and rounds to eight bits before point corrections. The kernel operates on the output raster. The live shader operates at viewport scale.

Point corrections follow `ColorAdjustment::transform_rgb` with exposure, contrast, brightness, saturation, shadows, highlights, temperature, tint, gamma, sepia and output-relative vignette. Independent channel operations use `lutrgb`. Cross-channel or spatial effects use a combined `geq` expression with a final clamp. No display ICC, user hooks, tone mapping or UI layers are applied. The final conversion produces limited-range left-sited 8-bit YUV 4:2:0. Optional subtitle burn follows grading. Frame properties and encoder options carry the chosen tags, checked again after muxing.

Test the formulas on matching opaque RGB inputs before encoding with a two-code per-channel tolerance. Check decoded lossy output independently. Chroma resampling, display transfer, scaling and compression can all change pixels. A playback screenshot cannot establish export parity.

## Windows system transfer

The system adapters expose NV12 for 8-bit 4:2:0 and P010 for HEVC Main 10. Copy the visible aperture using coded stride and plane offsets. Preserve the six-bit P010 shift and the original source color description. Validate decoded planes independently with scripts/check_system_video.py, then check the application underlay and F12 capture. A PQ signal routed to SDR does not establish HDR presentation.
