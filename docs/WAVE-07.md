# Wave 07 | Desktop integration and internal packages

**Ready for Wave 08 with documented debt. Public release and daily-use acceptance remain blocked.** No release was published, signed or tagged. No visibility, real profile, system default or remote branch was changed. The owner requires all three first-release gates below.

| First-release gate | Evidence | Pending |
|---|---|---|
| Installer on GitHub Releases | Local unsigned x64 setup built. Private Mai-kun/Koma, gated manual draft workflow | Resolve rights, anonymous client access and authorization. Hosted CI and actual delivery untested |
| Authenticated automatic updates | Settings, bounded discovery, SemVer, signed manifest verification and safe-exit installation implemented. Offline transfer and real replacement tested | No production trust anchor. Test two distinct signed versions over HTTPS on a clean installed client, including recovery and active work |
| Windows default application | Images, audio and video register independently under org.koma.Koma. Temporary-registry selection, conflict handling and removal passed | Test real shortcuts, Explorer, Default Apps consent, upgrade and removal in disposable accounts. Windows owns the final selection |

See [distribution](DISTRIBUTION.md), [updates](UPDATES.md), [release controls](RELEASING.md) and [license review](LICENSE_REVIEW.md). The Windows application and setup still need trusted .NET Framework 4.8, VC++ v14 runtime and graphics prerequisites as applicable. Standalone playback does not require the export CLI.

## Scope and build identity

Started on dev at b918c276cd56645ab91dcb318f239984844bcd32. The 30 assignments ran on 30 distinct workers, with the lead coordinating the index, builds and evidence. Workers 19 and 30 independently reviewed packaging and update safety. The application and Windows packages use a12adfbae1428d4f307087ed9cb46b6d87f08209, version 0.1.0. The Ubuntu package uses that executable source with the 03774bc recipe fix. Package hashes and the final documentation revision are in the external review bundle.

Windows 11 Pro build 26300, Ryzen 5 2600, 16 GiB, GTX 1660 SUPER, 144 Hz. Balanced BuildMgr handled local build and packaging stages. Formatting, locked all-target check, locked tests (416 passed, 16 ignored by default), strict all-target Clippy and locked release build passed. Python passed 26 tests. Additional checks passed 20 media invocations, three audio tests, four export fixture tests and 64 offline updater assertions.

## Windows acceptance

- **Runtime and portable PASS in isolation.** Koma.exe plus 30 packaged x64 DLLs launched with Windows-only PATH from unrelated directories with Unicode and spaces. No unexpected dependency locations observed. System drivers and runtimes were already installed. No clean-machine claim.
- **Setup PASS in sandbox.** Verified installation, reinstall, upgrade, retention of the predecessor, injected rollback, refusal to replace a busy or modified installation, profile and source preservation and removal. The original lifecycle driver in b91d208 failed before installation on environment-key casing, fixed in f83fdca. Actual Installed Apps removal and clean-account lifecycle remain open.
- **Controls PASS for tested commands.** Initial video sessions missed the window handle. c1baf39 defers activation until available. System queries and play/pause commands worked for uniquely identified audio and video sessions. Physical media keys and multi-player routing remain open.
- **Updates PASS for offline helper tests only.** An ephemeral RSA key authenticated the test manifest. A real Wave 06 executable with a synthetic 0.1.0-preview.1 receipt was replaced by the final application. Both actual Cargo builds were 0.1.0. The driver invoked the helper with a simulated transport and an exited parent. Restart rendered the fixture. The installer rejected downgrade. Tampering, malformed metadata, wrong platform, truncation and cancellation tests do not establish an unattended production upgrade. A killed helper can leave a partial stage. Power loss, failed restart and full scheduling during dirty audio or active export remain open.
- **Media PASS on fixtures.** Main 10 underlay and snapshot errors reached one and three RGB levels. Still-image neutral comparison was exact and tested combined corrections reached two. Twelve encoder/container outputs decoded independently with separate tools including NVENC. Packaged export UI covered Quick, Advanced, cancellation, close and input replacement. Fourteen source hashes matched. Profile restart tests covered resume and damaged or newer state.

