# Working on Koma

Keep extension membership in src/router.rs. Check the [format matrix](docs/FORMATS.md) against real files in the packaged profile and test the generated inventory. Treat the registration draft, installed selection, handler registration and effective Windows default separately. Never exercise Apply against a personal installation. Use a disposable --test-root or guest.

Keep explicit queue order and duplicate identities through navigation and vetoes. Use local, bounded playlist parsing. Verify animation composition and timing, preview cancellation, media-only framebuffer ownership, and separate-process persistence for playlists and presets. Keep diagnostic reports opt-in and free of private paths.

Set opening volume only at a new Player session. Keep explicit restart separate from automatic installation on exit. Exercise signed preflight, close vetoes, profile conflicts, replacement and the installed identity before approving [updates](docs/UPDATES.md).

For [controlled performance](docs/PERFORMANCE.md), bound quiet-host admission before long runs. Use `--require-quiet` and a shared `--preflight-budget-s` for sustained playback. Keep rejected observations and decoded source identities with the evidence. Never count skipped cases as passes.

Read [BUILDING.md](BUILDING.md) and [docs/TESTING.md](docs/TESTING.md) before changing native code. These rules supersede the legacy AGENT.md. Keep the numbering for source references.

1. Slint winit/FemtoVG and libplacebo share one current GL context (GLES 3.0 baseline). Keep the root transparent. Draw the underlay in BeforeRendering, guard every libplacebo call there with GlStateGuard, and restore GL state on every exit. Keep redraws event-driven.
2. Enter libav through FfmpegRuntime::get (OnceLock). Startup, images and Symphonia-supported music must never initialize or call FFmpeg.
3. Keep disk I/O, decoding and encoding off UI/render. The CPAL data callback must be lock-free and allocation-free. Use bounded SPSC data and atomics, no blocking, logging, system calls or allocating channels.
4. Isolate platform-specific decoding in src/media/hwaccel.rs. Keep routing, audio and rendering portable.
5. Check native signatures against generated bindings or the actual headers. Use RAII, destroy textures before renderer, then pl_opengl and log while current. Propagate decoder errors to UI without unwrap in hot paths.

