# Dot-source on a fresh Windows 2022 GitHub runner with Python 3.14.
# Local MSVC development and BuildMgr admission are described in BUILDING.md.
#Requires -Version 7.4
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
if ($env:GITHUB_ACTIONS -ne 'true' -or !$IsWindows) { throw 'Windows Actions runners only' }
$env:KOMA_HOME = Join-Path $env:RUNNER_TEMP 'koma-ci-home'
$env:RUSTUP_TOOLCHAIN = '1.100.1'
rustup toolchain install $env:RUSTUP_TOOLCHAIN --profile minimal --component rustfmt,clippy

$prefix = Join-Path $PWD 'target/msvc'
if (Test-Path -LiteralPath $prefix) { throw 'Native prefix must start empty' }
$scratch = (New-Item -ItemType Directory -Path "$env:RUNNER_TEMP/koma-native").FullName

# SHA-256 from the LLVM.LLVM 18.1.8 x64 manifest in microsoft/winget-pkgs.
# Extract only Clang builtin headers. Never run this installer.
$llvm = Join-Path $scratch 'llvm.exe'
Invoke-WebRequest -Uri 'https://github.com/llvm/llvm-project/releases/download/llvmorg-18.1.8/LLVM-18.1.8-win64.exe' -OutFile $llvm
if ((Get-FileHash -LiteralPath $llvm).Hash -ne '94AF030060D88CC17E9F00EF1663EBDC1126B35E16BEBDFA1E807984B70ABD8F') {
    throw 'LLVM archive hash mismatch'
}
& 7z.exe x $llvm "-o$scratch" 'lib\clang\18\include\*' -r -y

./scripts/build_controlled.ps1 -ProfileName system -Prefix $prefix -ClangHeaders "$scratch/lib/clang/18/include"
. ./scripts/enter_msvc.ps1 $prefix

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC x64 tools missing' }
$vc = Get-ChildItem "$vs/VC/Tools/MSVC" -Directory | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
# Hosted runners expose a second LLVM. Bindgen can append its resource
# directory after our pinned headers, so include_next reaches a guarded
# wrapper instead of the MSVC definitions of uint8_t and va_list.
$vcInclude = (Join-Path $vc.FullName 'include').Replace('\','/')
foreach ($header in 'stdint.h','stdarg.h') {
    if (!(Test-Path -LiteralPath "$vcInclude/$header")) { throw "Missing MSVC header $header" }
}
$env:BINDGEN_EXTRA_CLANG_ARGS = '-isystem "' + $vcInclude + '" ' + $env:BINDGEN_EXTRA_CLANG_ARGS
cargo fmt --all -- --check
$features = @('--no-default-features','--features','windows-system-codecs')
cargo check --locked --all-targets @features
cargo test --locked @features
cargo clippy --locked --all-targets @features -- -D warnings
python -B -m unittest discover -s scripts
. ./scripts/release_paths.ps1
cargo build --locked --release @features
Get-FileHash -LiteralPath target/release/media-player.exe
