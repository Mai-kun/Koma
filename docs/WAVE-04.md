# Wave 04 · Architecture, controls and persistence

This wave starts on dev at 47df01dccaa6bc8aad4504973a85c016851ba01b. The preserved Windows release matches the Wave 03 production digest 52dd9be6df048cda9fd1637eab0a853baa14c1dc017808e515a1a42a9186ca6d. The index and tracked files were clean. ROADMAP.md at repository root and two untracked ZIPs belonged to the existing checkout. The previous repeat Cargo check was declined by BuildMgr after Wave 03 lint cleanup.

## What changed

The baseline had a runtime graphics singleton, per-video choices, player DSP state and Slint properties. It had no persistent user configuration or supported legacy document. Fixed accelerator comparisons, tooltip strings and some menu entries had diverged. No startup or restoration step could safely treat a file title, playlist index or requested decoder as an active session.

Koma now has one [settings reference](CONFIGURATION.md), window-owned preferences and separate recovery state. Default viewing, output and renderer choices reach their existing owners. Settings, recent items, named equalizer curves and a shortcut editor use the same overlay. A gear is available even when no file is open. Staged file publication and stale-writer rejection protect both JSON documents. No new locked package version, service, database, general event bus or replacement media abstraction was needed.

The two bounded reads are timed separately. Preferences seed video defaults before the CLI hardware decision. Recovery state loads after component construction. Saving coalesces changes and finishes before native worker shutdown. No file validation scan runs at startup. Media identity is captured during decode. Only successful opens can enter history. A matching position uses the same generation-invalidating seek as the timeline. Music with a possible bookmark starts with output held until source validation. Positions are checkpointed at session boundaries, so an unexpected exit can lose recent progress. Recent history and automatic resume are opt-in. The application never automatically reopens a file.

The [ownership guide](ARCHITECTURE.md) covers the event loop, worker, GL, playback and serialization boundaries. The [export design](EXPORT_READINESS.md) uses existing source identity, stream information and owned VideoEdits. Snapshot pixels, frame scheduling, monitor ICC and display shaders cannot establish general offline parity. Wave 05 requires a separate decision and no export job was implemented here.

## Specialist assignments

Twenty distinct Codex specialists worked in batches of up to three. Review follow-ups used the original specialist. The lead retained the index, integration, machine admission, runtime checks, acceptance and final packaging. Source reviews below complement the execution results rather than establishing desktop coverage by themselves.

| ID | Assignment and outcome | Evidence or open boundary |
| --- | --- | --- |
| 01 | Architecture dependency and risk map | Opening versus successful admission, shutdown and authority table in the evidence package |
| 02 | Bootstrap and inspector extraction | Inspector body compared to baseline. Mailbox creation still follows early CLI image launch |
| 03 | Session lifecycle review | Initial music generation, track reconstruction, drained EOF and shutdown review |
| 04 | UI projection review | Modal placement, focus return, all dispatch IDs and projected labels checked |
| 05 | Shared actions | Keyboard and toolbar callbacks converge. Removed duplicate Ctrl+S and ineffective music rename and trash entries |
| 06 | Accelerator validation | 47 action IDs. Scope, aliases, conflicts, reset and unknown IDs tested in shortcuts |
| 07 | Versioned schema | Preferences tests for defaults, malformed numbers, bounded collections and Unicode |
| 08 | Transactional storage | Storage tests for migration, interruption, denied replacement, competing writers and recovery |
| 09 | Settings interface | General, Audio, Video and Keys sections, explicit reset confirmation and save feedback |
| 10 | Image preferences | Background survives navigation and cover art remains distinct. Filmstrip and slideshow use existing controls |
| 11 | Audio preferences | Lazy preferred CPAL ID with one default fallback. Shared speed, volume, repeat and shuffle |
| 12 | Video preferences | Quality, deband, dither, hardware request and subtitle mode. One resource reader supersedes obsolete shader and ICC requests |
| 13 | Bookmark model | File replacement, duration, beginning, end and short-track tests |
| 14 | Recent files and geometry | Bound to 24 items. Monitor and DPI validation tests. Wayland placement belongs to the compositor |
| 15 | Named presets | Up to 32 validated EQ curves. Existing folder queue cannot preserve arbitrary ordering, duplicate identities or multiple directories |
| 16 | Platform and error review | Protected unchanged files now reject explicit saves. Autosave success leaves warnings intact |
| 17 | Export readiness | Design covers stream mapping, packet boundaries, VFR, color, transforms, cancellation and publication |
| 18 | Independent safety review | Corrections below. No new native callback work or change to GL ownership |
| 19 | Regression harness | Separate-process restart driver with disposable copies and isolated KOMA_HOME |
| 20 | Documentation and handoff | Architecture extension guide, matrix and synthetic examples. Lead assembled and verified artifacts |

