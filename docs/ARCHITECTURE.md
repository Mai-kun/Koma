# Runtime architecture

## Startup and routing

`src/main.rs` creates the Slint window, connects callbacks and schedules work. An optional CLI image can start decoding on a worker while the window initializes. `router.rs` checks extensions and may sniff 16 bytes of an unknown file. An extension match does not imply a decoder is compiled in. A playlist scan can start before the event loop. First redraw gates thumbnail and neighbor work.

| Owner | Inputs and outputs | Lifetime and pressure |
| --- | --- | --- |
| UI / render thread | Winit events, Slint properties, worker completions, current GL context | One event loop. Timers request work as needed. RenderingSetup installs resources, BeforeRendering draws under the UI, AfterRendering records startup, RenderingTeardown releases resources. |
| Image workers | Route → zune-image → preview or full pixels → mailbox → ImagePass | A generation identifies requests. Gallery caches previews and neighbors. The render pass uploads tiles and may release CPU pixels. Image edits can be baked into new buffers. Export uses CPU transforms. |
| Audio worker | Symphonia, then lazy FFmpeg fallback → float PCM → DSP → rtrb | Producer handles resampling, rate and effects. CPAL consumes samples, supplies silence on starvation and publishes clock state through atomics. UI never owns the audio callback's ring consumer. |
| Video session | Lazy FFmpeg → demux → bounded packet queues → video decode and optional audio decode | Software frames or transferred hardware frames enter a bounded channel. A VideoFrame owns its AVFrame and may hold a transfer pool slot. Seek serials distinguish generations. |
| VideoPass | Timed frames, playback clock, edits and subtitle events → cached textures → libplacebo | Local lookahead is driven by audio position or wall time without audio. The current frame supports pause and snapshot references. A subtitle engine produces an atlas or plain text. A worker converts a referenced frame for PNG. |

## Ownership boundaries

`src/render/context.rs` bridges the Slint GL loader to libplacebo. Video and image passes own textures. A plane descriptor borrows its texture for rendering. Teardown must destroy pass resources while GL is current, before the renderer, GL wrapper and log. `src/media/ffmpeg_lazy.rs` owns one-time initialization and native handle wrappers. Hardware negotiation and frame transfers live in `hwaccel.rs`. A configured device is distinct from a frame actually transferred. The decoder publishes the latter in hw_flag. Pooled software storage follows the hardware allocation dimensions and exposes the visible frame dimensions. A retained F12 reference prevents writes to its storage on reuse. Image and video texture disposal after a UI change is deferred to a current-context callback. See [capture boundaries](COLOR_PIPELINE.md) and [the verification record](WAVE-01.1.md).

`src/settings.rs` holds runtime preferences. Linux file dialogs load GTK on demand. Other targets use rfd. The local winit patch receives Wayland file offers. Clipboard and trash paths still have Linux-specific assumptions.

## Where implementation falls short

Unknown extension sniffing and image re-decode can still perform synchronous I/O on UI/render. Diagnostic capture reads the current framebuffer synchronously, then encodes and writes on a worker. Video open waits for session setup. A proxy completion can leave a periodic wakeup running. Seek requests publish the latest destination before changing the generation. The demuxer discards stale staging and old audio, and decoder EOF messages carry their generation. Sample-accurate post-seek audio and subtitle overlap still require validation. The [audit](ROADMAP.md) lists specific races and tests for each boundary.
