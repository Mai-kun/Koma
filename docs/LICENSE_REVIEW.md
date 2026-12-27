# Distribution licensing review

**Public distribution is blocked.** This is an engineering inventory for internal evaluation. No project license, distribution permission, patent clearance or signing decision follows from a successful build. Do not send binaries or sources outside the authorized review scope.

## Decisions for the owner

1. Establish ownership of the application, embedded art, translations and contributions. Choose Koma's own terms, for example a compatible open-source model or proprietary terms after review. Neither a root license nor a Cargo license has been selected.
2. Select a Slint route and approve its conditions. Slint 1.18.1 declares GPL-3.0-only, LicenseRef-Slint-Royalty-free-2.0 or LicenseRef-Slint-Software-3.0. Its packaged software license text says 3.0.5. Assess GPL source and compatibility requirements, verify any applicable commercial grant, or evaluate the [royalty-free application license](https://github.com/slint-ui/slint/blob/master/LICENSES/LicenseRef-Slint-Royalty-free-2.0.md). That route requires the specified accessible AboutSlint widget or public badge placement. A text notice alone does not establish attribution. The exact locked crate includes all three texts.
3. Review the intended countries, codecs and distribution channel with qualified counsel. Approve an exact corresponding-source and attribution process for the selected artifacts before any release. Document who supplies the sources, how recipients find them, how long they remain available and how replacements are tested.

## Reproduce the Windows inventory

After a locked release build and PE verification, run from the repository root with Python 3.14 or newer. Supply the original package cache with `--cache` if it is outside `PREFIX/packages`.

```text
python -B scripts/notices.py OUT PREFIX PE_JSON
```

Use a fresh output directory and the actual runtime inventory. The collector reads Cargo metadata and the normal and build graphs offline. It excludes inactive Cargo features, dev-only crates and unrelated targets. A crate reachable both ways counts in the runtime graph. This classifies possible linked inputs without claiming that every function survives optimization. Registry SHA-256 values come from Cargo.lock. Winit comes from the source archive. DLL hashes identify the binaries. The separate PE inventory records verified input archives and their digests.

The CycloneDX 1.5 component list in `sbom.json` records upstream declarations, source locations and roles. `THIRD-PARTY-NOTICES.txt` maps each component to deduplicated texts in `licenses/`. The text filenames are their SHA-256 values. Retain the notices verbatim, including contributor credits. This inventory covers the active Windows target, not a Linux binary, the operating system, compiler internals or every statically embedded subcomponent. Inventory each Linux build separately against its resolved Cargo graph and installed distribution packages.

Inspect every `REVIEW REQUIRED` entry. Some crates omit notices from their root, including members of the Lofty and Lyon workspaces. Obtain exact upstream texts and authorship records for their locked versions. Inspect nested resources, build-generated code, Rust standard library, compiler runtimes and bundled third-party sources independently. Verify source checksums against the lock. A generic SPDX name cannot replace required copyright notices.

## Material obligations and unresolved provenance

- Symphonia crates declare MPL-2.0. Identify the covered files, supply corresponding source including any modifications, and inform recipients how to obtain it. See [MPL section 3](https://www.mozilla.org/en-US/MPL/2.0/).
- Vendored Winit 0.30.13 includes the native Wayland drag-and-drop modification. Preserve the [Apache 2.0](https://www.apache.org/licenses/LICENSE-2.0) text, relevant notices and modification markings. Compare against the unmodified upstream crate and verify notices in changed files before shipment.
- The pinned FFmpeg shared build reports `n8.1.4-43-gfc652537fd-20261219`. In the staged shell inspect `ffmpeg -version` and `ffmpeg -hide_banner -L`. The checked build has `--enable-version3` and `--enable-shared`, neither GPL nor nonfree enabled, and x264/x265 disabled. It reports LGPL v3 or later and supplies LGPL v3 text. Do not apply this classification to different builds. Keep the corresponding GPL text alongside it. Match exact sources, downstream patches, configuration and linked dependencies to the binaries. Review library replacement, debugging and reverse-engineering rights, and verify any source delivery or written offer against the actual license and method of distribution. See [FFmpeg's checklist](https://ffmpeg.org/legal.html).
- The build enables libraries including OpenH264, Kvazaar, libaom, SVT-AV1 and libvpx. A DLL import walk misses code linked into a library. Review the build provider's full source and dependency manifest, notices and codec permissions. Do not assume [Cisco's binary terms](https://www.openh264.org/BINARY_LICENSE.txt) cover a third-party build. Omitting the optional FFmpeg and FFprobe executables leaves the playback DLL review outstanding. Reassess any future CLI bundle independently.
- MSYS2 UCRT64 archives supply package declarations and license files. The libplacebo 7.387.0 header specifies LGPL 2.1 or later. Check its source and relinking conditions as well as those of GLib, FriBidi and other copyleft inputs. The libass 0.17.5 package declares ISC and omits the usual license directory. The collector preserves both public header notices. Obtain the complete upstream notices for this version before shipment.
- Review FreeType's alternatives, custom terms for fontconfig, libpng and bzip2, package-wide declarations for gettext and lcms2, and the precise GCC runtime exception for libgcc and libstdc++. Resolve the terms per distributed file. Review Windows SDK and compiler runtime redistribution requirements separately. Do not copy Windows system DLLs.
- Inspect all embedded SVGs under `ui/icons` and the package icon for provenance and attribution. No standalone application font assets were identified in the initial tracked tree. System font lookup, font libraries, subtitle attachments and any embedded toolkit resources require separate checks. Do not bundle arbitrary fonts from the workstation.

Recheck the inventory when Cargo features, the lock, native archives, icons, toolchains or installer payload change. A manifest hash verifies file identity only. Open licensing questions and missing source materials remain release gates.
