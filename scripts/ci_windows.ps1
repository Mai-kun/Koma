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

# Headless hosts can lack vulkan-1.dll imported by libplacebo. Keep the
# loader outside the shipping prefix. No GPU or presentation is tested here.
if (!(Test-Path -LiteralPath "$env:SystemRoot\System32\vulkan-1.dll")) {
    @'
from pathlib import Path
import sys, tarfile
sys.path.insert(0, "scripts")
from setup_msvc import package, store
root = Path(sys.argv[1])
loader = package(root, "https://repo.msys2.org/mingw/ucrt64/mingw-w64-ucrt-x86_64-vulkan-loader-1~1.4.370.0-1-any.pkg.tar.zst",
                 "da83d84bfc81bc2399eb5e0b7f3db3a83a713f6cd079738dd2e2c3d14a771393")
with tarfile.open(loader, "r:zst") as archive:
    store(root, "loader/vulkan-1.dll", archive.extractfile("ucrt64/bin/vulkan-1.dll").read())
'@ | python -B - $scratch
    $env:PATH = "$scratch\loader;$env:PATH"
}
# CPython restricts DLL resolution for ctypes, including the setup load probe.
@'
import os, runpy, sys
from pathlib import Path
loader = Path(sys.argv.pop(1))
if loader.exists():
    handle = os.add_dll_directory(str(loader))
runpy.run_path("scripts/setup_msvc.py", run_name="__main__")
'@ | python -B - "$scratch/loader" $prefix --clang-headers "$scratch/lib/clang/18/include"
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC x64 tools missing' }
$vc = Get-ChildItem "$vs/VC/Tools/MSVC" -Directory | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
$libExe = Join-Path $vc.FullName 'bin/Hostx64/x64/lib.exe'
foreach ($name in 'placebo','ass') {
    & $libExe /nologo /machine:x64 "/def:$prefix\ucrt64\lib\$name.def" "/out:$prefix\ucrt64\lib\$name.lib"
}
. ./scripts/enter_msvc.ps1 $prefix
# Hosted runners expose a second LLVM. Bindgen can append its resource
# directory after our pinned headers, so include_next reaches a guarded
# wrapper instead of the MSVC definitions of uint8_t and va_list.
$vcInclude = (Join-Path $vc.FullName 'include').Replace('\','/')
foreach ($header in 'stdint.h','stdarg.h') {
    if (!(Test-Path -LiteralPath "$vcInclude/$header")) { throw "Missing MSVC header $header" }
}
$env:BINDGEN_EXTRA_CLANG_ARGS = '-isystem "' + $vcInclude + '" ' + $env:BINDGEN_EXTRA_CLANG_ARGS
cargo fmt --all -- --check
cargo check --locked --all-targets
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
python -B -m unittest discover -s scripts
. ./scripts/release_paths.ps1
cargo build --locked --release
Get-FileHash -LiteralPath target/release/media-player.exe
