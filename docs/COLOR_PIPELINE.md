# Color pipeline verification

[Design](DESIGN.md#video-input-contract) specifies the accepted layouts, depth triples, range and matrix defaults and the SDR target. [Testing](TESTING.md) separates the C reference mapper, FFmpeg CLI output and the Rust application. The comparison below assumes neutral adjustments, no ICC, no hooks, no subtitles, square pixels, BT.709 primaries, sRGB transfer and limited BT.709 YUV.

| Stage | What can be compared |
| --- | --- |
| FFmpeg CLI | Decode the four vertical stripes from the [fixture](../scripts/color_fixture.py). The centers must stay within two 10-bit codes of their input. Compare all 48 downloaded frames in P010 to test decode equivalence. |
| C EGL probe | Supply synthetic frames to the native mapper. R16 UNORM stores planar 10-bit samples in the low bits. P010 uses the high bits and an RG16 UV texture. A mismatch in storage depth, effective depth, shift or bytes per UV pair can turn neutral pixels green. |
| Koma video | Trace actual input format, backend, transferred format and side data. The Rust pass obtains the component map from pl_upload_plane, checks texture depth, then passes the source metadata and chroma offsets to libplacebo. KOMA_DUMP samples the draw target after successful rendering and before the Slint overlay. |
| Koma UI | KOMA_DUMP_UI samples AfterRendering. A compositor, display profile or physical display can still change observed output after this point. |
| F12 | The [snapshot worker](../src/media/snapshot.rs) takes a reference to the current decoded frame. It converts at full decoded resolution before cropping, applies orientation, flips and supported CPU adjustments, and writes an 8-bit PNG. Compare mode uses default edits. Output dimensions follow the crop and quarter turns. Pixel aspect and viewport fit do not rescale the PNG. |

F12 excludes the UI, subtitles, ICC, GPU hooks, display scaling and GPU tone mapping. An HDR source can therefore give a misleading SDR PNG. The swscale path approximates BT.2020 CL with the BT.2020 coefficient table and cannot establish HDR parity. The app forwards frame mastering data and light levels when available. Stream-only metadata, spatial chroma siting, ICC and non-neutral HDR need separate reference tests. No arbitrary gain or channel compensation is part of the gate.

Recheck the backend and output format for each launch. Hardware startup can fall back to software, and recovery can switch paths after transfer failures. Count only actual D3D11VA → P010 transfers toward the hardware Main 10 check. Run the four-center comparison on both the underlay and the [published F12 PNG](DESIGN.md#image-revisions-and-file-publication). The three client samples in the startup benchmark only detect when content appears. See [Wave 01.2 evidence](WAVE-01.2.md).

For the generated neutral clip run `python scripts/check_main10.py CAPTURE.png` and `python scripts/check_main10.py --snapshot F12.png`. Both check the four centers against RGB (0,0,0), (255,255,255), (128,128,128) and (205,45,0) with a maximum per-channel error of three. The second command also requires 256 × 192. Black bars are excluded using Auto aspect. The checker uses FFmpeg only to unpack the PNG. A constant stripe cannot detect chroma misregistration, time drift, or every wrong row order.
