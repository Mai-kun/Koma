# scripts/build_windows_deps.ps1
#
# Сборка статических зависимостей Koma под Windows (MSYS2/MinGW):
#   1. Урезанный статический FFmpeg (--disable-everything + только нужные
#      демультиплексоры/декодеры/парсеры, swresample, d3d11va-hwaccels;
#      БЕЗ энкодеров libx264/libx265/svtav1, мультиплексоров, устройств).
#   2. Статический libplacebo (только OpenGL-бэкенд, без vulkan/glslang).
#   3. Статический libass (DirectWrite-провайдер шрифтов, без fontconfig).
#
# Результат кладётся в -Prefix (по умолчанию <repo>\.native\prefix):
#   <Prefix>\include\...   — заголовки для bindgen (build.rs)
#   <Prefix>\lib\*.a       — статические библиотеки для линковки
#
# После сборки выполните в PowerShell (переменные печатает этот скрипт):
#   $env:FFMPEG_DIR        = "<Prefix>"
#   $env:LIBPLACEBO_DIR    = "<Prefix>"
#   $env:LIBASS_DIR        = "<Prefix>"
#   $env:LIBPLACEBO_STATIC = "1"
#   $env:LIBASS_STATIC     = "1"
#   cargo build --release --target x86_64-pc-windows-gnu
#
# Требуется MSYS2 (https://www.msys2.org/) в -Msys2Root (по умолчанию C:\msys64).

param(
    # Корень MSYS2 (с пакетами mingw-w64-x86_64-*)
    [string]$Msys2Root = "C:\msys64",
    # Куда складывать исходники (.native\src) и результат (.native\prefix)
    [string]$Workspace = (Join-Path $PSScriptRoot "..\.native"),
    [string]$Prefix = "",
    # Пропустить уже собранные компоненты (повторный запуск)
    [switch]$SkipFfmpeg,
    [switch]$SkipPlacebo,
    [switch]$SkipAss,
    # Версии исходников
    [string]$FfmpegVersion = "7.1.1",
    [string]$PlaceboVersion = "7.351.0",
    [string]$LibassVersion = "0.17.3"
)

$ErrorActionPreference = "Stop"

if (-not $Prefix) { $Prefix = Join-Path $Workspace "prefix" }
$SrcDir = Join-Path $Workspace "src"
$Msys2Bash = Join-Path $Msys2Root "usr\bin\bash.exe"

if (-not (Test-Path $Msys2Bash)) {
    throw "MSYS2 не найден в '$Msys2Root' (ожидался $Msys2Bash). Укажите -Msys2Root."
}

New-Item -ItemType Directory -Force -Path $SrcDir, $Prefix | Out-Null
# MSYS2 не понимает Windows-пути: конвертируем в /c/...
$PrefixM = ($Prefix -replace '^([A-Za-z]):', '/$1' -replace '\\', '/').ToLower()
$SrcM = ($SrcDir -replace '^([A-Za-z]):', '/$1' -replace '\\', '/').ToLower()

function Invoke-Bash([string]$Script) {
    & $Msys2Bash -lc $Script
    if ($LASTEXITCODE -ne 0) { throw "Ошибка в bash-шаге (код $LASTEXITCODE): $Script" }
}

Write-Host "==> Префикс: $Prefix" -ForegroundColor Cyan

# --- 0. Pacman-зависимости сборки ---
Write-Host "==> Шаг 0: pacman-пакеты (toolchain, meson, ninja, nasm, freetype/harfbuzz/fribidi)" -ForegroundColor Cyan
Invoke-Bash "pacman -Sy --noconfirm --needed \
    mingw-w64-x86_64-toolchain mingw-w64-x86_64-meson mingw-w64-x86_64-ninja \
    mingw-w64-x86_64-nasm mingw-w64-x86_64-pkgconf make git \
    mingw-w64-x86_64-freetype mingw-w64-x86_64-harfbuzz mingw-w64-x86_64-fribidi"

