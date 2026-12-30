# Advanced Export 0.1.11 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add explicit independent multi-audio and subtitle export with a readable manual workflow and verified narrow HDR10 if supported.

**Architecture:** Canonical bounded ordered request and prepared stream plan; exact external inputs and per-output mapping after all inputs. Reuse existing export/cancellation/publication; HDR distinct strict capability and verification.

**Tech Stack:** Rust, controlled FFmpeg/ffprobe, Slint, existing native encoder paths.

**Spec:** docs/superpowers/specs/2026-12-30-advanced-export-design.md

## Global Constraints
Exact types in spec: AudioTrack/SubtitleTrack and SubtitleMode, ColorMode. Empty vectors omit, max8 per kind one burn. +/-60000ms, 64..256kbps, supported rates unchanged. Auto single active fresh defaults, Quick prior conservative limits; no implicit drop, mixing/downmix, HDR fallback or protected source change. No new dependencies, no Codex, no heavy build while other release build active. Integrate exact 0.1.10 before qualification.

## Review Focus
- Explicit order and multiple external inputs must not map wrong streams when soft+burn coexist.
- Unsupported container, incompatible metadata, missing or duplicate source, external replacement and cancel fail closed.
- Manual selection changes do not affect Auto; keyboard/narrow row UI remains understandable and not clipped.
- Source dynamic HDR cannot be excluded from stream-only metadata; exact output must preserve static bitstream metadata and real ten-bit pixels.
- New copy/transcode mode must preserve source/destination/exclusive publication and no silent track drop.

### Task 1: Canonical request, probe, copy, publication and capabilities
Own mod.rs, probe.rs, copy.rs, publication.rs, caps.rs, cases.rs only after coordination. Introduce canonical Request vectors and ColorMode, validation of exact identities and counts, preserve old copy limits, capability-check all rows and combined soft+burn, precise output verification and external revalidation. Define shared prepared contract with tasks2–4 before edits; all copies of Request initializers migrate; tests reject invalid duplicates/limit/offset/unsupported/missing. Keep pin and trust contract. No heavy tests until admission.

### Task 2: Audio plan and per-output args
Own audio.rs. Plan with explicit `input_index`, absolute stream `index`, `output_ordinal`, signed origin, language/disposition/selected row bitrate and channels; add input args before maps, map per output nth stream. Preserve existing exact timing/varispeed/padding and AAC/Opus behavior, no downmix. Return prepared metadata to shared verifier in agreed interface. Test command ordering, two external + embedded, offset+rate, no generic audio filter or silent fallback. No build.

### Task 3: Subtitle preparation and mapping
Own subtitle.rs. One immutable prepared SRT per selected row, input index for each soft, ordered per-output soft ordinal, at most one burn, existing safe basename/cwd/clock and subtitle timing. Avoid path interpolation, verify inputs and prepared stages before/after; unsupported style/bitmap reject, no drop. Tests multiple soft with one burn, offsets+rates, bounds/unsupported/duplicate. No build.

### Task 4: Transcode integration and HDR path
Own transcode.rs and coordinate prepared stream API with tasks1–3. Video map once, then audio, soft, per-branch output options only after all inputs. Retain all prepared stages for existing job verify. HDR task owns color.rs/encoder.rs/geometry.rs/grade.rs and narrow HDR validation (caps/inspection hook coordinated task1). Strict SDR unchanged. Prove real HDR only through exact controlled capability trial and selected-frame dynamic exclusion + true decoded ten-bit and static metadata; if no proof then explicit unsupported, no guessing. Tests command/order and HDR rejects. No hardware runs until admission.

### Task 5: Manual UI and Draft
Own export_ui.rs and ui/video_export.slint; coordinate public Request fields. Preserve Auto and legacy quick behavior. Visible manual ordered per-row sources, add/remove/reorder/offset/bitrate/mode, one burn, bounded, clear validation, no hidden loss across methods. Use existing themed choice. Focus tests roundtrip, Auto never inherits, incompatible Quick clearly blocked. Do not edit core player. No build.

### Task 6: Integrated qualification
Exact existing synthetic fixture oracle and command/metadata/source/cancel tests, actual native UI and output content, full test/lint gates and docs. Real capability only after qualified controlled tools. Reconcile all source from actual released 0.1.10 first, then release pipeline exact protected tag/attestation/signature/download/genuine upgrade. No false claim of HDR or style support.