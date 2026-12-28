# Сборка Koma (media-player)

Для Linux используются системные библиотеки через `pkg-config`. Для Windows x64 ниже описана локальная сборка MSVC с DLL и исторические варианты статической линковки.

Метки старта доступны при `RUST_LOG=info` (target `startup`). Для
диагностики libplacebo и libass используйте `RUST_LOG=debug` отдельно
от [замеров производительности](docs/PERFORMANCE.md).

---

## Linux (динамическая сборка, pkg-config)

### Зависимости

Arch / CachyOS:

```sh
sudo pacman -S --needed \
  rust \
  pkgconf clang meson \
  ffmpeg alsa-lib \
  libplacebo libass \
  fontconfig freetype2 harfbuzz fribidi \
  glu # libGL
```

Debian/Ubuntu (имена пакетов могут отличаться):

```sh
sudo apt install build-essential pkg-config clang libssl-dev \
  libavcodec-dev libavformat-dev libavutil-dev libswresample-dev libavfilter-dev libavdevice-dev libswscale-dev libasound2-dev \
  libplacebo-dev libass-dev libfontconfig1-dev libfreetype-dev \
  libharfbuzz-dev libfribidi-dev
```

> FFmpeg dev-пакеты нужны `ffmpeg-sys-next` (видео/фолбэк-аудио). На Linux
> линкуется системный (динамический) FFmpeg — урезание конфигурации здесь не
> требуется: бинарник всё равно компактный, общие `.so` уже есть в системе.

### Сборка

```sh
cargo build --locked --release
```

`build.rs` ищет `libplacebo`/`libass` через `pkg-config`, генерирует биндинги
bindgen (нужен `clang`) и линкует динамически (`dylib=placebo`, `dylib=ass`).

### Диалоги открытия файлов (ленивый GTK)

На Linux диалоги (`O` в HUD, шейдеры, ICC) открываются через **ленивый
dlopen** `libgtk-3.so.0` (`src/dialog/gtk.rs`) — GTK-стек не линкуется
(нет в DT_NEEDED), поэтому ~30–37 мс загрузки GTK при exec не тратятся:
библиотека грузится при первом диалоге. `libgtk-3` должен быть установлен
в системе (runtime), заголовки для сборки не нужны. На Windows/маке
используется `rfd` (IFileDialog/NSOpenPanel), dlopen не нужен.

### Проверка размера бинарника

`[profile.release]` настроен на компактность (`strip = true`, `lto = "thin"`,
`codegen-units = 1`); все тяжёлые C-библиотеки (libplacebo, libass, FFmpeg,
GTK, fontconfig) линкуются **динамически** через `pkg-config`.

```sh
ls -lh target/release/media-player
```

Ожидание по весу: Rust-статическая часть (Slint+femtovg+winit, шрифтовой
стек skrifa/harfrust, symphonia, zune-image, resvg) даёт ~20–23 МБ — это
минимум для данного стека без внешнего UI-тулкита (цифра «3–5 МБ» достижима
только для приложений с динамическим GUI-тулкитом). Выполненный трим фич:

- Slint `default-features = false` (отсечены accessibility → zbus/ksni ~4 МБ,
  software-renderer);
- на Linux GTK3 загружается через `libloading`, а `rfd` используется на других платформах;
- `zune-image` без psd/exif/serde (~0.9 МБ), с `simd`/`threads` для скорости
  декодирования.

Запуск с профилем старта:

```sh
RUST_LOG=info ./target/release/media-player photo.jpg
# в логе при успешном показе фото ищите phase="render: first media AfterRendering"
```

