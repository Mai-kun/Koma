# Windows file types

The three extension slices in src/router.rs drive the open dialog, folder discovery and the generated extensions.txt in Windows packages. The installer and the [file type manager](DISTRIBUTION.md#file-types-and-defaults) consume the same inventory. Every extension below is eligible for registration. A container can hold streams the current installation cannot play.

| Extensions | Format and decoder | Coverage and limits |
|---|---|---|
| jpg jpeg jpe jfif | JPEG via zune-image | New jpe and jfif routes reuse JPEG decoding. EXIF orientation 6 and JFIF APP0 samples opened via signature fallback in 0.1.3. |
| png bmp webp qoi | Still rasters via zune-image | RGBA16 PNG and 8-bit BMP, WebP and QOI samples. Animated WebP uses the animation path. |
| gif apng | GIF and animated PNG via image | Playback with frame composition. Editing and exports target a still frame. |
| pbm pnm tga ico | Netpbm, Truevision and Windows icons via image | Single raster. ICO selects by depth then area. |
| tif tiff avif heic heif | Windows Imaging Component | First TIFF page or primary still. AVIF and HEIF require compatible installed codecs. |
| pgm ppm pam pfm | Portable graymap, pixmap, arbitrary map and float map | Binary P5/P6, RGBA8 PAM and floating RGB PFM samples. |
| jxl hdr ff farbfeld | JPEG XL via jxl-oxide, Radiance HDR, Farbfeld | Floating JPEG XL and HDR, 16-bit RGBA Farbfeld. No animated or multipage guarantee. |
| flac mp3 ogg oga wav | FLAC, Layer III, Ogg audio and WAVE | Symphonia first for supported streams. PCM, FLAC and Vorbis depend on the stream. |
| opus | Ogg Opus | Controlled decoder fallback. |
| m4a alac aac | MP4 audio, ALAC or AAC | ALAC in MP4 via Symphonia. AAC requires the Windows transform. No raw ALAC guarantee. |
| aif aiff caf | AIFF and Core Audio Format | PCM AIFF and CAF samples via controlled FFmpeg. |
| ac3 eac3 mp2 wma | AC-3, E-AC-3, MPEG Layer II, ASF audio | New playback routes. Controlled FFmpeg decoded 48 kHz stereo samples including unprotected WMA v2. Waveforms and music export can be unavailable. |
| mp4 m4v mov 3gp | MPEG-4, QuickTime and 3GPP | Controlled demuxer. AVC/AAC MP4 and MPEG-4 Part 2/AAC 3GP samples. |
| mkv webm avi | Matroska, WebM and AVI | Controlled demuxers. Support depends on selected streams. |
| ts m2ts mpg mpeg vob | MPEG transport and program streams, DVD video objects | MPEG-2 samples. Program stream seeks can warn on partial audio packets. A VOB sample without final PTS lost its final displayed frame in 0.1.3. |
| flv wmv ogv | Flash Video, ASF video, Ogg video | FLV1/MP3, WMV2/WMA2 and Theora/Vorbis samples. Some FLV seeks can fail. |

These sample observations and routes use the unchanged [system codec configuration](WINDOWS_CODECS.md). AVC, HEVC and AAC depend on installed Windows components. The app does not install codecs. There is no new video decoder. The still path limits the encoded file and the RGBA frame separately to 1 GiB. See [color and orientation](COLOR_PIPELINE.md).

OpenEXR, APE, WavPack, Musepack, generic ASF and MXF remain outside registration. A WavPack sample failed on the audio route. The MXF fixture did not decode correctly. Opening renamed WMV bytes does not qualify generic ASF.
