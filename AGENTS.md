# Working on Koma

Read [BUILDING.md](BUILDING.md) and [docs/TESTING.md](docs/TESTING.md) before changing native code. These rules supersede the legacy AGENT.md. Keep the numbering for source references.

1. Slint winit/FemtoVG and libplacebo share one current GL context (GLES 3.0 baseline). Keep the root transparent. Draw the underlay in BeforeRendering, guard every libplacebo call there with GlStateGuard, and restore GL state on every exit. Keep redraws event-driven.
2. Enter libav through FfmpegRuntime::get (OnceLock). Startup, images and Symphonia-supported music must never initialize or call FFmpeg.
3. Keep disk I/O, decoding and encoding off UI/render. The CPAL data callback must be lock-free and allocation-free. Use bounded SPSC data and atomics, no blocking, logging, system calls or allocating channels.
4. Isolate platform-specific decoding in src/media/hwaccel.rs. Keep routing, audio and rendering portable.
5. Check native signatures against generated bindings or the actual headers. Use RAII, destroy textures before renderer, then pl_opengl and log while current. Propagate decoder errors to UI without unwrap in hot paths.

Preserve [revision and output safeguards](docs/DESIGN.md#image-revisions-and-file-publication). Exercise mutations only on disposable copies. For [Windows startup comparisons](docs/PERFORMANCE.md), run the prebuilt release directly on an unobstructed desktop. Keep the fixture set, native prefix and polling intervals fixed. Record actual decoder and transfer format, failures and missing coverage in the [Wave 01.2 record](docs/WAVE-01.2.md).

Run locked Cargo check and tests or Clippy at each stage. Record failures and untested platforms. On this Windows workstation prefix compilation, linking, packaging, heavy stress and compiling tests (including WSL builds) with `%LOCALAPPDATA%/BuildMgr/buildmgr.exe run --agent codex` from the project directory. Keep WSL worker counts bounded. Never nest managers. Run editing, Git, inspection and lightweight prebuilt tests directly. Respect launcher admission and local user instructions. For the MSVC DLL workflow, enter the staged environment in each new shell as described in BUILDING.md. Verify the [actual application color path](docs/COLOR_PIPELINE.md) separately from the native reference probe.
