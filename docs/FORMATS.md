# Windows file types

The three extension slices in src/router.rs drive the open dialog, folder discovery and the generated extensions.txt in Windows packages. The installer and the [file type manager](DISTRIBUTION.md#file-types-and-defaults) consume the same inventory. Every extension below is eligible for registration. A container can hold streams the current installation cannot play.

| Extensions | Format and decoder | Coverage and limits |
|---|---|---|
| jpg jpeg jpe jfif | JPEG via zune-image | EXIF orientation 6 and JFIF APP0 samples opened via signature fallback in 0.1.3. |
| png bmp webp qoi | Still rasters via zune-image | RGBA16 PNG and 8-bit BMP, WebP and QOI samples. Animated WebP uses the animation path. |
| gif apng | GIF and animated PNG via image | Playback with frame composition. Editing and exports target a still frame. |
| pbm pnm tga ico | Netpbm, Truevision and Windows icons via image | Single raster. ICO selects by depth then area. |
| tif tiff avif heic heif | Windows Imaging Component | Classic TIFF page selection (Windows only), or primary HEIF/AVIF still. AVIF and HEIF require compatible installed codecs. |
| pgm ppm pam pfm | Portable graymap, pixmap, arbitrary map and float map | Binary P5/P6, RGBA8 PAM and floating RGB PFM samples. |
| jxl hdr ff farbfeld | JPEG XL via jxl-oxide, Radiance HDR, Farbfeld | Floating JPEG XL and HDR, 16-bit RGBA Farbfeld. No animated or multipage guarantee. |
| flac mp3 ogg oga wav wave | FLAC, Layer III, Ogg audio and WAVE | Symphonia first for supported streams. PCM, FLAC and Vorbis depend on the stream. |
| mka weba | Matroska and WebM audio | Audio-only streams such as FLAC in Matroska or Opus in WebM. |
| opus | Ogg Opus | Controlled decoder fallback. |
| m4a m4b alac aac | MP4 audio, ALAC or AAC | ALAC in MP4 via Symphonia. AAC requires the Windows transform. No raw ALAC guarantee. |
| aif aiff aifc caf | AIFF and Core Audio Format | PCM AIFF, little-endian PCM or QuickTime IMA ADPCM in AIFF-C, and PCM or ALAC in CAF via controlled FFmpeg. |
| ac3 eac3 mp2 wma | AC-3, E-AC-3, MPEG Layer II, ASF audio | Controlled FFmpeg decoded 48 kHz stereo samples including unprotected WMA v2. A streaming offline reader handles waveform, normalization and export for supported sources. |
| mp4 m4v mov 3gp | MPEG-4, QuickTime and 3GPP | Controlled demuxer. AVC/AAC MP4 and MPEG-4 Part 2/AAC 3GP samples. |
| mkv webm avi | Matroska, WebM and AVI | Controlled demuxers. Support depends on selected streams. |
| ts m2ts mts m2t mpg mpeg vob | MPEG transport and program streams, DVD video objects | MPEG-2 samples. Program stream seeks can warn on partial audio packets. A VOB sample without final PTS lost its final displayed frame in 0.1.3. |
| asf | Unprotected ASF video | MSMPEG4v3 with MP3 or MPEG-4 Part 2 with PCM. |
| flv wmv ogv | Flash Video, ASF video, Ogg video | FLV1/MP3, WMV2/WMA2 and Theora/Vorbis samples. Some FLV seeks can fail. |

These sample observations and routes use the unchanged [system codec configuration](WINDOWS_CODECS.md). AVC, HEVC and AAC depend on installed Windows components. The app does not install codecs. There is no new video decoder. The still path limits the encoded file and the RGBA frame separately to 1 GiB. See [color and orientation](COLOR_PIPELINE.md).

OpenEXR, APE, WavPack, True Audio, Musepack and MXF remain outside registration. WavPack and True Audio fixtures failed on the audio route. The public native configuration lacks the APE and Musepack decoders. The MXF fixture did not decode correctly.

## Selection and decoding limits

The Windows inventory contains 66 registration choices. The display groups JPEG aliases together, with JPEG XL in a separate family. A leading dot searches suffixes by prefix. Text without a dot matches extensions and family names. Group selection and Select All affect matching items, while the summary includes the whole inventory. Saving makes Koma available in Windows. The effective handler can be a different app or unknown. Windows controls the default.

On explicit open, a probe of up to 512 bytes can recognize some extensionless or mislabeled files. Folder discovery uses the suffix alone. Shared containers can require a suffix to select the music path, for example Matroska audio. M3U and M3U8 are local playlist documents and are excluded from the registration table. Explicit ZIP/CBZ archive viewing is likewise excluded from the default association table; no general ZIP handler is registered.

Animated GIF, PNG and WebP have separate 64 MiB input, 8192 pixel side and 32 MiB RGBA canvas limits. The recent frame cache holds two to eight frames according to canvas size. A zero delay gets a 10 ms hold. Still editing pauses animation. Full animation re-encoding is unavailable.

The five Windows Imaging Component suffixes use the installed TIFF or HEIF decoder. Multipage classic TIFF navigation is limited to 4096 top-level pages, decodes only one requested page, and rejects malformed or ambiguous directory chains. Multipage TIFF originals are read-only; copy or save a selected page as a new raster, not an overwrite. File navigation and thumbnails remain file-based. Later pages omit EXIF fields that are only available from the first directory. Native Linux does not have this WIC route. AVIF may require the Windows AV1 and HEIF extensions. HEIC can require HEVC. The HEIF route accepts a single frame and checks declared depth and alpha against decoder output. A decoder that drops requested alpha or precision can cause the file to be rejected. HDR mastering and full ICC reproduction are outside this route's guarantees.
ZIP/CBZ viewing accepts a single physical local classic ZIP with static JPEG/PNG pages (natural member order), store/deflate only. Limits: 512 MiB archive, 16 MiB central directory, 4,096 entries, 64 MiB one eligible member, 1 GiB aggregate eligible declared bytes, ratio at most 200x plus 1 MiB. Selected raster header limits are 16,384 pixels per side and 128 MiB RGBA. No extraction, nested archives, encrypted entries, ZIP64/multidisk, links, unsafe names, APNG or general archive editing. Archive source and opened-file identities are checked; a selected page may be copied or saved as a new raster, never overwritten, renamed, trashed or batch-edited through document controls. CBR and true sensor RAW are not supported by this route. Native codec registration or an embedded preview does not demonstrate RAW decoding.

Fallback music export requires a single unambiguous mono or stereo stream. Multichannel playback and waveform support do not guarantee export. Fallback edits may decode sequentially to the selected interval. The playback worker continues to use its own device-rate conversion.
