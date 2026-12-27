# Wave 08 · Windows preview qualification

**Private engineering candidates only. Daily use, public distribution and stable release are blocked.** Development began at c407dcf951a67a02310d0b4249eb8c6258325312. The prior Wave 07 archive and package identities were checked locally. Twenty specialists worked on twenty assignments. No visibility change, remote tag, hosted run, push, production signature or release occurred.

## Release notes

* Windows x64 0.1.1-rc.1 (506395eb65958e958a98da703e830199f92cb200) and 0.1.1-rc.2 (1913c715deb1d95a2891cdedd9ce678b50d419b1) have distinct genuine application versions, per-user installers and portable ZIPs. RC2 remaps developer paths, offers the official Microsoft runtime page on a missing prerequisite and improves restoration of a verified predecessor after a transient sharing failure.
* The [Windows guide](DISTRIBUTION.md) covers prerequisites, opening files, setup and removal. Installed fresh profiles select Preview for RCs and Stable for stable versions, check daily, download automatically and install only on approved normal exit. Existing settings, opt-outs and the portable manual default remain. The empty window and General settings expose controls, feedback, About and notices. Video export keeps its existing limitations.
* The [updater](UPDATES.md) verifies the signed manifest and installer before replacement. Every release must meet the [publication controls](RELEASING.md). The public verifier is embedded. The private key remains in the authorized Windows account. No eligible production manifest has been signed. Do not treat either unsigned installer as an authenticated first download.

## Evidence and limits

Both Windows Cargo versions passed formatting, locked all-target checks, locked tests (417 passed, 16 ignored by default each), strict Clippy and optimized builds. The final installer-only correction reused the identical RC2 Rust executable and reran packaging and installer tests. An earlier internal RC2 at 41df51b was rejected after a failed-restart test left an intact predecessor without an active installation. Re-running setup restored it. The exact initial Windows error was not captured. The corrected package passed failed restart, transient sharing, interrupted replacement and preservation checks. Persistent locks and power loss remain limitations.

Each revision passed 31 Python tests and 77 offline helper assertions. The integrated fixture run passed 20 media, three audio and four export invocations, including independent decoding of 12 combinations. Quick, advanced, cancellation, close and input mutation were exercised. Tested Main 10 errors remained one RGB level in application and three in snapshot. Image neutral parity was exact and tested combined adjustments differed by at most two levels. SMTC session commands paused and resumed playback. Physical keys, assistive technology and complete localization remain unverified.

Windows Sandbox started without the required VC++ runtime. The prerequisite rejection was reproduced. After separately providing the verified Microsoft runtime in the guest, ordinary RC1 setup, media renders, RC2 silent replacement, shortcuts, installed version, sample registration checks, the Windows Default Apps page, opening a Unicode PNG through the Shell and self-removal passed. Preferences and fixture hashes survived. This offline guest cannot establish user confirmation, actual Explorer double-click or anonymous HTTPS upgrade. A separate local test used the real RC1 application, a lab-only helper, an ephemeral signer and the actual RC2 setup. Scheduled download and installation after normal exit passed. The unmodified helper encountered a private feed. Both are distinct from production acceptance.

## Remaining gates

| Area | Disposition |
|---|---|
| Internal Windows implementation | PASS within the tested scope. Installer prerequisites and compatible external export CLI tools remain separate. |
| Source and binary release | BLOCKED. The owner selected GPL-3.0-only for original work. Resolve [third-party obligations](LICENSE_REVIEW.md) and review historical exposure before any public transition. |
| GitHub and automatic updates | BLOCKED. The private remote retains 916 build-cache objects including 383 native binaries. A local filtered copy does not clear remote history. Require approved history disposition, independent first-install trust, protected hosted workflow and two genuinely published versions. |
| Daily use | BLOCKED. Verify anonymous installation and authenticated automatic upgrade with fresh defaults on a separate clean Windows desktop, active-work protection, preserved history, shortcuts, presets and associations, Explorer and OS consent. |
| Performance and reliability | BLOCKED for stable scope. [Controlled timing](PERFORMANCE.md) was not admitted. Keep all earlier hardware, residency, filesystem, malformed-media and extreme grading limitations. |
| Linux | Packaging recipes account for preview precedence. Native desktop installation, Wayland, X11, VA-API, hardware recovery and long-session qualification remain open. WSL evidence has separate scope. |

The historical Wave 01 through Wave 07 records remain in place. No stable version or further development wave is declared.

## Initial installer decision

The owner selected independently verified GitHub Artifact Attestations for the exact distributed installer. The [release workflow](RELEASING.md#installer-provenance) requires approved workflow and source identity, protected version tag and GitHub-hosted runner. Its prepublication checks were exercised locally. Hosted issuance, independent verification of public bytes and anonymous installation remain blocked. Neither internal candidate is attested. Authenticode is optional for the first RC. Windows warnings and blocks must be respected.
