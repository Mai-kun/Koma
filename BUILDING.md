# Сборка Koma (media-player)

Проект собирается на Linux (динамическая линковка через `pkg-config`) и
Windows (статическая линковка урезанных FFmpeg / libplacebo / libass).

Целевые метрики холодного старта: **15–25 мс** фото/аудио, **35–50 мс** видео.
Профиль старта печатается в лог после первого кадра (`tracing`, target
`startup`); breakdown по фазам — окно Slint, `pl_opengl_create`, декод
zune-image (для CLI-изображений — ранний декод на t=0, параллельно окну),
cpal+symphonia, ленивая инициализация FFmpeg, скан плейлиста (фоновый
поток), ленивая загрузка GTK. Уровень лога: `RUST_LOG=info` (метки старта),
`RUST_LOG=debug` (+ подробности libplacebo/libass).

---

## Linux (динамическая сборка, pkg-config)

### Зависимости

Arch / CachyOS:

```sh
sudo pacman -S --needed \
  rust \
  pkgconf clang meson \
  ffmpeg \
  libplacebo libass \
  fontconfig freetype2 harfbuzz fribidi \
  glu # libGL
```

Debian/Ubuntu (имена пакетов могут отличаться):

```sh
sudo apt install build-essential pkg-config clang libssl-dev \
  libavcodec-dev libavformat-dev libavutil-dev libswresample-dev libavfilter-dev \
  libplacebo-dev libass-dev libfontconfig1-dev libfreetype-dev \
  libharfbuzz-dev libfribidi-dev
```

> FFmpeg dev-пакеты нужны `ffmpeg-sys-next` (видео/фолбэк-аудио). На Linux
> линкуется системный (динамический) FFmpeg — урезание конфигурации здесь не
> требуется: бинарник всё равно компактный, общие `.so` уже есть в системе.

### Сборка

```sh
cargo build --release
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
- `rfd` только `gtk3` (отсечён xdg-portal/ashpd ~0.8 МБ);
- `zune-image` без psd/exif/serde (~0.9 МБ), с `simd`/`threads` для скорости
  декодирования.

Запуск с профилем старта:

```sh
RUST_LOG=info ./target/release/media-player photo.jpg
# в логе: "профиль холодного старта (breakdown по фазам)"
```

---

## Windows (статическая сборка FFmpeg/libplacebo/libass)

Существует два пути. Базовый — MSYS2/MinGW через готовый скрипт
[`scripts/build_windows_deps.ps1`](scripts/build_windows_deps.ps1); MSVC —
вручную (раздел ниже).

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
   cargo build --release --target x86_64-pc-windows-gnu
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
   `cargo build --release --target x86_64-pc-windows-msvc`.

> bindgen-заголовки (`libplacebo/*.h`, `ass/ass.h`) обязательны в
> `<DIR>\include`; FFmpeg-заголовки нужны даже для сборок без видео — их
> использует `<libplacebo/utils/libav.h>` при генерации биндингов
> (сами типы в биндинги не попадают — см. `build.rs`).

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

## Профилирование холодного старта

Breakdown печатается автоматически после первого кадра (target `startup`).
Метрики для сравнения — 15–25 мс (фото/аудио), 35–50 мс (видео). Скан
плейлиста выполняется в фоновом потоке после первого кадра и в первый кадр
не попадает. Чтобы увидеть фазы, которых не было (FFmpeg, обложки), откройте
соответствующий файл; каждая фаза помечается однократно (`mark_once`).
