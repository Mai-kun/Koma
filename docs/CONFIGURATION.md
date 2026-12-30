# Koma configuration

Open Settings with **C** by default or use the context menu. General covers startup and Windows Default Apps. Appearance controls interface scale and the window frame. Images controls background, filmstrip and slideshow. History manages recents and resume. Updates shows policy and progress. About links to the project and license notices. Audio includes named EQ presets and, during music playback, device selection. Video includes rendering choices and current-file track controls. Keys edits local shortcuts. Changes take effect as shown below. Koma schedules a save after 750 ms without another change. Save requests an earlier write. Closing Settings leaves changes in effect.

## Files and recovery

| Platform | Preferences | Restorable state |
| --- | --- | --- |
| Windows | `%APPDATA%\Koma\preferences.json` | `%LOCALAPPDATA%\Koma\state.json` |
| Linux | `$XDG_CONFIG_HOME/koma/preferences.json`, default `$HOME/.config/koma/preferences.json` | `$XDG_STATE_HOME/koma/state.json`, default `$HOME/.local/state/koma/state.json` |
| Isolated profile | `$KOMA_HOME/preferences.json` | `$KOMA_HOME/state.json` |

An absolute `KOMA_HOME` overrides both locations. A relative override disables storage for that run. Use a fresh absolute directory for tests. The documents are local plaintext. Paths, device IDs and preset names can identify a user. Keep real profiles out of logs, fixtures and review archives.

