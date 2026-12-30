# Koma

[Download Koma 0.1.5 for Windows x64](https://github.com/Mai-kun/Koma/releases/download/v0.1.5/Koma-0.1.5-windows-x64-setup.exe) · [Release notes, checksums and source](https://github.com/Mai-kun/Koma/releases/tag/v0.1.5) · [Installation and system requirements](docs/DISTRIBUTION.md)

Already using Koma? Keep your current installation. Check [Settings → Updates](docs/UPDATES.md) or wait for the next scheduled check. Starting with 0.1.4, **Update and Restart** becomes available after Koma verifies the download. Ordinary automatic installation on exit leaves Koma closed.

On a new installation, choose which media types Koma offers to open. Leave **Open Windows Default Apps after setup** checked to choose Koma for particular file types in Windows Settings. Setup follows your Windows theme and supports English and Russian.

Koma is under active 0.x development. Regular releases use numeric [Semantic Versioning](docs/RELEASING.md). Fresh installations download authenticated updates and install on normal exit. Existing users keep their chosen policy. Windows may warn or block installation because the installer has no Authenticode signature. Respect Windows security policy.

[Wave 06](docs/WAVE-06.md) records Windows performance, export and reliability checks. Complex SDR grades can still be slow. Controlled performance and native Linux release checks remain open.

Koma is a Rust desktop media player with a Slint interface. It displays images, plays audio and video, and includes image adjustments, audio tools, subtitles, PNG video snapshots and video trimming and conversion. The Windows application is `Koma.exe`. The Cargo binary is `media-player`.

**[Koma 0.1.5](docs/RELEASE-0.1.5.md)** adds [19 file extensions](docs/FORMATS.md), animation playback, saved playlists, color presets, a resume prompt and video timeline previews. In Settings, search by format family or extension. Upgrades keep your choices. Select new extensions individually or by family, then confirm your defaults in Windows.

**Development status** — [Wave 05](docs/WAVE-05.md) covers [video export](docs/VIDEO_EXPORT.md). [Wave 04](docs/WAVE-04.md) adds [persistent preferences, shortcuts and opt-in playback recovery](docs/CONFIGURATION.md). [Wave 03](docs/WAVE-03.md) covers images and music. [Wave 02](docs/WAVE-02.md) covers the video player. The [roadmap](docs/ROADMAP.md) retains open performance and release checks. Use disposable copies for editing, saving, renaming or deleting. Keep backups. Codec availability depends on the native build.

## Run

Follow [BUILDING.md](BUILDING.md) for native prerequisites and [the verification guide](docs/TESTING.md) for locked build commands. A GL context with hardware acceleration is required by the app. Launch without arguments or pass local files in playback order.

```sh
./target/release/media-player "clip.mp4"
./target/release/media-player "album/01.flac" "bonus/track.mp3"
```

For the Windows MSVC DLL build, enter the [local prefix](BUILDING.md) in the launch shell. Use `target\release\media-player.exe` or the corresponding target-triple subdirectory. File dialogs, clipboard and drag and drop depend on the platform.

## Settings and shortcuts

Use **C** or the gear on the empty window. General groups file types by family. Expand JPEG to choose individual suffixes or search for `.jpg`. A partial mark means only some matching extensions are selected. Apply registers your choices. Use **Windows Default Apps** to choose the effective handler. Windows controls this last step.

History and resume start disabled. With history enabled, choose whether to start at the beginning, ask each time a bookmark is available or resume automatically. Audio offers an opening volume, named EQ curves and output selection during music playback. See the [configuration reference](docs/CONFIGURATION.md) for storage, recovery and shortcut customization.

To report a playback problem, open **Settings → About → Диагностика**, then choose **Сформировать отчёт**. Review the [local report](docs/CONFIGURATION.md#local-diagnostics) before copying it. Koma does not upload it.

## Controls

| Action | Keys |
| --- | --- |
| Open, information, settings, fullscreen | O, I, C, F or F11 |
| Play or pause, mute, volume | Space, M, Up / Down |
| Previous or next image, seek in playback | Left / Right |
| Show the filmstrip or music queue | T |
| Search, sort or append to the current queue | Ctrl+L |
| Step through the mixed folder | PageUp / PageDown |
| Seek by 5 or 30 seconds | Left / Right, Shift+Left / Shift+Right |
| Step to the previous or next distinct video timestamp | Comma / period |
| Set or clear loop start and end | [ / ] |
| Cycle video audio track, subtitle track, subtitle display mode | A, U, S |
| Chapter list, previous or next chapter | G, Ctrl+PageUp / Ctrl+PageDown |
| Toggle video statistics | D |
| Trim and export video | Ctrl+E |
| Hold to compare with the original | Backslash |
| Adjusted video PNG, source raster PNG | F12, Shift+F12 |
| Image rotation, flip, crop | R or Shift+R, H / V, X |
| Undo or redo image edits | Ctrl+Z / Ctrl+Y |
| Image eyedropper, copy image | K, Ctrl+C |
| Copy or paste image corrections | Ctrl+Shift+C / Ctrl+Shift+V |
| Save image over source, Save As | Ctrl+S, Ctrl+Shift+S |
| Rename image, move image to trash | F2, Delete |

The shortcut registry in `src/shortcuts.rs` supplies these defaults. Focus and active tools affect shortcut handling. Hover over the video timeline to see a timestamp and, when available, a nearby source frame. Drag and release to seek. Frame stepping pauses playback. A/B repeat starts when both markers form a range of at least 100 ms. Use the repeat control for the current file or the playlist.

Open or drop several files to build a temporary queue across folders. **Ctrl+L** searches paths and sorts the entire queue by name, modification date, size or media type. For permanent audio lists use **Мои плейлисты** in the context menu.

### Images

Press I for dimensions, detected format, channels and available camera, GPS and profile information. Use the image tools to straighten, crop, resize and adjust color. Enter applies a crop and Escape cancels the draft. Hold backslash to check the original.

Use the animation controls for GIF, animated WebP and APNG. Pause to edit or save the current frame as a still. Full animation export is unavailable. In image and video color panels, **Пресеты** saves named corrections and lets you copy compatible colors between files without changing geometry.

**Save replaces the file and drops source metadata**, including EXIF and embedded profiles. Save As creates a separate PNG, JPEG, WebP or BMP at an unused path and leaves the original document's edits pending. Choose PNG to retain 16-bit integer samples and transparency. JPEG loses alpha. Use Save As to change formats. Batch processing can resize and apply corrections to several files. Cancelling leaves completed files in place. See [image formats and precision](docs/COLOR_PIPELINE.md#still-images).

### Music

Music transport buttons and automatic advance skip pictures and video. Press T to play a row or remove another track from the queue. Removal leaves the file on disk. Press C during music playback to choose an output device. A failed selection can switch to the system default.

Use the music toolbar for speed, pitch preservation, equalizer, spectrum, editing and tags. In the editor, drag the range handles or enter start and end times. Preview the selection, set fades and gain, then export to a new file. Closing the editor keeps the edits for this track. **Save tags changes the source file** independently of audio export.

Saved playlists keep order and duplicates. Add files or a folder, search, reorder and play a copy of the list. Open a local UTF-8 M3U or M3U8 to review and save its audio entries. Export writes an unused filename and includes absolute paths. Check the paths before sharing.

Waveform and editing use Symphonia or a compatible fallback decoder. WAV export offers 16-bit or 24-bit PCM and 32-bit float. FLAC, MP3, AAC in M4A and Ogg depend on available encoders. Windows releases include private tools. See [audio editing and export](docs/DESIGN.md#music-editing-and-export) for limits. Ordinary track changes can have a gap.

### Video

Open Settings to select tracks, turn audio or subtitles off, or change synchronization by up to two seconds. Positive values delay the selected stream in media time. Matching sidecars such as `clip.ass`, `clip.eng.srt` and `clip.pt-BR.ssa` belong beside `clip.mkv`. Bitmap subtitles are unsupported.

Use the video toolbar to change speed (0.25×–4×), adjust color, rotate, reflect, zoom or crop. Apply commits a crop to the current view. Escape cancels the draft. These changes leave the video file untouched. F12 includes the crop, orientation and supported color edits. Shift+F12 keeps the original decoded dimensions. Both PNGs omit subtitles and controls. See [capture details](docs/COLOR_PIPELINE.md).

Pause and choose **Видео без интерфейса** from the context menu for a PNG of the rendered viewport, including letterboxing and GPU corrections. Subtitles drawn by libass are included. Plain text subtitles and window controls are omitted.

Press **Ctrl+E** or use **Экспорт** to set start and end times and save a new video. Quick copies compatible tracks or cuts eligible H.264 video at exact IDR boundaries. Advanced selects frames by timestamp and can apply edits, replace audio and add subtitles. Both modes require [FFmpeg and ffprobe](BUILDING.md#video-export-tools). See [formats and limits](docs/VIDEO_EXPORT.md).

See [architecture](docs/ARCHITECTURE.md) for ownership, [design](docs/DESIGN.md) for the video color contract and [testing](docs/TESTING.md) for measurements and reproduction.

## Local candidates

See [distribution](docs/DISTRIBUTION.md) for portable use, per-user setup, Default Apps and native Linux recipes. The [release checks](docs/RELEASING.md) cover authentication, installer provenance and corresponding source. [Published Windows results](docs/TESTING.md#published-windows-014) record actual automatic upgrades.

## License

Koma-owned code and original artwork are licensed under [GNU GPL version 3 only](LICENSE), without warranty. Third-party components retain their own licenses. See [distribution obligations](docs/LICENSE_REVIEW.md). This license does not grant rights to third-party codecs or media.

## Windows codec requirements

The Windows candidate uses installed codecs for 8-bit H.264, HEVC Main and Main 10, and AAC. HEVC may be unavailable. Windows N may require Media Feature Pack. The installer includes private export tools. See [formats and limitations](docs/WINDOWS_CODECS.md), [Default Apps](docs/DISTRIBUTION.md) and [automatic updates](docs/UPDATES.md). A source build or an internal package is insufficient evidence of a published installer.
