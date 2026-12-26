# Wave 03 · Image and audio completion

Development starts on dev at 6bc0d935940a0a1c1907864cde9d63ec9e1e217d. Wave 02 passed its tested functional scope. The owner authorized Wave 03 with unchanged performance debt.

## Image inventory at entry

| Assignment and state | Existing implementation and entry | Existing evidence and required work |
|---|---|---|
| 01 Partial | image_pass decode, media/exif, router, Open and I | zune JPEG, PNG, WebP, BMP, JXL, HDR and auxiliary formats. Exercise grayscale, alpha, high precision, orientation, ICC reporting, oversized and truncated inputs. TGA routing exceeds decoder support. |
| 02 Partial | gallery PrefetchCache, main ImageMailbox, router Playlist, arrows, filmstrip and slideshow | LRU, invalidation and natural sort tests. Check source changes, late promotion, failed opens and bounded thumbnail generation. |
| 03 Partial | image_edit Orientation, ImageEditor transform, crop, resize, straighten, fit, zoom, pan, fullscreen | Algebra, inverse, resize and transparent edge tests. Check aspect and user rotation against oriented proxies, tiles and export. |
| 04 Partial | gfx, image_edit, ImageEditor color, histogram and eyedropper | Neutral, individual correction, sample and histogram tests. Compare combined GPU and CPU results, sharpen, alpha and revision. |
| 05 Partial | ImageEditor snapshots, Compare, reset, undo, redo, copy/paste, LeaveImage | Existing checkpoint and file safeguards. Exercise proxy, Compare and navigation around edits and cancelled saves. |
| 06 Partial | image_edit export, Save and Save As | PNG, JPEG, BMP, WebP round trips and quality tests. Verify real encoders, precision, dimensions, transparency and metadata policy. |
| 07 Partial | batch run, files StagedFile, clipboard, context menu | Cancellation, collision and source identity tests. Check per-file failures, rename, copy, trash and stale inputs on temporary copies. |
| 08 Insufficiently verified | main.slint, hud, image_tools, filmstrip, info, inspector GPS and camera | Verify narrow layout, modals, shortcuts, popovers, selection and actual desktop rendering. |

## Audio inventory at entry

| Assignment and state | Existing implementation and entry | Existing evidence and required work |
|---|---|---|
| 09 Broken edges | audio_dec open_decoder, Player, Space and timeline | Real format and loop tests. Zero initial channel count, resampling tail, decode failure and seek need coverage on WAV, FLAC, MP3, AAC, Vorbis, Opus. |
| 10 Partial | dsp process_packet, EQ, preamp, volume, speed and pitch | Sine, WSOLA and biquad tests. Exercise transitions, extremes, invalid samples and limiter. |
| 11 Missing selection | output AudioOutput, Player ensure_output | Default CPAL only. Add asynchronous selection, preserve pause and position, verify failed choices and fallback. |
| 12 Partial | router Playlist, audio sidebar, repeat, shuffle, A/B | Traversal and remove tests. Check mixed folders, identity on mutation, shuffle history and queue actions. Assess local M3U and gapless separately. |
| 13 Partial | visualizer update, waveform request_waveform, tracklist cache, cover and spectrum | FFT and peak tests. Bound long tracks and stale work, check paused rendering and lightbox. |
| 14 Partial | AudioEditHistory, trim markers, fades, gain, normalize, preview, export | Compare PCM and preview, bound history, preserve dirty work across failure and mode changes. |
| 15 Partial | tags AudioMetadataTags, export get_available_export_formats, tag and export dialogs | Verify safe metadata writes, actual WAV depths and compressed encoder availability, cancellation, clipping and output validity. |
| 16 Insufficiently verified | audio_tools, audio_playlist, HUD and context menu | Exercise keyboard, focus, narrow windows, dialogs and engine projections. |

Session and source generations own async results. Image edits use shared immutable buffers and revision checkpoints. Music edits use source time before playback speed. File workers stage before publication. UI commands read engine state. The lead integrates main.rs, shared Slint, Git and verification. Specialists own distinct modules.
