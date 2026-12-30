# Multipage TIFF Implementation Plan

> **For agentic workers:** Work test-first; one writer per owned file. Do not start heavy builds until release lead admits managed job. No Codex or remote writes.

**Goal:** Read, browse, copy and export a selected TIFF page without modifying the original.
**Architecture:** Page identity in existing DecodedImage metadata and WIC selected frame; page-zero cache only; latest mailbox generation and confirmed page switch, safe image actions.
**Tech Stack:** Rust, Windows WIC, Slint, existing image pipeline. No dependencies.
**Spec:** docs/superpowers/specs/2026-12-30-tiff-pages-design.md

## Global constraints
Exact approved base e4fa5ba; separate 0.1.8 tree/target; up to 4096 pages; existing 1 GiB encoded and 256 MiB WIC raster and gallery budget; explicit unknown FileVersion rejection for further pages; no full-document decode or cache. No changes to owner files, actual library, default associations, shortcuts migration, source publication. No public release before owner acceptance. Tests on synthetics. BuildMgr --agent other one heavy stage at a time.

## Review focus
- Same-size pages with different pixels must not reuse GPU, cache, proxy or undo state.
- Files replaced during decode/fullres must not silently switch snapshots.
- Non-zero page metadata must never inherit page 0 orientation/EXIF.
- An outstanding page request cannot override a newer file open or previously confirmed page after failure.
- Save As cannot overwrite existing files or any alias to the TIFF source. Copy uses confirmed selected page only.

### 1. Indexed decoding and identity (src/render/wic.rs, image_pass.rs, media/exif.rs)
- [ ] Add failing Windows fixture tests for 3 IFDs, exact page count/selection, same geometry distinct pixels and oriented page, Gray16; out-of-range, metadata accuracy, existing page0 wrappers, bounds.
- [ ] Introduce `TiffPage { index: u32, count: u32 }` Copy Eq in ImageMeta optional `tiff_page`; `DecodedImage::page_index() -> u32`, `is_multipage_tiff() -> bool`; `decode_image_file_page(path: &Path,index:u32) -> anyhow::Result<DecodedImage>` plus unchanged page0 wrapper; page-aware proxy/full reload if required. WIC index+count (validate TIFF only, HEIF stays single), selected-frame orientation checked bounded, EXIF omitted for nonzero if unavailable. `same_pixels`, GPU upload key, fullres checks include index; file revision check before/after. Do not touch unrelated callsites. Preserve single-page and non-Windows behavior.
- [ ] Run focused tests upon admission, fmt; report exact evidence and explicit limits. Stage only owned reviewed files after lead approval.

### 2. Mailbox/cache (src/image_mailbox.rs, src/gallery.rs)
- [ ] Pin path-only cache behavior test rejecting nonzero and preserving byte and entry caps; existing first-page APIs unchanged.
- [ ] Add `ImageMailbox::submit_page(path: PathBuf, index: u32, expected: FileVersion)` (existing submit remains page 0). Latest generation, verify expected exact version before/after decode and reject stale; use Task 1 page decoder. No nonzero prefetch or insertion, page navigation misses/does not touch cache. Test request supersession and invalidation. Do not create another decoder worker.

### 3. UI controls (ui/main.slint, ui/image_tools.slint)
- [ ] Define root properties `tiff-page-index: int` (zero-based), `tiff-page-count: int` (0 hidden, >1 visible), `tiff-page-busy: bool`, callback `tiff-page-step(int)`. Use existing Design tokens and toolbar action buttons; compact previous/count/next strip, RU/EN through existing translations, buttons disabled at limits/busy. No default shortcuts; normal file navigation unchanged. No overflow or overlap in narrow viewport. UI properties are output from Rust only. Communicate exact API to main integrator.

### 4. Integrate and guard actions (src/main.rs, image_editor.rs, inspector/info only if necessary)
- [ ] Consume page identity, add single pending request tracked by generation/expected path/file version/page. Use existing LeaveImage gate and explicit page target; confirmed UI page changes only on valid successful decode. Fail restores confirmed page; file change cancels pending, current image/history/gallery semantics stay file-based. Delayed proxy fullres worker must carry page+generation+version. No new page count on failed decode. Prevent unexpected editing/overwrite/rename/delete/multipage batch actions from UI and keyboard; allow safe Copy and new Save As of selected page with page-number suggestion, exclusive publication and no source mutation. Check central action guards and callbacks rather than only visual disablement. Ordinary files unchanged.
- [ ] Verify on isolated fixture through actual application: p0/p1/p2/p0, rapid other-file switch, bounds busy, selected page data, original digest, failed page restore, source replacement, single TIFF/PNG, normal and scaled UI. No read claims on non-Windows.

### 5. Synthetic fixtures, acceptance, version/docs
- [ ] Generate disposable TIFF fixture set distinct equal-size pages plus orientation, Gray16, large page, malformed/out-of-range; use standard library or existing Pillow for tests only; known expected hashes/pixels and no personal data. QA captures actual app via isolated KOMA_HOME, native screenshots and HTML. Test controls and selected copy/save; original hashes unchanged. Document Windows-only, no extra format support or multipage overwrites in FORMATS/TESTING/ROADMAP. Bump Cargo and lock 0.1.8 only after integration. Lead reviews diff and runs actual build/test/Clippy + native visual; no publication until exact build user acceptance.