## Review and limitations

- An early music start could publish the head of a song before resume. The possible-bookmark gate holds its clock until the initial decoder event. A later seek wins. A video track reopen also compares the original known version before adoption.
- Checkbox state, renderer preset selection, reset feedback, keyboard focus and the empty-window settings path were corrected during integration. Successful automatic writes no longer replace shortcut conflict messages.
- A partial staging mistake made 3ccb25c non-buildable in isolation. Its immediate follow-up 7a030e7 restores both callback scopes and adds the missing player getters. Treat those two commits as one review unit. History was left intact.
- A path, size, modification time and platform identity cannot detect all in-place edits with restored timestamps. Renaming or moving a file forfeits automatic resume. No content hash scan occurs. Stale writers are rejected without merge. The two documents have independent failure boundaries. A forced exit can interrupt either update.
- Runtime-only choices include per-file tracks, temporary offsets, transformations, active edits, A/B markers, pitch toggle, visualization and export job choices. The playlist remains generated from the folder. No persistent user-authored playlist or M3U interchange was introduced. Preset management covers EQ curves. No global keyboard hooks, session auto-open, offer-to-resume dialog or platform-independent placement guarantee.
- Permanently blocked native calls, physical device disconnection, physical HDR and GPU loss remain open. WSLg and isolated clipboard tests cannot certify a native Linux or native Wayland desktop.

## Verification cutoff and decision

The owner requested an immediate report without further tests. This is a review snapshot. The optimized Windows build was running at cutoff. Its exit and application behavior are unverified here. The Windows formatting, locked all-targets check, strict Clippy and test commands exited 0. The suite passed 358 cases with 12 ignored. The prebuilt test executable then passed 20 video fixture invocations including software and D3D11VA and three audio cases including virtual device fallback and seven export choices. Two clipboard cases remain ignored. Python passed 19 cases. The WSL2 test build was interrupted by request during compilation, exit 2. Intermittent Linux timeouts remain unclassified.

| Gate | Decision |
| --- | --- |
| Architecture | Independent aggregate source review found no outstanding critical defect. Acceptance pending release lifecycle verification |
| Configuration and persistence | Schema, migration and publication tests passed. Separate application launches, UI reset and crash recovery in the running product remain unverified |
| Commands and shortcuts | Integrated with 47 scoped actions. Resolver tests passed. Desktop focus, actual editing, collisions and tooltip projection still require verification |
| Application state | Identity, geometry and history unit coverage passed. Actual restart, automatic resume and output restoration across launches remain open |
| Cross-mode and platform | Partial Windows test coverage. No final release smoke, image GPU parity, actual video color capture, desktop switching or screenshots. Linux and physical hardware limits remain open |
| Performance | NOT TESTED for Wave 04. No load-time, startup, navigation, idle or playback samples. Inherited acceptance outstanding |
| Export readiness | Design ready for review. Before authorizing Wave 05, verify this release and settle source selection, packet boundaries and output color policy. No Wave 05 work started |
