# Koma

Koma is a Rust desktop media player with a Slint interface. It displays images, plays audio and video, and includes image adjustments, audio tools, subtitles and PNG video snapshots. The executable is named `media-player`. Video export is planned.

**Development status** — [Wave 01](docs/ROADMAP.md) lists open playback and file-safety risks. Use disposable copies for editing, saving, renaming or deleting. Keep backups. Codec availability depends on the native build.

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
| Video subtitles, frame step, snapshot | S, comma / period, F12 |
| Image rotation, flip, crop | R or Shift+R, H / V, X |
| Undo or redo image edits | Ctrl+Z / Ctrl+Y |

These bindings come from `ui/main.slint`. Focus and active tools affect shortcut handling. Frame stepping on variable-rate media and visual agreement between display and snapshots are open verification items.

See [architecture](docs/ARCHITECTURE.md) for ownership, [design](docs/DESIGN.md) for the video color contract and [testing](docs/TESTING.md) for measurements and reproduction.
