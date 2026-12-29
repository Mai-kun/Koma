# Runtime architecture

## Startup and routing

After `prof::init` and tracing setup, `run` loads and validates the bounded preferences document, resolves shortcut conflicts and seeds the runtime video settings. The hardware request and `KOMA_DECODER_SW` must be known before scheduling the early opener. After component construction and the Windows hardware decision, `Profile::new` loads restorable state, and `input::install` connects the action table. The `preferences loaded` and `state loaded` events report separate elapsed microseconds. The latter can overlap media opening. Neither load probes the recent files, enumerates audio devices or parses video resources.

`src/main.rs` overlaps Slint setup with CLI image decode or software video open. Windows hardware video starts after Slint component construction. CLI session readiness or fallback precedes native window creation in the event loop. Concurrent D3D11 and component setup stalled before the window appeared, even after decoder fallback. Other targets can overlap CLI hardware open with component construction.

`src/router.rs` supplies the [format inventory](FORMATS.md) for dialog filters, discovery and the generated Windows registration list. An explicit open can read up to 512 header bytes. A signature can correct a misleading suffix. The first CLI path is classified before window creation. Interactive single-file requests use one lazy worker, a replaceable pending path and generation checks. Additional queue members and unselected siblings use extensions alone. M3U and M3U8 route to the playlist parser. First redraw gates thumbnail and neighbor work.

