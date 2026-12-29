# Installing Koma for Windows

Use the [official releases](https://github.com/Mai-kun/Koma/releases) for Windows releases. Choose the x64 setup for per-user installation. Use the portable archive for no-install operation. Use only a release whose installer has verified provenance. See the [system codec matrix](WINDOWS_CODECS.md) for per-format prerequisites.

Koma uses the Cargo package version, identifier org.koma.Koma and the existing profile directories. The build target remains media-player. User-facing binaries are Koma.exe and koma. Local packages are unsigned and intended only for internal verification. See [Wave 07 results](WAVE-07.md), [licensing](LICENSE_REVIEW.md), [updates](UPDATES.md) and [draft release controls](RELEASING.md).

## Windows x64

1. Download the x64 setup from [GitHub Releases](https://github.com/Mai-kun/Koma/releases). See the [verification record](TESTING.md#windows-release-gates). No Authenticode signature is provided. Respect any Windows security restrictions.
2. For 0.1.2, setup follows your Windows theme and uses Russian or English. Use the controls at the top to switch. A new interactive installation selects Images, Audio, Video and opening Windows Default Apps. Clear any you do not want. Advanced settings shows the per-user folder and can open Koma settings on first launch. To choose defaults, use the installer option or press C in Koma, open General (Общие) and click Приложения по умолчанию в Windows. Confirm the desired file types in Windows.
3. Scroll to Обновления Koma in General. Fresh installations use Автоустановка при выходе. Existing users can keep this setting, choose notifications only or use manual checks. Leave Koma open for the check and download. Close normally after saving work and finishing exports. Reopen to check the version.

Use Windows 10 build 19041 or newer as the intended baseline, with the x64 Visual C++ v14 runtime, .NET Framework 4.8, a compatible OpenGL driver. The minimum OS is a packaging policy, not a tested minimum. Windows system components and redistributables must be supplied by a trusted platform or vendor installation. Do not copy DLLs from another PC.

- For an installed profile, run setup as the user, with all Koma windows closed. It targets LocalAppData/Programs/Koma and creates a Start Menu shortcut. Desktop and file type groups are selectable. Setup can launch Koma Settings to choose an update policy. For fresh profiles setup enables automatic checks, downloads and installation on normal exit. Existing preferences take precedence.
- For portable use, extract the complete ZIP into a new trusted local directory. Run Koma.exe. It has no installation registration. Portable refers to installation only. Both variants use the same [profile](CONFIGURATION.md). Keep personal files outside the installation.
- Choose Images, Audio and Video independently. Each selected router extension gets a separate ProgID, Open With and a per-user RegisteredApplications capability. Explorer association verbs quote one file per invocation. Koma accepts multiple file arguments in a single launch. Extension recognition cannot guarantee decoding a particular stream. The installer and the General settings action can open [Windows Default Apps](https://learn.microsoft.com/en-us/windows/apps/develop/launch/launch-default-apps-settings). Select Koma and confirm your preferences in Windows. If the direct link is unavailable, find Koma under Apps → Default apps. Rerun setup to add groups. Upgrades preserve existing selections. Setup never changes UserChoice.
- Remove via Installed Apps or Uninstall.exe. Setup verifies ownership before removing package files and matching shell entries. Modified installations may require restoring original files first. The profile and media remain. A small temporary removal executable may remain outside the installation after self-removal.
- Use Settings for update checks. Installation requires the installed variant. With no trusted release channel the check fails closed. Keep using the current working package. Never bypass Windows reputation controls.

The portable ZIP contains the MSVC Rust executable, the private playback DLL closure, the update helper, extension list, notices, license inventory, CycloneDX SBOM, build record and manifest. The controlled full-feature reference bundles FFmpeg and FFprobe under tools/ with their own DLLs. Legacy development packages may lack tools. Check bundled_cli in BUILD-INFO.json. The new OpenGL renderer requires no Vulkan loader. Legacy builds can still require it. See [distribution choices](WINDOWS_CODECS.md). The [export guide](VIDEO_EXPORT.md) describes discovery and restrictions.

## Rebuild and verify

### File types and defaults

In the installed app press **C**, then choose **Общие → Форматы файлов**. Expand Images, Audio or Video, or search for an extension such as `mp4`. Check the formats you want Koma to handle. **Применить и восстановить** saves the selection and repairs missing owned entries. Choose **Приложения по умолчанию в Windows** and confirm Koma for each desired extension. If Windows opens the general list, find Koma or search for the extension there. Return to Koma to refresh the current handler. Unknown means Windows did not return a reliable identity.

Windows controls the [default application choice](https://learn.microsoft.com/en-us/windows/apps/develop/windows-integration/default-apps-platform). Koma requests the [per-user settings page](https://learn.microsoft.com/en-us/windows/apps/develop/launch/launch-default-apps-settings) for org.koma.Koma. A checked box describes registration intent. Windows can still open the file in another app. To stop using Koma, choose another default in Windows and apply your unchecked selection again. Koma retains a working registration when removing it might break the current default.

Upgrades retain individual selections. Newly listed types can be selected in General. Portable copies cannot register themselves. See [format limits](FORMATS.md).

### Candidate assembly

Use the staged MSVC prefix and the exact locked release from [BUILDING.md](../BUILDING.md). Use a clean production checkout, retain the build log and hash of the release executable and run in PowerShell 7 from the repository root. The orchestrator calls BuildMgr for each local compiler and packaging stage. Do not nest it. A fresh output is required.

```powershell
. ./scripts/enter_msvc.ps1 target/controlled/prefix
$env:KOMA_HOME = "$PWD/target/isolated-candidate-home"
$revision = git rev-parse HEAD
./scripts/candidate.ps1 -Revision $revision -Prefix target/controlled/prefix -Out target/candidate
$mgr = "$env:LOCALAPPDATA/BuildMgr/buildmgr.exe"
& $mgr run --agent codex python -B scripts/corresponding_source.py target/candidate/koma-source.zip target/controlled/prefix target/candidate/pe.json --commit $revision
```

The PE audit resolves direct and delay imports, checks x64 and compares DLLs with hashed source archives. Verify the matched modules of a live process too. The builder checks file hashes and license references and rereads the ZIP. Setup embeds this same archive and a separate removal executable. Inspect BUILD-INFO.json and MANIFEST.sha256 after extraction. Revision metadata is only reliable when the build came from this checkout. The workflow does not attest a reused developer binary.

Test the installer without touching real shell registration using `python -B packaging/windows/tests/lifecycle.py SETUP_EXE FRESH_SCRATCH_DIR`. This checks the actual extracted file set, rollback, profile sentinels, refusal to delete unknown files and removal. For controlled integration, use a fresh Windows account or VM with no toolchain, verify real shortcut and default selection through Windows, then upgrade and uninstall. A sanitized PATH on a development machine cannot establish that gate.

## Linux x86_64

Use [native recipes](../packaging/linux/README.md) to stage a single-file desktop entry, icon, documentation and application. The Arch template requires a revision and a source hash. The Debian recipe derives dependencies from the actual ELF and declares runtime-loaded desktop libraries separately. Use the desktop environment’s Open With or preferred applications controls to select defaults explicitly. A session bus is needed for MPRIS. Missing optional tools do not require a background service. WSLg and XWayland observations cover only those environments. No macOS, ARM, universal glibc or AppImage support is claimed.

## Everyday Windows use

Once a release has cleared review, obtain the x64 setup from the Mai-kun/Koma release page and follow the [first-install authenticity procedure](RELEASING.md). Respect Windows security warnings. Setup checks Windows build, .NET release, the system VC runtime and graphics loaders. On failure use Windows Update, the [Microsoft runtime](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist) or the signed driver from the graphics vendor. A successful loader check cannot guarantee a working GL context.

Select Images, Audio or Video during installation. Choose the option to open Windows Settings, or open Koma Settings with C and use the default application button under General. Select Koma in Windows Default Apps and confirm the extensions. If the deep link opens the list, search for Koma. A portable copy cannot register itself. Use O or drop a local file to open media.

Open the Updates category in Settings. New installations automatically download authenticated updates and install on exit. For an existing profile choose **Автоустановка при выходе** to enable this policy. Select **Только уведомлять** for notification only or **Вручную** to disable automatic checks. Use the update check button to retry. Save edits and let exports finish before closing. Choose **Обновить и перезапустить** for one automatic relaunch, or launch normally after an ordinary exit update. Help and license links appear under About. Remove through Windows Installed Apps to retain your profile.

### Before opening a downloaded installer

Only use a cleared release on the official Mai-kun/Koma repository. Check the exact filename and version against the [verified release record](RELEASING.md#installer-provenance). The release team must verify each installer independently. Ordinary recipients do not need a developer tool, login or key. An installer without Authenticode may trigger SmartScreen warnings or be blocked by Smart App Control. Respect the decision and stop if Windows blocks or warns. Never disable protection.

### 0.1.5 file types and runtime scope

Use the [format inventory](FORMATS.md) for codec limits. General and the file type manager use the [Default Apps protocol](https://learn.microsoft.com/en-us/windows/apps/develop/launch/launch-default-apps-settings). The registered per-user name is `org.koma.Koma`. The app requests the general page on older systems or when registration is missing. Return to Koma to refresh the effective handler. Only the [Windows consent interface](https://learn.microsoft.com/en-us/windows/apps/develop/windows-integration/default-apps-platform) changes default choices.

The supplemental still and animation paths use the existing image-rs dependency with explicit features and Windows Imaging Component. The installer does not include or install system imaging extensions. The new music and video paths rely on the same controlled native profile. Compare the Cargo graph, exact source archives, notices, both native registries and PE imports before release. Decoder availability and distribution approval remain separate checks.

## System codec candidates

Require codec_profile system in the runtime section of BUILD-INFO.json. Use the matching bundled tools and their private DLLs. The [Windows codec matrix](WINDOWS_CODECS.md) supersedes reference-build codec lists. Select Images, Audio and Video as desired during installation. In Koma Settings choose Make Koma the default application, then confirm the desired associations in Windows Default Apps. Registration does not guarantee every profile inside a container will play. Uninstall through Installed Apps to remove Koma-owned registrations and retain your profile.
