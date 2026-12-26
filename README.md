# Koma

Koma is a Rust desktop media player with a Slint interface. It displays images, plays audio and video, and includes image adjustments, audio tools, subtitles and PNG video snapshots. The executable is named `media-player`. Video export is planned.

**Development status** — [Wave 02](docs/WAVE-02.md) covers the video player. The [roadmap](docs/ROADMAP.md) retains open performance and release checks. Use disposable copies for editing, saving, renaming or deleting. Keep backups. Codec availability depends on the native build.

## Run

Follow [BUILDING.md](BUILDING.md) for native prerequisites and [the verification guide](docs/TESTING.md) for locked build commands. A GL context with hardware acceleration is required by the app. Launch without arguments or pass one local file.

```sh
./target/release/media-player "clip.mp4"
```

For the Windows MSVC DLL build, enter the [local prefix](BUILDING.md) in the launch shell. Use `target\release\media-player.exe` or the corresponding target-triple subdirectory. File dialogs, clipboard and drag and drop depend on the platform.

## Controls

| Action | Keys |
| --- | --- |
| Open, information, settings, fullscreen | O, I, C, F or F11 |
| Play or pause, mute, volume | Space, M, Up / Down |
| Previous or next image, seek in playback | Left / Right |
| Seek by 5 or 30 seconds | Left / Right, Shift+Left / Shift+Right |
| Step to the previous or next distinct video timestamp | Comma / period |
| Set or clear loop start and end | [ / ] |
| Cycle video audio track, subtitle track, subtitle display mode | A, U, S |
| Chapter list, previous or next chapter | G, Ctrl+PageUp / Ctrl+PageDown |
| Toggle video statistics | D |
| Hold to compare with the original | Backslash |
| Adjusted video PNG, source raster PNG | F12, Shift+F12 |
| Image rotation, flip, crop | R or Shift+R, H / V, X |
| Undo or redo image edits | Ctrl+Z / Ctrl+Y |

These bindings come from `ui/main.slint`. Focus and active tools affect shortcut handling. Drag the timeline to preview a time, then release to seek. Frame stepping pauses playback. A/B repeat starts when both markers form a range of at least 100 ms. Use the repeat control for the current file or the playlist.

Open Settings to select tracks, turn audio or subtitles off, or change synchronization by up to two seconds. Positive values delay the selected stream in media time. Matching sidecars such as `clip.ass`, `clip.eng.srt` and `clip.pt-BR.ssa` belong beside `clip.mkv`. Bitmap subtitles are unsupported.

Use the video toolbar to change speed (0.25×–4×), adjust color, rotate, reflect, zoom or crop. Apply commits a crop to the current view. Escape cancels the draft. These changes leave the video file untouched. F12 includes the crop, orientation and supported color edits. Shift+F12 keeps the original decoded dimensions. Both PNGs omit subtitles and controls. See [capture details](docs/COLOR_PIPELINE.md).

See [architecture](docs/ARCHITECTURE.md) for ownership, [design](docs/DESIGN.md) for the video color contract and [testing](docs/TESTING.md) for measurements and reproduction.