## Linux and file operations

| Area | Result |
|---|---|
| WSL2 Ubuntu 24.04 amd64 | Locked debug application build and 28 focused tests passed. Software Main 10 passed 48 frames. Native Linux build and desktop verification remain blocked |
| Ubuntu package | Internal stripped-debug .deb built, extracted, compared and launched. The 47f2c02 recipe initially missed CRLF Cargo version lines. 03774bc passed both line endings. Loader diversion warnings require clean installation checks |
| Arch and desktop integration | PKGBUILD template, staging script, icon and MIME entry supplied. No makepkg build, native installation, removal, native X11, desktop dialogs, clipboard or DnD acceptance |
| WSLg | XWayland image rendering and teardown passed with Mesa D3D12. Forced llvmpipe failed libplacebo validation and the test timed out. Wayland-only launch failed because Slint 1.18.1 forces X11 on WSL. Native Wayland remains blocked |
| MPRIS | Metadata, explicit play, pause, two-second seek, resume and shutdown passed over a private bus with a staged Pulse plugin. Initial autoplay differed between probes |
| R01 VA-API | Strict WSL Main 10 failed the 1500 ms device deadline. Late readiness and software fallback do not establish hardware transfer. Native drivers and blocked calls remain open |
| R02 exclusive publication | Disposable v9fs probe reproduced EINVAL and verified refusal before encoding. Linux temporary storage supported exclusive publication. No overwrite fallback |
| R03 CLI compatibility | Two-second packet copy validated on Linux. FFprobe 6 reported negative AAC origin where 8 reported zero. VFR Quick suite failed safely on 6. Keep origin and IDR restrictions |

## Performance and reliability

Controlled acceptance remains **BLOCKED** for P01–P10. Two final 30-second admission windows ranged from 63.2% to 90.1% host CPU. All three startup pairs failed CPU admission. No full 60-second campaign ran. The following Windows observations are diagnostics only. They neither establish a packaging regression nor meet acceptance.

| Metric | Target | Observed under contention |
|---|---|---|
| First media render, image / software / hardware | Median ≤250 / 350 / 500 ms | One rejected pair each. Wave 06 main-to-media 1103 / 682 / 1031 ms, portable 583 / 602 / 1120 ms |
| Cached navigation | Median ≤10 ms | 24 cached steps per build. Wave 06 median 16.825 ms, portable 16.515 ms |
| Sustained playback | Drops <0.1% | Six seconds each. Of 360 expected frames per run, late replacements were 48 / 16 at 720p60 and 6 / 5 at 1080p60, software / D3D11VA |
| Internal A/V clock | 20 ms aim | Median absolute gap 10 ms in each short run. Maxima 220 / 47 / 20 / 73 ms in the same order |

No change to the [admission rules](PERFORMANCE.md). Repeat on a quiet host. Keep idle, startup and playback traces separate from physical presentation and long-session verification.

## Remaining gates

D01 blocks distribution. The inventory includes 371 possible components and 219 distinct license texts with 16 root-text searches unresolved. No project license has been selected. Resolve attribution, Slint terms, corresponding source and actual native configurations. Rebuild under neutral paths because diagnostic strings contain build paths. Pin a production public key and test all hosted jobs. Public redistribution of the current artifacts is not approved.

Retain R04–R09 for long RAM/VRAM checks, physical device loss, audio disconnection, HDR and timing, destructive failures, native desktops, extreme color parity and broader malformed inputs. Partial copies still require verified H.264 IDRs. No HDR transcode or video sharpening. Grading can be slower than real time. Subtitle, chapter and framing restrictions and all previous deferred features remain.

The recommended next review covers release candidates, UX polish, accessibility, localization consistency, critical failures, controlled performance, final documentation and owner decisions. No follow-on wave was started.
