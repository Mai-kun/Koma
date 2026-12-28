# Distribution licensing review

## Controlled Windows reference

[Codec choices and limits](WINDOWS_CODECS.md) apply to the two new FFmpeg builds. The earlier broad binary distribution is a historical comparison. Review the per-build enabled features, exact native source recipes and runtime inventory. Separate public source availability from permission to redistribute codec implementations. No paid licenses have been purchased.

For the matching source kit, see [release controls](RELEASING.md#controlled-native-release). Archive hashes identify original upstream inputs. Supplemental notice digests in scripts/codec-sources.json and scripts/runtime-notices.json identify the packaged texts after line-ending and trailing-whitespace normalization. The original source archives retain their original copies. Keep patent files and embedded runtime notices with the binaries.

**The earlier reference binaries remain internal.** The owner selected GPL-3.0-only for Koma-owned code and original assets and confirmed the rights to license them. Third-party components retain their own terms. A project license decision does not authorize publication, establish redistribution rights for all inputs or grant patent clearance.

## Source publication

Koma-owned source and original artwork use [GPL-3.0-only](../LICENSE). The modified [Winit](../patches/winit/LICENSE) files carry change notices for Wayland and X11 drag and drop. The [historical notices](HISTORICAL_NOTICES.txt) collect the texts from 99 checksum-verified crate archives identified in historical Linux build metadata. This inventory is separate from the Windows installer and does not authorize redistribution of a Windows runtime. Do not publish old build directories or use an old clone to repopulate missing refs.

## Decisions for the owner

1. Plan for [GPLv3 section 6](https://www.gnu.org/licenses/gpl-3.0.en.html#section6) before distributing binaries. For a network release, prepare the exact corresponding source with local patches, interface definitions, build and installation scripts and required dependency material. Provide recipients equivalent access and clear directions. Check whether installation information is required. A separate public release repository does not remove these obligations. Do not expose private history or signing secrets.
2. Use the GPL-3.0-only alternative declared by Slint 1.18.1 and the nine related Slint packages in the Windows graph. Include the relevant toolkit source and retain its notices. The collected texts also preserve the alternative royalty-free and software licenses. This build relies on the GPL route, so the royalty-free license's AboutSlint or badge provision is outside that choice. Verify applicable interactive legal notices and source availability before shipment.
3. Review the intended countries, codecs and distribution channel with qualified counsel. Approve an exact corresponding-source and attribution process for the selected artifacts before any release. Document who supplies the sources, how recipients find them, how long they remain available and how replacements are tested.

## Reproduce the Windows inventory

After a locked release build and PE verification, run from the repository root with Python 3.14 or newer. Supply the original package cache with `--cache` if it is outside `PREFIX/packages`.

```text
python -B scripts/notices.py OUT PREFIX PE_JSON
```

Use a fresh output directory and the actual runtime inventory. The collector reads Cargo metadata and the normal and build graphs offline. It excludes inactive Cargo features, dev-only crates and unrelated targets. A crate reachable both ways counts in the runtime graph. This classifies possible linked inputs without claiming that every function survives optimization. Registry SHA-256 values come from Cargo.lock. Winit comes from the source archive. DLL hashes identify the binaries. The separate PE inventory records verified input archives and their digests.

The CycloneDX 1.5 component list in `sbom.json` records upstream declarations, source locations and roles. `THIRD-PARTY-NOTICES.txt` maps each component to deduplicated texts in `licenses/`. The text filenames are their SHA-256 values. Retain the notices verbatim, including contributor credits. This inventory covers the active Windows target, not a Linux binary, the operating system, compiler internals or every statically embedded subcomponent. Inventory each Linux build separately against its resolved Cargo graph and installed distribution packages.

Inspect every `REVIEW REQUIRED` entry. Inspect nested resources, build-generated code, Rust standard library, compiler runtimes and bundled third-party sources independently. Verify source checksums against the lock. A generic SPDX name cannot replace required copyright notices.

## Wave 08 supplemental notices

The 16 Wave 07 gaps were all Rust packages. The [supplemental index](../packaging/licenses/sources.toml) binds each package name and version to its published Cargo VCS revision, upstream repository and SHA-256 text references. Collection is offline. For each indexed crate, compare the commit in `.cargo_vcs_info.json` with that index and verify every supplied text digest. Use the exact commit when refreshing workspace files. The notices and SBOM link each collected text to its component. Preserve public author credits in the texts.

| Inputs | Sources and limits |
|---|---|
| alloc-stdlib, clipboard-win, rspolib, taffy | Upstream BSD, Boost, and MIT notices from the exact published revisions. Taffy retains the earlier Stretch attribution |
| dasp_sample, lofty, lofty_attr, ogg_pager, lyon_algorithms, lyon_extra, lyon_geom, lyon_path | Both workspace files per revision. Supplement short Apache notices with the [complete standard terms](https://www.apache.org/licenses/LICENSE-2.0) |
| gl_generator, khronos_api | gl-rs Apache text and crate copyright headers. Review Khronos XML and generated output separately |
| zune-inflate | Project notice, zlib text and crate header plus standard Apache text. No standalone upstream MIT file at that revision |
| ffmpeg-sys-next | The Rust binding declares WTFPL and has no root text even in its upstream repository. Supply a clearly labeled [WTFPL v2 reference](https://www.wtfpl.net/about/) with normalized line endings and trailing blank line removed. No binding-specific text is implied. Playback libraries have different terms |

These are 15 upstream collections and one standard reference. Zero missing text references does not establish legal sufficiency. Review attribution and compatibility for each chosen alternative before shipment. Run `python -B -m unittest discover -s scripts -p test_notices.py` to check version binding, tamper rejection and the local text inventory.

## Material obligations and unresolved provenance

- Symphonia crates declare MPL-2.0. Identify the covered files, supply corresponding source including any modifications, and inform recipients how to obtain it. Check secondary-license compatibility and any Exhibit B notices for the GPL combined work. See [MPL section 3](https://www.mozilla.org/en-US/MPL/2.0/).
- Vendored Winit 0.30.13 includes the native Wayland drag-and-drop modification. Preserve the [Apache 2.0](https://www.apache.org/licenses/LICENSE-2.0) text, relevant notices and modification markings. Compare against the unmodified upstream crate and verify notices in changed files before shipment.
- The pinned FFmpeg shared build reports `n8.1.4-43-gfc652537fd-20261219`. In the staged shell inspect `ffmpeg -version` and `ffmpeg -hide_banner -L`. The checked build has `--enable-version3` and `--enable-shared`, neither GPL nor nonfree enabled, and x264/x265 disabled. It reports LGPL v3 or later and supplies LGPL v3 text. Do not apply this classification to different builds. Keep the corresponding GPL text alongside it. Match exact sources, downstream patches, configuration and linked dependencies to the binaries. Review library replacement, debugging and reverse-engineering rights, and verify any source delivery or written offer against the actual license and method of distribution. See [FFmpeg's checklist](https://ffmpeg.org/legal.html).
- The build enables libraries including OpenH264, Kvazaar, libaom, SVT-AV1 and libvpx. A DLL import walk misses code linked into a library. Review the build provider's full source and dependency manifest, notices and codec permissions. Do not assume [Cisco's binary terms](https://www.openh264.org/BINARY_LICENSE.txt) cover a third-party build. Omitting the optional FFmpeg and FFprobe executables leaves the playback DLL review outstanding. Reassess any future CLI bundle independently.
- MSYS2 UCRT64 archives supply package declarations and license files. The libplacebo 7.387.0 header specifies LGPL 2.1 or later. Check its source and relinking conditions as well as those of GLib, FriBidi and other copyleft inputs. The libass 0.17.5 package declares ISC and omits the usual license directory. The collector preserves both public header notices and [upstream COPYING](https://github.com/libass/libass/blob/4a05d8127f525943ebf45fdc6497c9e665947f0d/COPYING). It adds [FFmpeg's companion GPLv3 text](https://github.com/FFmpeg/FFmpeg/blob/fc652537fd46691a7f29c9dcd2de4aaca45cec6f/COPYING.GPLv3) to the supplied LGPLv3 text. Check downstream packaging changes separately.
- Review FreeType's alternatives, custom terms for fontconfig, libpng and bzip2, package-wide declarations for gettext and lcms2, and the precise GCC runtime exception for libgcc and libstdc++. Resolve the terms per distributed file. Review Windows SDK and compiler runtime redistribution requirements separately. Do not copy Windows system DLLs.
- Inspect all embedded SVGs under `ui/icons` and the package icon for provenance and attribution. No standalone application font assets were identified in the initial tracked tree. System font lookup, font libraries, subtitle attachments and any embedded toolkit resources require separate checks. Do not bundle arbitrary fonts from the workstation.

Recheck the inventory when Cargo features, the lock, native archives, icons, toolchains or installer payload change. A manifest hash verifies file identity only. Open licensing questions and missing source materials remain release gates.

## Wave 08 provenance check

The Windows graph includes 340 registry archives verified against the lockfile plus vendored Winit. For FFmpeg, all 223 file payloads including the seven playback DLLs matched the upstream Windows LGPL x64 shared artifact at [autobuild-2026-12-19-13-21](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-12-19-13-21). The upstream archive SHA-256 was 39079964544096420d8584e7fe4e2f793b41b161adf771b3de2b38ae926c18bb. The staged container had different bytes. The build recipe snapshot was 0b392d468c422feddf541738819e53fcc5a857c4. Matching payloads and recording recipes improves provenance. It does not complete the exact corresponding-source set or clear all linked components, applicable codec rights or redistribution territories. Keep binary distribution blocked.

## Windows system configuration

The owner accepted the identified residual patent risk for the free worldwide Windows x64 releases 0.1.1-rc.1, 0.1.1-rc.2 and 0.1.1 using this configuration. No finding of infringement, exemption or worldwide clearance follows from that decision. No applicable restriction can be overridden by this approval. A changed implementation or distribution model needs its own assessment.

Supply the matching corresponding-source archive under equivalent access with every binary. Keep the GPL, notices, SBOM, component texts, modifications, interfaces and build and installation instructions. Retain the package and matching source together for each published version. The protected release workflow binds approval to an exact revision and checksums. The broader development binaries remain excluded.

Koma contributors modified FFmpeg on 2026-12-28. Koma additions are GPL-3.0-only. Preserve upstream licenses, notices and modification dates. Supply the complete matched source kit with each binary under [GPL sections 5 and 6](https://www.gnu.org/licenses/gpl-3.0.en.html). No Microsoft or GPU driver codecs are copied into the package. The decoder adapters do not request [field-of-use restricted transforms](https://learn.microsoft.com/en-us/windows/win32/medfound/field-of-use-restrictions). The earlier full-feature reference inventory is historical.

The narrowed [configuration](WINDOWS_CODECS.md) removes independent AVC, HEVC and AAC software implementations from the runtime, including export input and Rust AAC. It retains bitstream parsing, remux, system API calls and driver encoder wrappers. This resolves the specific self-built OpenH264 binary issue. It does not confer any codec patent grant. For the actual free worldwide download, the focused question is whether distributing the parsers and callers of separately installed codecs, including encoding through MF or NVENC, separately constitutes supplying a covered codec product in territories with applicable claims. Compare [AVC](https://www.via-la.com/licensing-programs/avc-h-264/), [AAC](https://www.via-la.com/licensing-programs/aac/) and [HEVC](https://accessadvance.com/topic-what-do-we-license/). These program descriptions do not establish a universal fee or exemption. No additional end-user restriction is appended to the GPL. No paid component is authorized.
