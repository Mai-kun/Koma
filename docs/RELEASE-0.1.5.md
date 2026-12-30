# Koma 0.1.5 verification

## Release identity

[Version 0.1.5](https://github.com/Mai-kun/Koma/releases/tag/v0.1.5) uses the stable channel at `d73510dea73b11b6c0fbe40858c3882cca2104b8`. The [installer](https://github.com/Mai-kun/Koma/releases/download/v0.1.5/Koma-0.1.5-windows-x64-setup.exe) is 57,499,648 bytes. Its SHA-256 is `f703e28536912670737bc62b9024a5781571a415310fd7fa2b15d61038a1e3f5`. The [corresponding source](https://github.com/Mai-kun/Koma/releases/download/v0.1.5/Koma-0.1.5-windows-x64-source.zip) has SHA-256 `dfd79311cc68642193b5316298ec49e2caafac47ce4913d1ddf119d3120c8535`.

The [verification jobs](https://github.com/Mai-kun/Koma/actions/runs/52634959871) and [read-only rehearsal](https://github.com/Mai-kun/Koma/actions/runs/52634981184) passed on this commit. The [tag workflow](https://github.com/Mai-kun/Koma/actions/runs/52660466928) built the reviewed candidate on attempt 1. Its six-file checksum list had SHA-256 `9ed9431befe282735307deb3624bb79f10b43ce3c383fa4c03d9099351106f95`. The published list includes the detached manifest signature as a seventh digest.

## Desktop checks

* Windows system profile formatting, locked check, strict Clippy and optimized build passed. Windows ran 473 Rust tests and Ubuntu ran 462, each with 22 ignored by default. Windows passed 56 Python tests and 83 offline updater checks. Additional media cases ran separately.
* Installed 0.1.4 sent a Settings URI to Explorer. In a separate Windows guest the two 0.1.5 paths opened Default apps and Koma's registered page. The manager refreshed on focus return. Registration preference and effective Windows default are separate. [Format coverage](FORMATS.md) increased from 47 to 66 Windows extensions. The release retained the same 339 crate inputs, 36 native archives, 262 license texts and system codec boundaries.
* Independent review covered the hosted installer in both languages and themes, the installed app at four interface scales, filtered JPEG partial selection, persistence, the narrow timeline and dialog focus at EOF. All 19 installer lifecycle cases passed. The previous application remained available for rollback and downgrade was refused in the isolated installer exercise.
* VOB without the final timestamp and both FLV index variants displayed 25 frames to 960 ms and replayed from zero. The Main 10 application captures retained P010 with maximum channel error 1. GPU media capture matched the neutral and adjusted underlay samples. Animated GIF, WebP and APNG samples retained their distinct delays. The animation and music sampling checks passed on separate reruns after short observations missed a frame and an end-of-file transition. The installer presentation rerun passed after competing desktop work finished.

## Public upgrade

The [published 0.1.4 client](https://github.com/Mai-kun/Koma/releases/tag/v0.1.4) downloaded the attested installer directly from GitHub in two separate Windows Sandbox guests. Independent checks verified the installer provenance against the tag, workflow, full commit and run before signing, at draft and after publication. The original helper accepted the production RSA signature and rejected a modified signature. Anonymous downloads of all eight assets matched the signed release inputs and reviewed checksums.

| Exit path | Result |
| --- | --- |
| Update and Restart | PASS. The unsaved-image guard appeared. Cancellation retained the edit and verified download. A second attempt discarded only the synthetic edit and installed 0.1.5. One new installed process appeared, displaying version 0.1.5. No restart loop was observed. |
| Ordinary exit | PASS. The update installed silently. No setup window or automatic relaunch was observed. |

Both installations preserved the prior version for rollback, history, volume, EQ preset, shortcut binding, installed shortcuts and registration choices. FLAC, JPG, MP4, PNG and WebM remained selected, registered and effective in these guests. All other 61 entries, including the 19 additions, remained unselected and unregistered. This result is specific to the isolated Windows profiles. Windows controls default selection. After uninstall, preferences, state and the five test media files retained their hashes.

## Limits

Six short hosted application checks exited in 127–183 ms. The intermittent shutdown report was not reproduced. These samples do not qualify sustained playback performance. Gapless transitions, export of full animations, HDR transcoding, physical display changes, hardware loss and native Linux desktop qualification remain open. Native checkboxes can have low contrast on the dark General page with a light Windows theme. See the [roadmap](ROADMAP.md) and [format limits](FORMATS.md).