Для проверки VA-API при неудачном автоопределении можно указать существующий DRM render node в `KOMA_VAAPI_DEVICE` для одного запуска. Не меняйте права на устройство. Проверьте в логе фактический перенос кадра и формат. Для Mesa D3D12 в WSLg укажите `LIBVA_DRIVER_NAME=d3d12` в окружении процесса. См. [условия и ограничения проверки](docs/WAVE-01.3.md#linux-abi-hardware-and-shutdown).

---

## Controlled Windows x64 release inputs

Use a fresh short prefix without spaces, Windows x64 Python 3.14 or 3.15, Git for Windows (Bash), PowerShell 7.4+, VS 2022 C++ tools and LLVM 18 builtin headers. See scripts/ci_windows.ps1 for the hashed header archive. Run the orchestrator directly. It admits the local compilation and import-library stages individually through BuildMgr.

```powershell
./scripts/build_controlled.ps1 -Prefix target/controlled/prefix -ClangHeaders $llvm18Include
. ./scripts/enter_msvc.ps1 target/controlled/prefix
$env:KOMA_HOME = "$PWD/target/isolated-candidate-home"
$mgr = "$env:LOCALAPPDATA/BuildMgr/buildmgr.exe"
cargo fmt --all -- --check
& $mgr run --agent codex cargo check --locked --all-targets
& $mgr run --agent codex cargo test --locked
& $mgr run --agent codex cargo clippy --locked --all-targets -- -D warnings
. ./scripts/release_paths.ps1
& $mgr run --agent codex cargo build --locked --release
```

[Packaging and source delivery](docs/DISTRIBUTION.md) use this same prefix. Build scripts pin LLVM-MinGW to produce x64 UCRT shared libraries with C interfaces and use MSVC lib.exe for import libraries. The application target remains x86_64-pc-windows-msvc. Use the architecture above for candidate builds. The following Windows sections document earlier development alternatives.

## Windows x64, MSVC и динамические библиотеки

Для проверки Windows x64 используйте Rust x86_64-pc-windows-msvc, Visual Studio 2022 Build Tools (C++ x64, Windows SDK), Python 3.14+ с поддержкой zstd и встроенные заголовки Clang 18. Нужен каталог lib/clang/18/include, содержащий stddef.h. На этой машине заголовки уже были в WSL. На другой машине можно использовать соответствующий каталог LLVM 18 для Windows. Файлы остаются в локальном префиксе проекта. Не смешивайте библиотеки x64, ARM64 и MinGW .a в одной сборке MSVC.

[Манифест](scripts/msvc-packages.json) фиксирует SHA-256 для [FFmpeg 8.1.4 shared LGPL](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases/tag/autobuild-2026-12-19-13-21), [libclang 18](https://pypi.org/project/libclang/18.1.1/) и пакетов MSYS2 UCRT64, включая [libplacebo](https://packages.msys2.org/package/mingw-w64-ucrt-x86_64-libplacebo) и [libass](https://packages.msys2.org/package/mingw-w64-ucrt-x86_64-libass). Сохраните кэш packages для повторной сборки. При исчезновении архива из репозитория понадобится копия с тем же хэшем. Сценарий не вызывает pacman, vcpkg или системный установщик. Это префикс разработки. Лицензии и состав дистрибутива ещё требуют проверки.

Запустите из корня проекта в PowerShell. Задайте CLANG_HEADERS путём к каталогу выше. Вместо python можно использовать полный путь к интерпретатору. На этой рабочей станции импортные библиотеки и сборки запускает BuildMgr. На машинах без него вызывайте lib.exe и Cargo напрямую.

```powershell
$mgr = Join-Path $env:LOCALAPPDATA 'BuildMgr\buildmgr.exe'
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vs) { throw 'MSVC x64 tools missing' }
$vc = Get-ChildItem "$vs\VC\Tools\MSVC" -Directory | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
$libExe = Join-Path $vc.FullName 'bin\Hostx64\x64\lib.exe'
$prefix = Join-Path $PWD 'target\msvc'
python scripts/setup_msvc.py $prefix --clang-headers "$env:CLANG_HEADERS"
if ($LASTEXITCODE) { throw 'Native setup failed' }
foreach ($name in 'placebo','ass') {
    & $mgr run --agent codex $libExe /nologo /machine:x64 "/def:$prefix\ucrt64\lib\$name.def" "/out:$prefix\ucrt64\lib\$name.lib"
    if ($LASTEXITCODE) { throw "Import library failed for $name" }
}
. ./scripts/enter_msvc.ps1 $prefix
& $mgr run --agent codex cargo check --locked --all-targets
if ($LASTEXITCODE) { throw 'Cargo check failed' }
& $mgr run --agent codex cargo build --locked --release
if ($LASTEXITCODE) { throw 'Release build failed' }
.\target\release\media-player.exe
```

В новом сеансе PowerShell повторите только подключение префикса через `. ./scripts/enter_msvc.ps1 .\target\msvc`. Команда настраивает FFMPEG_DIR, LIBPLACEBO_DIR, LIBASS_DIR, LIBCLANG_PATH, BINDGEN_EXTRA_CLANG_ARGS и PATH текущего процесса. Для тестов и запуска нужны оба каталога bin. Для пересоздания файлов .def у уже распакованных DLL доступен режим --defs-only.

Для диагностики проверьте `rustc -Vv`, `cargo metadata --locked --no-deps --format-version 1`, `Get-Command ffmpeg` и `& (Join-Path $vc.FullName 'bin\Hostx64\x64\dumpbin.exe') /dependents .\target\release\media-player.exe`. Проверяйте и вложенные зависимости, включая zlib1.dll. В этом комплекте ABI libavcodec, libavformat, libavdevice — 62, libavfilter — 11, libavutil — 60, libswscale — 9, libswresample — 6. ffmpeg-sys-next 9.1.1 генерирует биндинги по заголовкам конкретной сборки. Номер версии крейта не задаёт версию FFmpeg. Вызовы libav в приложении остаются ленивыми, но загрузчик Windows ищет DLL уже при запуске. libplacebo 7.387.0 экспортирует pl_log_create_387. Не подменяйте DLL файлом другой версии.

## Windows, альтернативные статические сборки

На локальном Windows запускайте компиляцию через BuildMgr по [инструкции](docs/TESTING.md). Версии из скрипта требуют проверки с текущим Cargo.lock. Подготовка MSYS2 и сборка нативных библиотек в скрипте объединены. Не запускайте его поверх существующего префикса без проверки настроек.

Статическая линковка для MinGW и MSVC не проверена в Wave 01.1. Установку пакетов и сборку в историческом скрипте нельзя запускать как вложенные задания BuildMgr.

### Вариант A: MSYS2 / MinGW (скрипт)

1. Установите [MSYS2](https://www.msys2.org/) в `C:\msys64` и rustup с
   тулчейном `x86_64-pc-windows-gnu`.

2. Запустите скрипт (PowerShell):

   ```powershell
   .\scripts\build_windows_deps.ps1
   # опции: -Msys2Root C:\msys64 -Prefix C:\koma-deps
   #        -SkipFfmpeg / -SkipPlacebo / -SkipAss (повторный запуск)
   ```

   Скрипт ставит pacman-зависимости (meson, ninja, nasm, pkg-config,
   freetype/harfbuzz/fribidi, d3d11 headers) и собирает в указанный префикс:

   - **FFmpeg** — статический, `--disable-everything` + только нужные
     демультиплексоры/декодеры/парсеры (`mov`, `matroska`, `avi`, `mpegts`,
     `flv`, `ogg`, …; `h264`, `hevc`, `vp9`, `av1`, `aac`, `opus`, …),
     `swresample` и `d3d11va`-hwaccels. **Без** энкодеров, мультиплексоров,
     `libx264`/`libx265`/`svtav1`, устройств и фильтров — итоговый набор
     `.a` весит единицы МБ;
   - **libplacebo** — статический, только OpenGL-бэкенд (`-Dvulkan=disabled`),
     без glslang/libdovi/тестов/демо;
   - **libass** — статический, шрифтовый провайдер DirectWrite, fontconfig
     отключён.

3. Сборка плеера (из PowerShell, с env-переменными, которые печатает скрипт):

   ```powershell
   $env:FFMPEG_DIR      = "C:\koma-deps"
   $env:LIBPLACEBO_DIR  = "C:\koma-deps"
   $env:LIBASS_DIR      = "C:\koma-deps"
   $env:LIBPLACEBO_STATIC = "1"
   $env:LIBASS_STATIC     = "1"
   cargo build --locked --release --target x86_64-pc-windows-gnu
   ```

   `FFMPEG_DIR`/`LIBPLACEBO_DIR`/`LIBASS_DIR` читает `build.rs`: `<DIR>\include`
   — заголовки для bindgen, `<DIR>\lib` — путь линковки. `*_STATIC=1`
   переключает `rustc-link-lib` на `static`.

4. Для полностью автономного exe добавьте статический CRT (уменьшает число
   зависимостей до системных DLL):

   ```powershell
   $env:RUSTFLAGS = "-C target-feature=+crt-static"
   ```

### Вариант B: MSVC (вручную)

1. Тулчейн `x86_64-pc-windows-msvc` + Visual Studio Build Tools.
2. FFmpeg/libplacebo/libass собираются либо через
   [vcpkg](https://vcpkg.io) (`vcpkg install ffmpeg[x264-off] ...` — учтите,
   vcpkg по умолчанию тянет полный FFmpeg; для урезанного статического
   используйте скрипт из Варианта A, MSYS2-результат линкуется и MSVC-тулчейном
   GNU-совместимых `.a` только при mingw-цели), либо CMake+MSVC с
   `CMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded` (статический CRT).
3. Переменные окружения те же: `FFMPEG_DIR`, `LIBPLACEBO_DIR`, `LIBASS_DIR`,
   `LIBPLACEBO_STATIC=1`, `LIBASS_STATIC=1`; сборка
   `cargo build --locked --release --target x86_64-pc-windows-msvc`.

> `build.rs` использует `libplacebo/utils/upload.h` и `ass/ass.h`. Заголовки FFmpeg нужны `ffmpeg-sys-next`. В текущем Cargo.lock включены avdevice и avfilter. Перед использованием урезанного префикса проверьте наличие библиотек и заголовков всех семи компонентов.

### Конфигурация урезанного FFmpeg (справка)

Полный вызов configure — в `scripts/build_windows_deps.ps1`. Суть:

```sh
./configure --prefix="$PREFIX" \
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
```

Изображения декодирует `zune-image`, базовое аудио — `symphonia`: FFmpeg нужен
**только видео-контейнерам** (и фолбэку экзотического аудио), поэтому энкодеры
`libx264`/`libx265`/`svtav1` и мультиплексоры не собираются вовсе.

---

## Профилирование старта

Сначала выполните [проверки](docs/TESTING.md). Затем в окружении MSVC запустите [замеры готовых release-сборок](docs/PERFORMANCE.md) без BuildMgr. Для сравнения сохраните предыдущий исполняемый файл **до** новой сборки. Сценарий запускает каждый раз новый процесс, оставляя системные кэши без изменений. См. [отчёт Wave 01.3](docs/WAVE-01.3.md) и [предыдущие результаты](docs/WAVE-01.2.md).

Метки отсчитываются от входа в `main`. Фоновый декод и создание окна могут идти параллельно. Измеряйте длительность операции по её собственным границам. Сводка при первом `AfterRendering` интерфейса может предшествовать первому кадру медиа. Отдельно проверяйте метку медиа и появление нужных пикселей в окне.

## Optional music export and media checks

The WAV writer is built in. Compressed music export discovers a separate ffmpeg executable on PATH. The CLI must provide the selected encoder, muxer and seekable fd output protocol. Native playback alone does not establish CLI availability. See [the music format table](docs/DESIGN.md#music-editing-and-export). The [Wave 03 fixtures](docs/TESTING.md#wave-03-media-checks) also need ffprobe and a build with libjxl, libwebp, libvorbis and libopus. Keep executable lookup paths trusted.

Let BuildMgr choose the worker count. Request a single Cargo worker only for a specific constraint such as low memory headroom, and record the reason. A single link can require several GiB.

## Running isolated builds

The player uses the Serde and serde_json versions in Cargo.lock. No additional native libraries or configuration service are required. Before launching a test binary set `KOMA_HOME` to an absolute, disposable directory. An unset override uses the [normal user profile](docs/CONFIGURATION.md). The [restart test](docs/TESTING.md#wave-04-profiles) creates its own home.

## Video export tools

Run publication checks on a filesystem that supports exclusive rename. In [Wave 06](docs/WAVE-06.md) the WSL Windows mount rejected Linux `renameat2(RENAME_NOREPLACE)`. A Linux temporary volume supported it. Check the FFprobe version as well as FFmpeg. Different reported stream origins can change eligibility for packet copy.

[Video export](docs/VIDEO_EXPORT.md) requires trusted `ffmpeg` and `ffprobe` executables in the same absolute PATH directory. Koma skips the current directory and relative entries. Put the intended pair first, including when using the staged Windows DLL prefix. Check both tools in the launch shell. Playback libraries and the historical stripped builds give no assurance of CLI encoding support. No additional native link dependency is required.

Opening the export panel first triggers version and capability checks on a worker. FFmpeg needs file input, seekable `fd` and `pipe` output, the null muxer and at least one of mp4, matroska or webm. For Advanced, use a recent full build with lavfi, display rotation override, filter time bases, passthrough timestamps and the requested codecs and filters. Subtitle burn-in requires the subtitles filter with libass. Verify against the [runtime matrix](docs/WAVE-05.md). Successful discovery is cached in the window. Restart after changing tools or drivers.

## Candidate builds

Follow the [distribution recipe](docs/DISTRIBUTION.md) after the locked release. Windows packaging uses PowerShell 7.4+, .NET Framework 4.8 x64 csc and Python 3.14+ for Zstandard archives. These build tools are separate from the application runtime. Use [native recipes](packaging/linux/README.md) for Arch or Ubuntu 24.04. Linux builds now use the locked zbus dependency for session controls. Hosted workflows and private release controls are described in [RELEASING.md](docs/RELEASING.md).

For Windows distribution use a fresh staged PowerShell session. After the development checks and before the managed locked release build, dot-source `. ./scripts/release_paths.ps1`. This remaps local Rust source paths for the workspace and profile, including Cargo dependencies. It changes compilation fingerprints, so allow a full release build. Do not mix existing Rust flags into this profile. Inspect the built executable and prebuilt DLLs for residual build paths independently. See [release controls](docs/RELEASING.md).

## Windows release codec profile

For a fresh controlled prefix pass `-ProfileName system` to `scripts/build_controlled.ps1`. Supply `-Prefix` and `-ClangHeaders` as for the controlled reference. Enter that exact prefix with `scripts/enter_msvc.ps1`. Add `--no-default-features --features windows-system-codecs` to locked check, test, clippy and build commands, before the Clippy separator. Use the existing release path remapping and BuildMgr rules. The production MSVC target is unchanged. The system recipe modifies the verified FFmpeg source in the new prefix and builds distinct playback and tools DLLs. Never reuse a development prefix for packaging. For a development comparison keep the development native profile and Cargo defaults together. See [codec contracts](docs/WINDOWS_CODECS.md).
