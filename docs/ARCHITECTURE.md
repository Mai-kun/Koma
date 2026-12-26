# Runtime architecture

## Startup and routing

`src/main.rs` overlaps Slint setup with CLI image decode or software video open. Windows hardware video starts after Slint component construction. CLI session readiness or fallback precedes native window creation in the event loop. Concurrent D3D11 and component setup stalled before the window appeared, even after decoder fallback. Other targets can overlap CLI hardware open with component construction. `router.rs` checks extensions and may sniff 16 bytes of an unknown file. An extension match does not imply a decoder is compiled in. Playlist scans carry a generation so stale results can be dropped. First redraw gates thumbnail and neighbor work.

| Owner | Inputs and outputs | Lifetime and pressure |
| --- | --- | --- |
| UI / render thread | Winit events, Slint properties, worker completions, current GL context | One event loop. Timers request work as needed. RenderingSetup installs resources, BeforeRendering draws under the UI, AfterRendering records startup, RenderingTeardown releases resources. |
| Image workers | Route → zune-image → preview or full pixels → mailbox → ImagePass | Gallery caches previews and neighbors. ImagePass retains the native CPU buffer across tile uploads and RGBA8 fallback. Export uses a [revision snapshot](DESIGN.md#image-revisions-and-file-publication). |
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

`src/settings.rs` holds runtime preferences. Linux file dialogs load GTK on demand. Other targets use rfd. The local winit patch receives Wayland file offers. Clipboard and trash paths still have Linux-specific assumptions.

The video worker registry keeps up to eight current and retiring handles. VA-API workers hold an independent device reference until native thread exit, including thread-local cleanup. File switching hands retiring workers to a successfully created successor. On event-loop exit the player cancels its video session. A bounded shutdown join handles an unused CLI opener, nested decoder registration and the device-open worker. No registry lock is held during join. A blocked native driver can outlast this deadline.

The VA device opener also owns an independent reference. The worker returns it through its join handle, including on cancellation or codec setup failure. A successor takes that handle only after a successful spawn. It joins and releases the old reference inside the new open budget. At most one completed opener lease can remain until another hardware attempt or shutdown. It is never reused as a decoder cache.

If terminal shutdown times out on Linux, normal loader teardown can conflict with a running native thread. After cancellation and the bounded join, the process reports failure to stderr and terminates with status 1 via `_exit`. This exceptional path skips user-space exit handlers. It does not repair the driver or guarantee completion of other pending work. Normal close and file switching retain their existing lifetimes.

## Video session changes

The demux worker selects stream indices, extracts stream tags and chapters and lists related subtitle files. Decoder and packet channels belong to one `VideoSession`. Selecting a different audio or subtitle stream prepares a replacement session off the UI thread. The active source keeps playing during preparation. There is room for one open and one pending choice. A newer choice supersedes the pending one. The UI checks the identity of the original session's serial allocation before adopting any result. A seek changes its value, while a different session owns another allocation.

On adoption, the player samples the current playback position and preserves the user's pause intent. Audio and video seek to the new generation together. The renderer reattaches the session and reapplies presentation edits. A failed replacement open leaves the current session active. Failure of an ordinary file open or a terminal video error clears the retained frame and playback controls. The shutdown reaper also covers a pending replacement opener.

Audio packet capacity accounts for positive delay during a paused seek. A known frame size reserves three seconds of packets within 256–1,200 slots. Opus can change packet duration down to 2.5 ms, so it uses 1,200. Unknown sizes use 256. Very short packets with missing metadata or extreme interleaving can still limit preroll.

The information panel reads a snapshot of the active session. The optional D overlay samples the existing queue, media clock, frame PTS, render counters and CPU timing. It uses the video tick, normally at most four updates per second, plus explicit refreshes such as opening the overlay or completing a paused seek. Hidden diagnostics have no periodic update. An underlay draw can reuse a frame. Its count and timing do not measure display presentation.

### Chapters and subtitles

The demux worker converts up to 4,096 chapter entries from their individual time bases to the shared media origin, drops invalid starts, sorts, removes duplicate starts and limits titles to 160 characters. The timeline shows up to 256 marks. Chapter actions use the existing seek handler. Hover previews show time only. Thumbnail decoding would need an independent bounded worker and cancellation on file changes.

Supported embedded text codecs are ASS, SSA, SubRip, plain text and MOV text. Auto prefers default, then forced, then ASS/SSA among supported tracks. Without a supported embedded track it tries a matching sidecar. Discovery examines at most 1,024 entries beside the video plus exact names, keeps up to 16 regular-file candidates and reads at most one file with a 4 MiB limit. Exact stems precede language suffixes. Within a group the extension order is ASS, SSA, SRT. The language suffix accepts two or three letters and an optional two-letter region. A large directory can omit language matches beyond the scan limit. Embedded font attachments remain available to libass.

The embedded subtitle rebuild log holds up to 8,192 cues or 4 MiB of dialogue. It discards older batches and rebuilds the libass track as needed. Lines over 256 KiB are skipped. A draw visits up to 4,096 libass bitmap nodes and copies up to 16 MiB of coverage data into owned storage. The atlas is bounded to 4,096 pixels per axis. Pathological scripts can therefore lose cues or bitmap parts. These limits apply to Koma's buffers and do not bound all native font or subtitle allocations.

## Where implementation falls short

Unknown extension sniffing can still perform synchronous I/O. Diagnostic capture reads the current framebuffer synchronously, then encodes and writes on a worker. The UI can wait for initial file setup. The early 48 kHz session can require reopening for a different audio output rate. A hardware open has a 1.5 s budget. A late native call retains its worker and further opens can fall back to software. Session drop signals cancellation. FFmpeg I/O interruption is cooperative and retiring workers count against the worker limit. Verify actual frame transfers during rapid switches.

Seek generations cover packets, frames, embedded subtitle events and EOF. Demux uses a shared timeline origin and discards stale staging. Verify audible alignment, cues crossing a seek, proxy wakeups and teardown separately. See the [audit](ROADMAP.md) and [prior Linux verification](WAVE-01.3.md#linux-abi-hardware-and-shutdown).