| Owner | Inputs and outputs | Lifetime and pressure |
| --- | --- | --- |
| UI / render thread | Winit events, Slint properties, worker completions, current GL context | One event loop. Timers request work as needed. RenderingSetup installs resources, BeforeRendering draws under the UI, AfterRendering records startup, RenderingTeardown releases resources. |
| Image workers | Route → static decoder or animated first frame → mailbox → ImagePass | Ordinary stills keep the zune path. Additional raster decoders use image-rs or Windows Imaging Component. ImagePass retains native CPU pixels across tile uploads and RGBA8 fallback. Export uses a [revision snapshot](DESIGN.md#image-revisions-and-file-publication). |
| Audio worker | Symphonia, then lazy FFmpeg fallback → float PCM → DSP → rtrb | CPAL consumes stereo pairs tagged with their production speed, supplies silence on starvation and publishes clock state through atomics. Only the callback can acknowledge a requested ring drain, including while paused. |
| Video session | Lazy FFmpeg → demux → bounded packet queues → video decode and optional audio decode | Software frames or transferred hardware frames enter a bounded channel. A VideoFrame owns its AVFrame and may hold a transfer pool slot. Seek serials distinguish generations. |
| VideoPass | Timed frames, playback clock, edits and subtitle events → cached textures → libplacebo | Local lookahead is driven by audio position or wall time without audio. The current frame supports pause and snapshot references. A subtitle engine produces an atlas or plain text. A worker converts a referenced frame for PNG. |

## Windows startup boundaries

With Slint 1.18.1, `MainWindow::new` includes a temporary WGL context probe for shader support. The component-ready mark precedes the Windows CLI hardware open. On event-loop activation, Winit creates the hidden application window. Glutin prefers WGL with EGL fallback. Its WGL path uses a separate temporary window for extension discovery before creating the application context and surface. FemtoVG attaches that context before Koma receives `RenderingSetup`.

Slint can draw while the window is still hidden. FemtoVG flushes UI commands, calls `AfterRendering` and then swaps buffers. Slint shows the window and requests a redraw because Windows can discard the hidden drawing. The first media mark requires a successful underlay and may precede the first `RedrawRequested` event. Neither marker establishes GPU completion, compositor presentation or physical display time. See the [Wave 01.4 measurements](WAVE-01.4.md).

## Ownership boundaries

The HUD caches the displayed position only while visible during playback. On manual pause the UI also snapshots the clock once. Left and Right sample the live player position on demand, then call the same absolute seek handler as the timeline. This keeps relative jumps accurate after auto-hide without adding a timer or updating hidden controls on each frame.

The Windows release imports multimedia DLLs at process load. Lazy `FfmpegRuntime::get` controls entry into FFmpeg. The [startup timeline](PERFORMANCE.md) begins at Rust `main`, after native loading. The per-thread marks can overlap. A video frame ready at time zero stays on a stopped playback clock through its first successful draw and UI composition. See [timing and cancellation](DESIGN.md#timing-and-cancellation).

On CLI video startup, one CPU worker prepares libplacebo's default dither table on its dummy backend. Only bounded serialized cache bytes cross the channel. The GL owner checks once without waiting during setup and keeps an attached cache through GPU destruction. Cache misses use the selected rendering preset normally. No GL objects cross threads.

`src/render/context.rs` bridges the Slint GL loader to libplacebo. Video and image passes own textures. A plane descriptor borrows its texture for rendering. Teardown must destroy pass resources while GL is current, before the renderer, GL wrapper and log. `src/media/ffmpeg_lazy.rs` owns one-time initialization and native handle wrappers. Hardware negotiation and frame transfers live in `hwaccel.rs`. A configured device is distinct from a frame actually transferred. The decoder publishes the latter in hw_flag. Pooled software storage follows the hardware allocation dimensions and exposes the visible frame dimensions. A retained F12 reference prevents writes to its storage on reuse. Image and video texture disposal after a UI change is deferred to a current-context callback. See [capture boundaries](COLOR_PIPELINE.md) and [the verification record](WAVE-01.1.md).

`src/settings.rs` holds the video runtime view. Linux file dialogs load GTK on demand. Other targets use rfd. The local winit patch receives Wayland file offers. Clipboard and trash paths still have Linux-specific assumptions.

The video worker registry keeps up to eight current and retiring handles. VA-API workers hold an independent device reference until native thread exit, including thread-local cleanup. File switching hands retiring workers to a successfully created successor. On event-loop exit the player cancels its video session. A bounded shutdown join handles an unused CLI opener, nested decoder registration and the device-open worker. No registry lock is held during join. A blocked native driver can outlast this deadline.

The VA device opener also owns an independent reference. The worker returns it through its join handle, including on cancellation or codec setup failure. A successor takes that handle only after a successful spawn. It joins and releases the old reference inside the new open budget. At most one completed opener lease can remain until another hardware attempt or shutdown. It is never reused as a decoder cache.

If terminal shutdown times out on Linux, normal loader teardown can conflict with a running native thread. After cancellation and the bounded join, the process reports failure to stderr and terminates with status 1 via `_exit`. This exceptional path skips user-space exit handlers. It does not repair the driver or guarantee completion of other pending work. Normal close and file switching retain their existing lifetimes.

## Window, commands and durable state

The original window combined keyboard matching, mode routing and literal shortcut hints. It had a second unreachable Ctrl+S path, and the chapter keys could precede modal guards. A single action table now describes the bindings. The original Slint callbacks remain the common destination for button, menu and keyboard operations. A separate command queue would duplicate the event loop and complicate immediate cancellation and focus handling.

```text
Focused widget or modal → local input or cancellation
Application key → Shortcuts.resolve → shortcuts::ACTIONS → scoped action ID
                                                          ↓
Pointer, toolbar or menu ───────────────────────────→ Slint callback
                                                          ↓
                                           existing operation owner
                                            ↙                    ↘
                           accepted user choice              media result
                                    ↓                              ↓
                          Profile → Store<T>               UI projection
```

`ui/main.slint` owns focus, modal order, transient panels and press/release gestures. `src/shortcuts.rs` matches logical keys and exact modifiers against mode and repeat policy. `src/input.rs` binds capture, assignment and conflict reporting. `ui/shortcuts.slint` requests current labels using a revision advanced on edits. A key resolution returns one ID or no action. Pure UI toggles stay in Slint. Engine operations use the existing callback, including the live-clock seek path. `src/inspector.rs` builds display rows and the clipboard text from a session snapshot on demand.

| Responsibility | Owner and boundary |
| --- | --- |
| User choice | `src/preferences.rs::Preferences` defines defaults and limits. `src/profile.rs::Profile` belongs to the window through `Rc`. Slint `Options` exposes values and input callbacks. Explicit changes update the profile. Runtime overrides and fallback results remain separate. |
| Application recovery | `src/history.rs::State` holds the optional geometry and bounded recents. `src/window_state.rs` captures accepted close requests before Winit hides the window. Restore uses monitor bounds and scale at the first RedrawRequested event, when the native window exists. |
| Playback and edits | `Player`, `VideoSession`, `ImageEditor` and the edit histories keep their own clocks, generations, revisions and resources. `VideoPrefs` belongs to a particular open video. `src/image_preferences.rs` applies viewing choices separately from image edits. `src/equalizer.rs` projects accepted gains to controls and saved curves. |
| Renderer configuration | `Preferences::apply_video` seeds the existing atomics. `src/resources.rs` reads selected files on a worker with one pending replacement. A generation check on the event loop rejects obsolete results after Clear. The GL owner consumes dirty CPU data and creates or destroys native objects while current. |
| Publication | `src/storage.rs::Store<T>` owns a document's path, source version and last committed value. A one-shot timer coalesces preferences and state changes. Their writer receives owned snapshots. A weak window handle returns errors to the event loop. No serializer or lock enters the CPAL callback. |
| User collections | `src/playlists.rs` and `src/presets.rs` load independent versioned documents on demand. File operations run on workers. A playlist publishes an ordered copy to the playback queue. Applying a color preset uses the selected editor's history and validated parameter ranges. |

The documents have different privacy and recovery requirements. A corrupt file disables its own writes. Each store uses `files::StagedFile` with a short sibling lock for competing instances. See [configuration](CONFIGURATION.md) for limits, migration and the concurrent-writer policy.

### Navigation, restoration and shutdown

`open_resolved` checks `can_leave` before replacing a session. Queue replacement also passes the gate before adopting a new cursor. The recent-file action uses the ordinary open path. Requesting an open cannot by itself add a recent item. The application admits a decoded image after generation checks, the first accepted music start or a successfully attached video. Preview thumbnails and album covers do not count. A source change advances selection or playback generations. Background results must still match their owner before changing visible state.

An eligible bookmark can request the existing seek callback after the source version and duration match. Offer mode holds playback until a decision. Cancel preserves the saved position while the file remains paused. Music checks the opening generation to keep a later user seek authoritative. Replacement output or stream adoption has its own live position transfer. The restore hook belongs to the initial open only. Opt-in checkpoints use the existing playback tick and writer. Switching files and clean exit sample `Player::position_us` before the old clock is reset. History contains no working copies of edits.

On event-loop return the application checkpoints playback, stops the player and calls `Profile::finish` to join the writer and flush pending changes. `main` then runs `video_dec::finish_workers`. Filesystem delays during this final flush are separate from the bounded native-worker shutdown budget. Preserve the Linux timeout evidence even when a later run succeeds.

## Image selection and caches

`src/collection.rs` groups multi-file drops and gives the user a searchable view of the current mixed queue. A lazy worker builds a permutation and a filtered row map. Only date and size sorting request metadata. A changed generation or changed file list prevents adoption. Reordering maps the cursor and shuffle permutation by occurrence, including duplicate paths. Explicit selections and appends are limited to 20,000 items.

Playlist scans and full cover loads each use a lazy worker with one replaceable pending job. An in-flight read can delay the next request. Completion still requires a matching generation. Neighbor selection checks the current path against the cursor and falls back to searching by identity. It copies at most five paths including the current image. This bounds copies even when finding the neighbors requires scanning a large mixed folder.

The folder scanner orders names naturally and breaks ties by path. The foreground image worker takes the latest pending request from a single slot in `ImageMailbox`. The UI checks the selection generation on completion. During a switch it clears the file target. A filmstrip thumbnail can fill the window but cannot become an editable revision. A failed decode can restore one retained clean snapshot and rescan its folder. This recovery does not preserve edits the user discarded.

| Work | Bound and ownership |
| --- | --- |
| Filmstrip | A single worker handles a window of ±40 folder positions. Job and result queues hold 96 and 64 items. At 192 cached thumbnails the UI keeps nearby paths before inserting another. |
| Neighbor decode | After first draw, `gallery::PrefetchCache` considers two images in each direction. Up to four decodes can run. Clearing the cache advances its generation while running jobs keep their slots until completion. The LRU holds up to five entries and budgets 160 MiB for pixels. |
| Proxy replacement | An integer raster above 2,560 pixels on the long side can yield an 8-bit proxy after full decode. Float images skip this reduction. A proxy keeps the original dimensions. A separate worker can restore full resolution after the selection settles. The [revision checks](DESIGN.md#image-revisions-and-file-publication) also apply to edits that need full pixels. |
| Batch | A queue of 16 source paths feeds up to four workers. Cumulative counters allow progress notifications to be dropped when full. The coordinator joins the workers before reporting the result. The UI retains the first error and the log identifies individual failures. |
| Animation | `src/animation.rs` starts with the accepted full-size frame. A worker rechecks file identity, composes frames and sends through a one-frame channel. A single-shot timer honors each delay. Pausing stops scheduling. Dropping the receiver unblocks a pending send. Only the current image generation can present frames. |

These are separate budgets. A proxy still costs a full decode, and the active image, undo history, renderer, previews and concurrent jobs can all retain memory. Path-based caches can show an earlier version after external edits. The application does not continuously watch the folder.

## Music playback and output

Each player reserves up to two output open or retirement tasks and separately up to two device scans. Dropping a receiver leaves the reservation with the worker until it returns. A paused music decoder can park on a full ring or at EOF. Commands and resume wake it. Video retains timed waits for the independent first-draw gate.

`src/media/audio_dec.rs` tries Symphonia first. An unsupported format at open can enter the lazy FFmpeg decoder. I/O errors and failures during playback propagate to the player. The Symphonia path duplicates mono, uses speaker positions for multichannel downmix, omits LFE and resamples stereo to the output rate with linear interpolation. The fallback uses libswresample. At EOF the worker drains the resampler and rate processor before reporting the end of playback.

`Player::configure_output` records the preferred endpoint and level. `Player::ensure_output` creates the first CPAL stream on demand. This initial device open can block the caller. Music Settings enumerates outputs on a worker and binds selections by device ID. A separate opener prepares one replacement stream, decoder and worker at the new rate with a paused clock. Stop or navigation drops the request receiver. A mismatch with the known source version rejects the candidate. On adoption the player samples the latest position and pause intent, transfers volume, mute, visualization and loop state, and sends the previous output and worker back for retirement. A switch can have a gap.

Only float32 output configurations qualify. Selection favors stereo and then proximity to 48 kHz. A failed explicit open tries the default once. If preparation fails, a working old output stays active. On detection of a lost music stream the player can try the default and then pause offline. This recovery depends on CPAL reporting the failure and the player polling it. Music mode offers device selection. The requested ID persists across launches, and the actual output can differ after fallback.

The CPAL data callback reads a bounded ring of stereo frames sized for about half a second, ramps volume, folds down to mono or fills the first two channels and leaves other channels silent. It exchanges clock and drain state through atomics. An optional second ring holds 4,096 mono samples after volume. The callback drops excess visualization samples. A UI timer performs a 512-point FFT for 32 bands and lets them decay on pause.

The waveform worker streams source-rate PCM from `src/audio/pcm.rs` into a bounded min/max envelope, coalesces pending requests and checks cancellation between packets. The same reader supports [music edits and export](DESIGN.md#music-editing-and-export) independently of the playback resampler. Up to 64 results are keyed by canonical path, file version and bin count, capped at 4,096 bins each. The sidebar requests metadata near the current audio row from a separate worker. Its cache limits entries to 8,192 and cover pixels to 24 MiB. Cover decoding checks for at most 16 MiB of encoded data and 4,096 pixels per axis. Missing artwork or waveform data need not prevent playback.

## Video session changes

The demux worker selects stream indices, extracts stream tags and chapters and lists related subtitle files. Decoder and packet channels belong to one `VideoSession`. Selecting a different audio or subtitle stream prepares a replacement session off the UI thread. The active source keeps playing during preparation. There is room for one open and one pending choice. A newer choice supersedes the pending one. The UI checks the identity of the original session's serial allocation before adopting any result. A seek changes its value, while a different session owns another allocation.

On adoption, the player samples the current playback position and preserves the user's pause intent. Audio and video seek to the new generation together. The renderer reattaches the session and reapplies presentation edits. A failed replacement open leaves the current session active. Failure of an ordinary file open or a terminal video error clears the retained frame and playback controls. The shutdown reaper also covers a pending replacement opener.

Audio packet capacity accounts for positive delay during a paused seek. A known frame size reserves three seconds of packets within 256–1,200 slots. Opus can change packet duration down to 2.5 ms, so it uses 1,200. Unknown sizes use 256. Very short packets with missing metadata or extreme interleaving can still limit preroll.

The information panel reads a snapshot of the active session. The optional D overlay samples the existing queue, media clock, frame PTS, render counters and CPU timing. It uses the video tick, normally at most four updates per second, plus explicit refreshes such as opening the overlay or completing a paused seek. Hidden diagnostics have no periodic update. An underlay draw can reuse a frame. Its count and timing do not measure display presentation.

### Chapters and subtitles

The demux worker converts up to 4,096 chapter entries from their individual time bases to the shared media origin, drops invalid starts, sorts, removes duplicate starts and limits titles to 160 characters. The timeline shows up to 256 marks. Chapter actions use the existing seek handler. Hover previews show time only. Thumbnail decoding would need an independent bounded worker and cancellation on file changes.

Supported embedded text codecs are ASS, SSA, SubRip, plain text and MOV text. Auto prefers default, then forced, then ASS/SSA among supported tracks. Without a supported embedded track it tries a matching sidecar. Discovery examines at most 1,024 entries beside the video plus exact names, keeps up to 16 regular-file candidates and reads at most one file with a 4 MiB limit. Exact stems precede language suffixes. Within a group the extension order is ASS, SSA, SRT. The language suffix accepts two or three letters and an optional two-letter region. A large directory can omit language matches beyond the scan limit. Embedded font attachments remain available to libass.

The embedded subtitle rebuild log holds up to 8,192 cues or 4 MiB of dialogue. It discards older batches and rebuilds the libass track as needed. Lines over 256 KiB are skipped. A draw visits up to 4,096 libass bitmap nodes and copies up to 16 MiB of coverage data into owned storage. The atlas is bounded to 4,096 pixels per axis. Pathological scripts can therefore lose cues or bitmap parts. These limits apply to Koma's buffers and do not bound all native font or subtitle allocations.

### Timeline preview and display capture

`src/preview.rs` waits 120 ms for a stable quarter-second bucket. One lazy worker and one pending job serve the window. `src/video_export/thumbnail.rs` uses the existing bounded CLI process controls, source version and absolute video stream. A cache holds up to twelve RGBA previews at up to 256 × 144 pixels each. The source session owns cache identity. Cancellation also guards queued UI completions. A preview never changes playback serials, frame queues or the current frame.

The [display PNG](COLOR_PIPELINE.md#video-reference-paths) reads the actual underlay only on request during BeforeRendering with GlStateGuard. One owned pixel buffer goes to a worker. The original and adjusted raster modes retain decoder frame references instead.

## Video export ownership

`src/export_ui.rs::Panel` owns the session-bound form, cached CLI capabilities and one active job. `ui/video_export.slint` projects choices, status and cancellation. The current session identity and track-switch timer guard submission. The form translates rows to absolute stream indices and clones accepted edits. A job ID identifies progress and the single joined result after a file switch.

`src/video_export` uses one external FFmpeg backend. This isolates encoding failures, supports builds whose playback libraries omit encoders and reuses the seekable output strategy of compressed music export. The worker owns its controls, child, pipe readers and stages. It shares no playback queues, CPAL work, native decoder pools or GL objects. The UI prevents concurrent audio and video exports. Shutdown requests cancellation and joins the worker. Native file dialogs or blocked system calls can delay shutdown.

See [timing and publication](DESIGN.md#offline-video-boundary), [resource limits](PERFORMANCE.md#video-export-resources) and the [operating guide](VIDEO_EXPORT.md).

## Extending the application

1. **Command.** Identify the owner of the mutation. Reuse its Slint callback or add one with the minimum required arguments. Route toolbar and menu through it. Keep dirty-state and session checks in the operation.
2. **Setting.** Choose user preference, restorable state or runtime-only data. For a saved field add the typed default, validation and missing-field test in `preferences.rs` or `history.rs`. Document its stable key and effect boundary. Incompatible changes require a version and migration plan in `storage.rs`.
3. **Shortcut.** Give the command a stable ID in `shortcuts::ACTIONS`, select overlapping scopes deliberately and set repeat policy. Dispatch the ID in the application focus handler. Use `Shortcuts.hint` or `tip` for labels. Check default collisions, reassignment, unassignment, text focus and modal cancellation.
4. **Persisted choice.** Project the loaded choice at its owner's initialization boundary. On a user action, apply the validated value and update `Profile::change`. Release any `RefCell` borrow before invoking another callback. Cover reset and temporary overrides. Avoid copying a whole live session back to JSON.
5. **Session operation.** Carry the current source identity, seek serial or edit revision through any bounded worker. Reject late completions and retire native resources on their owner thread. For offline video work see [export ownership](#video-export-ownership).
6. **Regression.** Exercise the production handler or state transition in its module. Add a disposable fixture when a real decoder, file or output is needed. Use `scripts/check_preferences.py` for Windows process boundaries and isolated profiles. Follow [Testing](TESTING.md) and record failed as well as successful runs.

## Where implementation falls short

The first CLI header probe and initial file setup can delay window creation. Display capture and diagnostic capture read the current framebuffer synchronously, then encode and write on a worker. The early 48 kHz session can require reopening for a different audio output rate. A hardware open has a 1.5 s budget. A late native call retains its worker and further opens can fall back to software. Session drop signals cancellation. FFmpeg I/O interruption is cooperative and retiring workers count against the worker limit. Verify actual frame transfers during rapid switches.

Seek generations cover packets, frames, embedded subtitle events and EOF. Demux uses a shared timeline origin and discards stale staging. Verify audible alignment, cues crossing a seek, proxy wakeups and teardown separately. See the [audit](ROADMAP.md) and [prior Linux verification](WAVE-01.3.md#linux-abi-hardware-and-shutdown).

## Native integrations

src/transport.rs maps bounded external intents to existing Slint commands after checking the active media generation and modal state. Windows uses a window-associated SMTC session. Linux sends snapshots to a D-Bus worker. Image-only operation needs neither session. Local playback state remains authoritative. See [update ownership](UPDATES.md) for the separate worker and shutdown contract.

Installed Windows defaults are applied only after a successful absent-document read. A single delayed check hands network work to the packaged helper. No media worker, render callback or audio callback performs update I/O. Replacement requires normal close approval, profile publication and current consent. The helper revalidates the signed ticket and setup requires an intact older installation. See [update ownership](UPDATES.md).

## Windows codec boundary

The [system profile](WINDOWS_CODECS.md) adds three synchronous AVCodec wrappers to the pinned Windows FFmpeg build. Existing packet filters handle AVC and HEVC configuration. Codec-specific input and output types live under scripts/mf. Transform lifetime is tied to the decoder context. The video inspector reports the actual CPU transfer path. Seek serials, frame retention, audio master clock, subtitle rendering and worker cancellation stay with Koma. Offline CLI filters consume timestamped decoder output without playback scheduling.

## Desktop launch and layout

The Windows 0.1.2 executable requested the console subsystem. A detached launch allocated a console before the first window. Release builds now request IMAGE_SUBSYSTEM_WINDOWS_GUI at link time. Debug builds retain their terminal. Use redirected handles for tracing or automated diagnostics. There is no default log file. Noninteractive CLI tools use paths::background_command with CREATE_NO_WINDOW on Windows. The caller retains pipe, cancellation and reaping responsibilities. Keep visible Shell actions and Windows consent interactive.

Slint lays out the current page on the existing window. Settings snapshots the decoder when opened. Device enumeration remains specific to music. No new frame loop or probing runs on the empty screen. Winit supplies monitor DPI. Design.scale changes selected logical dimensions before glyph rasterization. Never use it to scale the GL framebuffer, pointer coordinates, media transforms, subtitles, snapshots or glass rectangles.