For video controls, use the [session and clock contracts](docs/DESIGN.md#video-navigation-and-synchronization). Keep pending work tied to its source session and seek serial. Verify real frame order on VFR media, preserve the two [PNG capture modes](docs/COLOR_PIPELINE.md) and check paused idle with diagnostics hidden.

For [video export](docs/VIDEO_EXPORT.md), freeze verified inputs, absolute stream indices, interval and accepted edits before dispatch. Keep CLI discovery and encoding off startup, UI and playback workers. Preserve seekable stage ownership and exclusive publication. Exercise [packet identity, decoded timestamps and cancellation](docs/TESTING.md#wave-05-video-export) on disposable media.

For [still images](docs/COLOR_PIPELINE.md#still-images), apply orientation once before proxy creation and verify export with an independent decoder. For [music edits](docs/DESIGN.md#music-editing-and-export), test the submitted revision, failed publication, replay after path replacement and paused output changes. Use [disposable fixtures](docs/TESTING.md#wave-03-media-checks).

Preserve [revision and output safeguards](docs/DESIGN.md#image-revisions-and-file-publication). Exercise mutations only on disposable copies. For [Windows startup comparisons](docs/PERFORMANCE.md), run the prebuilt release directly on an unobstructed desktop. Keep the fixture set, native prefix and polling intervals fixed. Record actual decoder and transfer format, failures and missing coverage in the current wave’s verification record. Preserve [prior results](docs/WAVE-01.2.md).

Local commits are authorized for this and future Koma waves. The lead owns the integration index. Assign one writer per file and reserve subagent commits for explicitly assigned isolated worktrees. Stage reviewed paths or hunks explicitly and check the staged diff. Keep each commit focused and buildable, with relevant tests, documentation and a descriptive English message. Record verification, commit hashes and final status. Preserve unrelated work and keep generated evidence, binaries, credentials and archives out of Git. Never rewrite user history. Push only explicit, reviewed refs within the authorized task.

Within an approved numeric release task the owner grants standing authorization for reviewed fast-forward pushes to dev, hosted verification, new protected tags after all checks pass, artifact attestation, production manifest signing with the approved identity, publication of the approved version and automatic update verification. Proceed without repeated owner confirmation. Follow the [release controls](docs/RELEASING.md#standing-authorization), including independent review and fresh approvals tied to the exact commit, run and artifact hashes.

Obtain separate owner approval for destructive operations, changes to repository security policies, replacement of signing keys, purchases or changes to the approved distribution scope.

Conclude every major wave with atomic local commits. Agents must prepare the complete external handoff themselves, including a revision-specific Git source archive verified against final HEAD, a self-contained review report, captured Git state and relevant verification evidence. Leave no collection or command execution to the user.

Run locked Cargo check and tests or Clippy at each stage. Record failures and untested platforms. On this Windows workstation prefix compilation, linking, packaging, heavy stress and compiling tests (including WSL builds) with `%LOCALAPPDATA%/BuildMgr/buildmgr.exe run --agent codex` from the project directory. Keep WSL worker counts bounded. Never nest managers. Run editing, Git, inspection and lightweight prebuilt tests directly. Respect launcher admission and local user instructions. For the MSVC DLL workflow, enter the staged environment in each new shell as described in BUILDING.md. Verify the [actual application color path](docs/COLOR_PIPELINE.md) separately from the native reference probe.

Use an isolated absolute `KOMA_HOME` for every application test, including launches from scripts that filter environment variables. Keep real profiles and paths out of fixtures and reports. Follow the [configuration contract](docs/CONFIGURATION.md) for migrations, reset, shortcut scope and separation of preferences from session state. Exercise a separate-process restart for persistence changes.

For [distribution](docs/DISTRIBUTION.md) keep playback DLLs separate from CLI tools. Audit imports against pinned archives. Run setup only under an isolated account or with --test-root for automated verification. Never write real default associations during tests. Keep [update trust](docs/UPDATES.md) mandatory, test keys ephemeral and publication within the approved release task. Do not equate clean PATH with a clean machine.

Regular public releases use MAJOR.MINOR.PATCH. PATCH covers fixes and compatible improvements, MINOR covers substantial functional development and MAJOR marks major product or compatibility milestones. Reserve prerelease suffixes for explicitly authorized exceptional tests. Use the stable manifest channel for numeric versions. Test the previous published clients against the signed candidate and preserve opt-outs.

Before creating or pushing a protected release tag, complete the [pre-tag checks](docs/RELEASING.md#before-creating-a-protected-tag) on the exact production commit. Record the full SHA and passing local and hosted results. Pending, skipped, failed or cancelled required checks block tagging. Any commit change invalidates that approval. Never move a protected tag without separate, explicit owner authorization.

Every Windows release must embed the approved public key and ship the exact authenticated [update manifest](docs/RELEASING.md) and detached signature. Fail closed on missing trust or mismatched artifacts. New installed profiles must check and download automatically on the appropriate channel and install on safe exit. Preserve opt-outs and existing profiles. Test real anonymous GitHub delivery and upgrade between distinct versions on a separate clean Windows client. Keep lab keys, signing operations, read-only builds and approved publication separate. Never expose private keys, credentials or build caches. A public Actions upload is distribution too.

Require [GitHub Artifact Attestations](docs/RELEASING.md#installer-provenance) for the exact Windows installer in every release. Verify independently against Mai-kun/Koma, release.yml, protected tag, full approved commit and hash before signing, at draft and after publication. Keep the approved RSA identity for updates. Never bypass Windows security or require paid signing for the first preview.

For Windows release builds use the system profile for both FFmpeg trees and Cargo without default features. Validate both loaded registries, the application marker, Cargo graph, private CLI pair, and exact source kit. Keep development decoder binaries out of public packages. Test untimed Annex B through EOF as well as timestamped AVC, HEVC P010 and AAC priming and seek. See [Windows codecs](docs/WINDOWS_CODECS.md).

For Windows setup preserve the [installer design and visual acceptance checks](docs/DESIGN.md#windows-installer). Keep interactive WPF presentation separate from the verified transaction. Never load external XAML, add a second installation engine or open setup UI from silent updates. Before publication review captures from the compiled release in both languages and themes, including progress, failures, upgrade, removal, keyboard focus and high DPI. Require an independent visual review, the full lifecycle suite and a real upgrade from the prior published client.

For [desktop UI](docs/DESIGN.md#desktop-surfaces), preserve the Windows GUI subsystem and use paths::background_command for unattended tools. Keep interactive shell launches explicit. Use one titlebar, shared Design roles and the existing profile. Test [the actual package](docs/TESTING.md#desktop-verification) with isolated data, launch observation, native-resolution captures, keyboard interaction and independent visual review. Distinguish injected scale factors from monitor transitions.
