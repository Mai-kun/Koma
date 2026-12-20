# Dot-source in the PowerShell session that will run Cargo or the desktop app.
param([Parameter(Mandatory)][string]$Prefix)

$root = (Resolve-Path -LiteralPath $Prefix -ErrorAction Stop).Path
foreach ($file in @(
    'libclang.dll', 'clang-headers/stddef.h',
    'ffmpeg/include/libavcodec/avcodec.h', 'ffmpeg/lib/avcodec.lib',
    'ffmpeg/bin/avfilter-11.dll', 'ffmpeg/bin/avdevice-62.dll', 'ucrt64/bin/zlib1.dll',
    'ffmpeg/bin/avcodec-62.dll', 'ffmpeg/bin/avformat-62.dll',
    'ffmpeg/bin/avutil-60.dll', 'ffmpeg/bin/swresample-6.dll', 'ffmpeg/bin/swscale-9.dll',
    'ucrt64/include/libplacebo/config.h', 'ucrt64/include/ass/ass.h',
    'ucrt64/bin/libplacebo-387.dll', 'ucrt64/bin/libass-9.dll',
    'ucrt64/lib/placebo.lib', 'ucrt64/lib/ass.lib'
)) {
    if (-not (Test-Path -LiteralPath (Join-Path $root $file) -PathType Leaf)) {
        throw "Missing $file under $root. Follow the MSVC setup and import library steps in BUILDING.md."
    }
}

$env:LIBCLANG_PATH = $root
$env:FFMPEG_DIR = Join-Path $root 'ffmpeg'
$env:LIBPLACEBO_DIR = Join-Path $root 'ucrt64'
$env:LIBASS_DIR = $env:LIBPLACEBO_DIR
$env:LIBASS_STATIC = $null
$env:LIBPLACEBO_STATIC = $null
$env:FFMPEG_STATIC = $null
$headers = "$root/clang-headers".Replace('\', '/')
$env:BINDGEN_EXTRA_CLANG_ARGS = '-isystem "' + $headers + '"'
$bins = @("$root\ffmpeg\bin", "$root\ucrt64\bin")
$env:PATH = ($bins + ($env:PATH.Split(';') | Where-Object { $_ -notin $bins })) -join ';'