Preferences and state use UTF-8 JSON objects, at most 256 KiB **each**. The following migration rules apply to these two files. [Saved playlists and color presets](#saved-playlists-and-color-presets) have separate limits.

- A missing file starts with defaults. A missing field receives its default. Version 1 is the first persistent schema. Omitted version or integer 0 uses the same keys, upgraded to 1 in memory. Migration alone does not force a write. Unknown fields are ignored and may disappear on rewrite. Back up files before using different builds.
- Malformed JSON, an incompatible type, numeric overflow, a future version or an unreadable document gives defaults and disables writing that document. Preserve a copy, correct or move the file while Koma is closed, then restart. Reset cannot replace a protected file. For a valid document the application can save normalized values.
- A changed document is staged and synced beside its destination. A short lock on a sibling `.lock` file coordinates Koma writers. The file can remain after the lock is released. An existing destination must still match its loaded file version. Creation requires a free name. On conflict, close other instances and reopen the saved profile before reapplying changes. There is no automatic merge.
- The two publications are independent. If one fails, the other may succeed. Check the save notice before relying on changes, especially after clearing history. A crash can lose pending edits to preferences or the last playback position. Uncommitted staging files are ignored. No cross-file transaction or power-loss durability guarantee is implied.

Reset all requires confirmation and clears preferences, named EQ presets, shortcut overrides and recent items. Normal close can then remember the current window again. Reset leaves media, edit histories, authored playlists and color presets alone. Windows registrations are per installation and survive a profile reset. Apply them separately under General. The helper records selected extensions in KomaSelection and retained registrations in KomaExtensions. Older installations start with their recorded extension list.

The Audio opening policy takes effect on the next new music or video session, including playlist navigation. Manual adjustments leave the configured opening value intact. Seeking, looping, resuming and changing output devices do not open a new session. Mute remains independent. Returning to the remember policy keeps the current playback level.

## Saved playlists and color presets

These version 1 JSON documents load when needed. Each uses its own file version, staging and conflict checks. A failed save keeps the earlier saved copy. Reopen after changes from another Koma process. Their contents can include private names and local paths.

| Document | Location and limits | Behavior |
|---|---|---|
| `playlists.json` | Beside `state.json`, up to 2 MiB. Up to 128 lists, 4,096 tracks total and 80 characters per list name. | Lists and individual occurrences have persistent IDs. Duplicate paths are allowed. Editing saves automatically. Play takes a snapshot of available local audio files. Missing tracks remain in the saved list. |
| `media-lists.json` | Beside `state.json`, up to 2 MiB. Up to 128 lists, 4,096 entries total and 80 characters per list name. | Separate version 1 mixed local images, audio and video collections (including qualified archive documents). Duplicate occurrences have stable IDs; missing entries remain visible but cannot open. Opening takes an available-entry snapshot; editing the active queue does not change the stored list. |
| `color-presets.json` | Beside `preferences.json`, up to 256 KiB. Up to 96 entries and 48 characters per name. | Stable IDs survive rename and update. Apply, paste and reset use the target editor's undo history. Copy keeps only color parameters in the current window. |

Names must be nonempty and unique within each document, ignoring case. Deleting a list or preset leaves the media unchanged. Each preset contains the twelve color adjustments, including sharpening. Geometry, timing, file and track selections stay with the open media. A target with narrower ranges rejects incompatible values. JSON interchange accepts a single version 1 preset up to 8 KiB. Export requires a new `.json` file.

Open or import one local UTF-8 M3U/M3U8 file up to 2 MiB. Entries resolve relative to the playlist directory. Review the counts and save before playing. Import skips web URLs, UNC paths and non-audio entries. HLS playlists are rejected. The Windows playback check excludes mapped network drives and reparse points. Use only trusted local folders. Export publishes a new UTF-8 file containing absolute paths and duplicates. Folder addition scans one directory without recursion. Clearing history does not remove authored lists.

The Media collections tab uses the corresponding mixed local-media import policy and an independent file. The audio-only tab keeps its original policy and storage. Neither scope writes simply from loading it; choose an available row to open the exact occurrence and clear a search before opening the whole collection. A missing entry can be removed or refreshed without touching any local source.

Appearance includes toolbar groups for Image, Video and Audio. All optional groups default to visible, including when a legacy preferences document lacks the `toolbar` object. The group switches affect appearance only, and the per-mode reset restores that mode without changing the others. Essential commands remain reachable; hidden optional tools have context-menu alternatives. Toolbar preferences use the existing save and stale-writer protection.

## Preferences matrix

Every key in this table lives in `preferences.json`. Changes through the UI apply immediately unless a later boundary is specified. Manual file edits require closing Koma and reopening it. Booleans accept only JSON `true` or `false`. A supported integer index outside its listed choices falls back to its default. Finite levels and rates are clamped. NaN and infinity are invalid JSON.

The final column names test modules or scripts that cover the setting or its underlying behavior. **UI check** indicates a manual verification target. See the wave report for actual executions and platform results.

| Stable key | Type and default | Valid values and application boundary | Coverage |
| --- | --- | --- | --- |
| `version` | integer 1 | Schema rules above | storage |
| `overlay` | bool true | Frameless outside fullscreen only, overlay titlebar or fixed header | UI check |
| `ui_scale` | integer 0 | Indices 0–3 select 100%, 110%, 125% or 150% on top of monitor scaling for Settings and the empty state. Applies immediately. Media, subtitles and editing coordinates stay unchanged | scale_defaults_and_roundtrips_without_resetting_update_policy |
| `frameless` | bool false | All modes, request borderless window through Winit. Window manager can override | UI check |
| `remember_window` | bool true | All modes, capture on accepted close, restore on next launch. Disabling clears geometry | window_state, check_preferences.py |
| `history` | bool false | Admit successful opens from all modes. Disabling in Settings clears the list and disables resume | history, check_preferences.py |
| `resume` | bool false | Requires history. Enables bookmarks for eligible audio and video. Switching it off in Settings clears positions | history, check_preferences.py |
| `offer_resume` | bool false | With resume enabled, true asks before continuing, false resumes automatically. Earlier automatic profiles keep their behavior | resume_modes_preserve_legacy_automatic_and_respect_private_profiles |
| `shortcuts` | string map `{}` | Local overrides, up to 128 entries. Mode and conflict rules below | shortcuts, check_preferences.py |
| `background` | integer 0 | Image view, 0 blur, 1 dark, 2 checker, 3 custom. Empty view and album art keep blur | image_pass |
| `bg_color` | string `#12121a` | Six hex digits with optional leading #, normalized to #RRGGBB form. Edit with image background picker | preferences |
| `slideshow` | integer 1 | Image interval indices 0–3 select 2, 3, 5 or 10 seconds. Changing a running show restarts its interval | UI check |
| `filmstrip` | bool false | Image thumbnail strip visibility | UI check |
| `volume` | number 1 | 0–1, shared output level, also applied on lazy open | player, check_preferences.py |
| `fixed_opening_volume` | bool false | Use the configured level for new audio and video sessions. Older profiles retain their last volume by default | player, preferences |
| `opening_volume` | number 0.5 | Finite level clamped to 0–1, displayed as 0–100%. Independent of manual playback volume | preferences, audio::output |
| `output` | string or null, null | Opaque nonblank CPAL ID up to 1,024 bytes without controls. Null selects system default. First audio output open, or asynchronous switch in music mode | player |
| `repeat` | integer 0 | Playback queue, 0 off, 1 track, 2 all. Selected in music mode | router |
| `shuffle` | bool false | Queue traversal, chosen in music mode. Actual permutation stays in memory | router |
| `speed` | number 1 | 0.25–4×, shared music and video rate. Buffered audio retains its production speed | preferences, check_preferences.py |
| `eq_enabled` | bool true | Playback EQ bypass when false | equalizer |
| `bands` | ten numbers, all 0 | −12 to +12 dB each in ascending frequency order | preferences, equalizer |
| `preamp` | number 0 | Playback preamp −12 to +12 dB | preferences, equalizer |
| `presets` | named object map `{}` | Up to 32 curves, each with `bands` and `preamp` as above, missing values flat | equalizer, check_preferences.py |
| `quality` | integer 1 | Next video render, libplacebo 0 Fast, 1 Default, 2 High | preferences, UI check |
| `deband` | bool true | Video, allow the chosen preset's debanding on next render | UI check |
| `dither` | bool true | Video, allow the chosen preset's dithering on next render | UI check |
| `hwaccel` | bool true | Request hardware at next video open. Inspect the active decoder to confirm actual use | check_preferences.py, UI check |
| `sub_mode` | integer 0 | Video subtitle mode 0 Full ASS, 1 Simplified ASS, 2 plain text, 3 off | preferences, UI check |
| `shaders` | string list `[]` | Ordered video hooks, up to 16 files, each 1 byte to 1 MiB | resources, preferences |
| `icc` | string or null, null | Video display profile, 1 byte to 16 MiB. Null removes it | resources, preferences |

The device ID is a preference. Koma tries the default once if an explicit device cannot open. The requested ID and actual endpoint may differ. No device scan is needed to parse this value. An existing output may remain active until it is switched or reopened.

EQ band centers in Hz are 31, 62, 125, 250, 500, 1000, 2000, 4000, 8000 and 16000. Set the curve in the music EQ, then save it on the Audio tab. Names are case-sensitive, trimmed, 1–64 characters and free of control characters. Saving the same name replaces that curve. Applying one keeps bypass, speed and volume unchanged. Deleting a saved curve leaves current levels intact. Music export includes EQ and speed only with explicit opt-in.

Resource paths must be absolute UTF-8 file paths up to 4,096 bytes without control characters. Koma reads selected files on a worker when video opens or the selection changes. Missing, empty or oversized resources are skipped with a warning. A readable file can still fail native parsing. Check logs, clear the selection and reselect to reload. Use trusted shader files. The [color contract](COLOR_PIPELINE.md) explains how video hooks and monitor ICC affect the display PNG. Ordinary images and both raster snapshots bypass these video resources.

## Keyboard controls

Select an action on Keys, click Assign, then press the chord. Escape cancels. Remove stores an empty string. Restore removes the override and restores all default aliases if free. Reset shortcuts clears all overrides. Conflicts are rejected for overlapping scopes, so image navigation and playback seeking can both use Left and Right.

The authoritative ID, scope, default and repeat list is `src/shortcuts.rs::ACTIONS`. IDs are stable strings such as `open-file`, `volume-down` and `snapshot-source`. Each override holds one chord. Unknown action IDs are inert. Invalid or conflicting known assignments read from disk fall back to defaults. Use optional modifiers in order `Ctrl+Shift+Alt+` and then A–Z, 0–9, comma, period, brackets, minus, equals, Space, Left, Right, Up, Down, PageUp, PageDown, Home, End, Insert, Delete or F1–F12. Meta maps to Ctrl. Logical key text depends on the platform and layout. The resolver handles Russian aliases and selected control codes. Escape, crop confirmation and press/release Compare remain tool gestures. Modal controls and focused text fields take priority. No global keyboard hook runs.

The video-only `video-export` action defaults to Ctrl+E and ignores repeats. It uses the same assignment, reset and focus rules as other shortcuts. The trim interval, external inputs, destination, encoder choices and job progress stay in memory. Tool discovery adds no preference keys. See [video export](VIDEO_EXPORT.md).

`show-queue` defaults to Ctrl+L while viewing media. The video action `snapshot-display` starts unassigned and is available from the context menu. F12 and Shift+F12 keep their raster capture defaults.

## State matrix

All rows below live in `state.json` and use the same schema and migration rules. File paths and clocks describe past opens. Launching with no file does not reopen anything.

| Stable key | Type and default | Validation, use and limitations | Coverage |
| --- | --- | --- | --- |
| `version` | integer 1 | Same storage header as preferences | storage |
| `window` | object or null, null | Last normal client geometry and maximization. Skip minimized and fullscreen capture | window_state |
| `window.width`, `window.height` | unsigned 32-bit integers, 0 | Logical pixels, zero skips size restore. Scale and constrain to available monitor, aiming for at least 360 × 280 when space permits | window_state, check_preferences.py |
| `window.position` | pair of signed 32-bit integers or null, null | Physical outer origin. Discard disconnected monitor positions. The compositor controls Wayland placement | window_state |
| `window.maximized` | bool false | Request maximization separately. Fullscreen always starts off | UI check |
| `recent` | list `[]` | Up to 24 distinct entries, newest first. Remove or clear on History. No startup existence scan | history |
| `recent[].path` | string, empty discarded | Absolute local path, same syntax limits as resource paths. Opening goes through normal file and unsaved-edit checks | history, check_preferences.py |
| `recent[].source` | file version or null, null | `len` in bytes, `modified` as SystemTime, `identity` as two unsigned 64-bit platform identifiers. No eligible stamp means no resume | history, check_preferences.py |
| `recent[].duration_us` | unsigned 64-bit integer 0 | Exact media duration in microseconds, at least 10 seconds to resume | history |
| `recent[].position_us` | unsigned 64-bit integer 0 | Media clock at a playback checkpoint, transition or clean close. At least 2 seconds elapsed and more than 3 seconds remaining, otherwise cleared | history, check_preferences.py |

Resume also requires a matching path, source version and duration. Koma does not follow renames or hash entire media files. An in-place change preserving all identity fields can evade detection. A missing file follows ordinary open-error handling. Remove its entry manually. Resume uses the normal seek path. Switching tracks within a video must keep the active clock. Progress is not saved per frame.

With **Offer to resume**, Continue seeks to the displayed time, Start from beginning clears the position, and Cancel or Escape leaves the new file paused with the old bookmark intact. Playing or seeking takes over the position. With history and resume enabled, Koma samples active playback about every 30 seconds. After an interruption, manually reopening the same file may recover the last saved position. Unsaved media edits cannot be recovered this way.

## Local diagnostics

In Settings → About, generate a report while the problem is visible. Refresh it after switching media or devices. The preview includes Koma and OS versions where available, architecture, graphics information, media characteristics, live decoder and playback statistics, CPAL output role, sample rate and underruns. Image and video fields depend on the active session. Koma reads the package revision from a matching `BUILD-INFO.json` and shows a dash if unavailable.

The report includes up to eight startup phase names and times. It excludes raw logs, media paths, file tags, device names, history and profile data. Review the preview before selecting **Копировать отчёт**. This writes to the system clipboard, which may have its own history or sharing settings. Koma does not send the report anywhere.

## Runtime boundaries

Built-in defaults precede stored values. Explicit diagnostic overrides then affect the running instance. Examples include `KOMA_DECODER_SW`, `KOMA_HUD=fixed`, `KOMA_SUB_MODE`, `KOMA_VIDEO_SPEED`, `KOMA_WIN` and `KOMA_SHADERS`. The latter uses semicolons on Windows and colons on Linux. A diagnostic window size suppresses both geometry capture and restoration. These overrides do not become saved choices merely by launching. Manual UI changes can update preferences.

| Lifetime | Examples excluded from both files |
| --- | --- |
| Per file | Edit history, dirty checkpoints, crop, rotation, correction sliders, zoom, selected streams, audio A/B points, video trim range, delays, export job options |
| Running instance | Mute, pitch preservation toggle, active device and decoder handles, visualization and panel state except filmstrip, diagnostics, current queue order and removals |
| Derived cache | Directory scans, thumbnails, waveform, decoded pixels, frame queues, textures, shader bytes and native ICC objects |
| Temporary collections | Folder scans, multi-file selections, queue sorting, search filters and the in-window color copy |

## Synthetic preferences example

```json
{
  "version": 1,
  "history": true,
  "resume": true,
  "volume": 0.6,
  "speed": 1.25,
  "shortcuts": { "volume-down": "F6", "delete-file": "" },
  "presets": { "Quiet": { "preamp": -4.5 } }
}
```

For isolated tests see [Testing](TESTING.md). The [architecture guide](ARCHITECTURE.md) maps each file to its runtime owner.

## Windows installation and updates

Renaming the executable or extracting a new copy leaves the profile locations above unchanged. Update preferences use the existing version 1 validation and stale-writer protection. update_policy values 0 through 3 mean manual, notify, download for approval and install on ordinary exit. Existing documents with missing or unsupported policy values default to manual. update_preview and update_weekly default to false. last_update is a Unix time in seconds, initially zero. Installation approval tickets do not persist. Stages use LocalAppData/Koma/Updates or an isolated absolute KOMA_HOME/Updates. See [UPDATES.md](UPDATES.md).

With no preferences document and an adjacent installation receipt, Windows initializes policy 3, daily checks and the primary numeric feed. Numeric builds preserve the legacy update_preview flag for rollback but ignore it for discovery, download and installation. A new portable profile, an unreadable document or a reset uses the conservative manual policy. No other document is migrated. The first saved opt-out survives even when it matches the portable default. Changing policy withdraws pending automatic installation. Shutdown suppresses replacement after a failed profile save or when the saved preferences identity has changed in another instance.