# --- 1. FFmpeg (статический, урезанный) ---
if ($SkipFfmpeg) {
    Write-Host "==> Шаг 1: FFmpeg пропущен (-SkipFfmpeg)" -ForegroundColor Yellow
} else {
    Write-Host "==> Шаг 1: FFmpeg $FfmpegVersion (статический, --disable-everything)" -ForegroundColor Cyan
    Invoke-Bash @"
set -euo pipefail
cd '$SrcM'
if [ ! -d ffmpeg-$FfmpegVersion ]; then
    curl -L -o ffmpeg.tar.xz "https://ffmpeg.org/releases/ffmpeg-$FfmpegVersion.tar.xz"
    tar -xf ffmpeg.tar.xz
fi
cd ffmpeg-$FfmpegVersion
./configure --prefix='$PrefixM' \
    --enable-static --disable-shared --disable-debug --disable-doc \
    --disable-programs --disable-network --disable-autodetect \
    --disable-everything \
    --enable-swresample --enable-swscale \
    --enable-protocol=file \
    --enable-demuxer=mov,matroska,webm,avi,mpegts,flv,ogg,asf,mp3,aac,flac,wav,h264,hevc \
    --enable-decoder=h264,hevc,vp8,vp9,av1,mpeg2video,mpeg4,mjpeg,aac,ac3,eac3,opus,vorbis,flac,mp3,mp2,dts,truehd,pcm_s16le,pcm_f32le \
    --enable-parser=h264,hevc,aac,opus,vorbis,vp9,av1,dts,ac3,mpegaudio,mpeg4video \
    --enable-hwaccel=h264_d3d11va,hevc_d3d11va,vp9_d3d11va,av1_d3d11va,mpeg2_d3d11va,mpeg4_d3d11va,vc1_d3d11va \
    --disable-encoders --disable-muxers --disable-devices --disable-filters --disable-postproc
make -j"`$(nproc)" install
"@
}

# --- 2. libplacebo (статический, только OpenGL) ---
if ($SkipPlacebo) {
    Write-Host "==> Шаг 2: libplacebo пропущен (-SkipPlacebo)" -ForegroundColor Yellow
} else {
    Write-Host "==> Шаг 2: libplacebo $PlaceboVersion (статический, OpenGL-only)" -ForegroundColor Cyan
    Invoke-Bash @"
set -euo pipefail
cd '$SrcM'
if [ ! -d libplacebo-$PlaceboVersion ]; then
    curl -L -o placebo.tar.gz "https://code.videolan.org/videolan/libplacebo/-/archive/v$PlaceboVersion/libplacebo-v$PlaceboVersion.tar.gz"
    tar -xf placebo.tar.gz
    mv libplacebo-v$PlaceboVersion libplacebo-$PlaceboVersion
fi
cd libplacebo-$PlaceboVersion
meson setup build --prefix='$PrefixM' \
    --default-library=static --buildtype=release \
    -Dopengl=enabled -Dvulkan=disabled -Dglslang=disabled -Dd3d11=disabled \
    -Dlibdovi=disabled -Dtests=false -Ddemos=false
ninja -C build install
"@
}

# --- 3. libass (статический, DirectWrite) ---
if ($SkipAss) {
    Write-Host "==> Шаг 3: libass пропущен (-SkipAss)" -ForegroundColor Yellow
} else {
    Write-Host "==> Шаг 3: libass $LibassVersion (статический, DirectWrite)" -ForegroundColor Cyan
    Invoke-Bash @"
set -euo pipefail
cd '$SrcM'
if [ ! -d libass-$LibassVersion ]; then
    curl -L -o libass.tar.xz "https://github.com/libass/libass/archive/refs/tags/$LibassVersion.tar.gz"
    tar -xf libass.tar.xz
fi
cd libass-$LibassVersion
meson setup build --prefix='$PrefixM' \
    --default-library=static --buildtype=release \
    -Dharfbuzz=enabled -Dfribidi=enabled -Dfreetype=enabled \
    -Dfontconfig=disabled -Ddirectwrite=enabled -Dcoretext=disabled \
    -Dtests=false -Dcompare-against=false -Dprofile=false
ninja -C build install
"@
}

# --- Готово: переменные окружения для cargo ---
Write-Host ""
Write-Host "==> Сборка зависимостей завершена: $Prefix" -ForegroundColor Green
Write-Host ""
Write-Host "# Выполните в PowerShell перед cargo build:" -ForegroundColor Green
Write-Host "`$env:FFMPEG_DIR        = `"$Prefix`""
Write-Host "`$env:LIBPLACEBO_DIR    = `"$Prefix`""
Write-Host "`$env:LIBASS_DIR        = `"$Prefix`""
Write-Host "`$env:LIBPLACEBO_STATIC = `"1`""
Write-Host "`$env:LIBASS_STATIC     = `"1`""
Write-Host "# опционально, полностью автономный exe (статический CRT):"
Write-Host "`$env:RUSTFLAGS         = `"-C target-feature=+crt-static`""
Write-Host "cargo build --release --target x86_64-pc-windows-gnu"
