//! Субтитры через libass.
//!
//! Сгенерированные bindgen-биндинги libass (единый `build.rs`). Точные
//! C-сигнатуры сверять только здесь или в заголовках системы, не по памяти
//! (AGENT.md, инвариант 5).
//!
//! Архитектура: [`SubtitleEngine`] — безопасная RAII-обёртка libass
//! (`AssLibrary` -> `AssRenderer` -> `AssTrack`, порядок уничтожения обратный
//! созданию). Движок не знает про GPU: `render` возвращает списки растровых
//! битмапов ([`SubBitmap`]), упаковку в текстуры-атласы и `pl_overlay` делает
//! видео-пасс (`render/video_pass.rs`).
//!
//! Режимы работы (см. `crate::settings::SubMode`):
//! - **FullAss** — полный рендер `ass_render_frame`;
//! - **SimplifiedAss** — тяжёлые теги (`\blur`, `\be`, `\t`, `\move`,
//!   векторные рисунки `\p`) вырезаются из событий перед подачей в libass
//!   (смена режима Full<->Simplified пересобирает трек из сохранённых строк);
//! - **PlainText** — рендер libass не вызывается; чистый текст (без тегов
//!   `{...}`) извлекается из трека и передаётся в Slint UI;
//! - **Off** — рендер отключён, события выбранной дорожки сохраняются.
//!
//! Цвета битмапов libass — `0xRRGGBBAA` (alpha в младшем байте, 0 =
//! непрозрачно; подтверждено эмпирически на libass 0.17: белый = 0xFFFFFF00).

use core::ffi::{CStr, c_char, c_int};
use std::ffi::CString;

use crate::settings::SubMode;

#[allow(
    non_snake_case,
    non_camel_case_types,
    non_upper_case_globals,
    dead_code
)]
pub mod ffi {
    include!(concat!(env!("OUT_DIR"), "/libass_bindings.rs"));
}

/// Растровый фрагмент субтитров (результат `ass_render_frame`).
pub struct SubBitmap {
    /// Ширина/высота битмапа в пикселях (могут быть 0 — пропускать).
    pub w: u32,
    pub h: u32,
    /// Bytes per packed row.
    pub stride: u32,
    /// Packed R8 alpha data.
    pub data: Vec<u8>,
    /// Цвет `0xAABBGGRR` libass.
    pub color: u32,
    /// Позиция в пикселях кадра (origin — левый верхний угол).
    pub x: i32,
    pub y: i32,
}

/// RAII `ASS_Library` (`ass_library_init` / `ass_library_done`).
struct AssLibrary(*mut ffi::ASS_Library);

impl AssLibrary {
    fn new() -> anyhow::Result<Self> {
        // SAFETY: ass_library_init не имеет предусловий.
        let ptr = unsafe { ffi::ass_library_init() };
        anyhow::ensure!(!ptr.is_null(), "ass_library_init вернул NULL");
        Ok(Self(ptr))
    }

    fn ptr(&self) -> *mut ffi::ASS_Library {
        self.0
    }
}

impl Drop for AssLibrary {
    fn drop(&mut self) {
        // SAFETY: единственный владелец.
        unsafe { ffi::ass_library_done(self.0) };
    }
}

/// RAII `ASS_Renderer` (`ass_renderer_init` / `ass_renderer_done`).
struct AssRenderer(*mut ffi::ASS_Renderer);

impl AssRenderer {
    fn new(library: &AssLibrary) -> anyhow::Result<Self> {
        // SAFETY: library валиден (создан ass_library_init).
        let ptr = unsafe { ffi::ass_renderer_init(library.ptr()) };
        anyhow::ensure!(!ptr.is_null(), "ass_renderer_init вернул NULL");
        Ok(Self(ptr))
    }

    fn ptr(&self) -> *mut ffi::ASS_Renderer {
        self.0
    }
}

impl Drop for AssRenderer {
    fn drop(&mut self) {
        // SAFETY: единственный владелец.
        unsafe { ffi::ass_renderer_done(self.0) };
    }
}

/// RAII `ASS_Track` (`ass_new_track` / `ass_free_track`).
struct AssTrack(*mut ffi::ASS_Track);

impl AssTrack {
    fn new(library: &AssLibrary) -> Self {
        // SAFETY: library валиден.
        let ptr = unsafe { ffi::ass_new_track(library.ptr()) };
        assert!(!ptr.is_null(), "ass_new_track вернул NULL");
        Self(ptr)
    }

    fn ptr(&self) -> *mut ffi::ASS_Track {
        self.0
    }

    fn process_line(&self, line: String) {
        let Ok(line) = CString::new(line) else {
            tracing::warn!(target: "video", "субтитры: строка с NUL пропущена");
            return;
        };
        let Ok(len) = c_int::try_from(line.as_bytes().len()) else {
            tracing::warn!(target: "video", "субтитры: слишком длинная строка");
            return;
        };
        // libass 0.17.1 takes char*, 0.17.5 const char*. Never cast away
        // CString's read-only pointer or expose the stored cues to mutation.
        let mut data = line.into_bytes_with_nul();
        // SAFETY: the live track parses this writable copy synchronously.
        unsafe { ffi::ass_process_data(self.ptr(), data.as_mut_ptr().cast::<c_char>(), len) };
    }
}

impl Drop for AssTrack {
    fn drop(&mut self) {
        // SAFETY: единственный владелец.
        unsafe { ffi::ass_free_track(self.0) };
    }
}

/// Источник событий субтитров: вшитый поток контейнера или внешний файл.
enum SubSource {
    /// Вшитый поток: extradata (заголовок ASS/SSA) + события «Dialogue: …».
    Container {
        extradata: Option<Vec<u8>>,
        lines: Vec<String>,
        bytes: usize,
    },
    /// Внешний файл (.ass/.ssa — байты целиком; .srt конвертируется до сюда).
    External { bytes: Vec<u8> },
}

/// Движок субтитров libass. Живёт в `VideoPass` (UI-поток); события
/// подаются из канала демультиплексора (уже декодированные строки —
/// декодирование libavcodec происходит в demux-потоке).
pub struct SubtitleEngine {
    // Порядок полей = порядок Drop: трек и рендерер умирают раньше библиотеки.
    track: Option<AssTrack>,
    renderer: Option<AssRenderer>,
    library: AssLibrary,
    source: Option<SubSource>,
    mode: SubMode,
    fonts_registered: bool,
    frame_w: i32,
    frame_h: i32,
}

impl SubtitleEngine {
    /// Инициализация libass: библиотека, рендерер, шрифты (fontconfig /
    /// DirectWrite — автоопределение).
    pub fn new() -> anyhow::Result<Self> {
        let library = AssLibrary::new()?;
        let renderer = AssRenderer::new(&library)?;
        // SAFETY: renderer валиден; строки — NUL-терминированные C-литералы.
        unsafe {
            ffi::ass_set_fonts(
                renderer.ptr(),
                core::ptr::null(), // default_font: из системных
                c"Helvetica".as_ptr().cast::<c_char>(), // семейство-фолбэк
                ffi::ASS_DefaultFontProvider_ASS_FONTPROVIDER_AUTODETECT as c_int,
                core::ptr::null(), // config fontconfig
                0,                 // без пересборки кеша
            );
            ffi::ass_set_hinting(renderer.ptr(), ffi::ASS_Hinting_ASS_HINTING_NONE);
        }
        Ok(Self {
            track: None,
            renderer: Some(renderer),
            library,
            source: None,
            mode: SubMode::FullAss,
            fonts_registered: false,
            frame_w: 0,
            frame_h: 0,
        })
    }

    /// Регистрация вшитых шрифтов контейнера (`ass_add_font` — libass
    /// копирует данные).
    pub fn register_fonts(&mut self, fonts: &[(String, Vec<u8>)]) {
        for (name, data) in fonts {
            if data.is_empty() {
                continue;
            }
            let cname = match CString::new(name.as_str()) {
                Ok(c) => c,
                Err(_) => continue,
            };
            // SAFETY: library валиден; cname/data живут на время вызова;
            // libass копирует данные в свою структуру шрифтов.
            unsafe {
                ffi::ass_add_font(
                    self.library.ptr(),
                    cname.as_ptr(),
                    data.as_ptr().cast::<c_char>(),
                    data.len() as c_int,
                );
            }
        }
        if !fonts.is_empty() {
            self.fonts_registered = true;
            tracing::info!(target: "video", count = fonts.len(), "libass: вшитые шрифты зарегистрированы");
        }
    }

    /// Переключение режима субтитров. Полный <-> упрощённый пересобирает
    /// трек (сохранённые строки перекодируются без тяжёлых тегов).
    pub fn set_mode(&mut self, mode: SubMode) {
        if mode == self.mode {
            return;
        }
        // Going through Off or PlainText must also restore the original
        // ASS overrides when returning to full rendering.
        let rebuild = (self.mode == SubMode::SimplifiedAss) != (mode == SubMode::SimplifiedAss);
        self.mode = mode;
        if rebuild && self.source.is_some() {
            self.rebuild_track();
        }
    }

    pub fn mode(&self) -> SubMode {
        self.mode
    }

    /// Источник: вшитый поток (extradata + последующие события).
    pub fn set_container_track(&mut self, extradata: Option<Vec<u8>>) {
        // Text streams (e.g. embedded SubRip) may have no ASS header.
        // libass needs the Events format before it accepts Dialogue records.
        let extradata = extradata
            .filter(|bytes| !bytes.is_empty())
            .or_else(|| Some(build_ass_from_events(&[]).into_bytes()));
        self.source = Some(SubSource::Container {
            extradata,
            lines: Vec::new(),
            bytes: 0,
        });
        self.rebuild_track();
    }

    /// Источник: внешний файл (.ass/.ssa — как есть; .srt конвертируется
    /// вызывающей стороной в ASS-текст через [`build_ass_from_events`]).
    pub fn set_external_file(&mut self, bytes: Vec<u8>) {
        self.source = Some(SubSource::External { bytes });
        self.rebuild_track();
    }

    /// Подать декодированное событие вшитого потока (строка «Dialogue: …»).
    /// События сохраняются и в Off (включение субтитров «на лету» не даёт
    /// пропусков); экономия ресурсов — на этапе рендера.
    pub fn feed_event(&mut self, line: String) {
        let Some(SubSource::Container { lines, bytes, .. }) = &mut self.source else {
            return;
        };
        // Bound both the rebuild log and the libass track. Retain the newest
        // half when compacting so recent overlapping captions survive.
        if line.len() > 256 * 1024 {
            return;
        }
        if lines.len() >= 8192 || *bytes + line.len() > 4 * 1024 * 1024 {
            while lines.len() >= 4096 || *bytes > 2 * 1024 * 1024 {
                let count = lines.len().div_ceil(2);
                *bytes -= lines.drain(..count).map(|s| s.len()).sum::<usize>();
            }
            *bytes += line.len();
            lines.push(line);
            self.rebuild_track();
            return;
        }
        *bytes += line.len();
        lines.push(line.clone());
        let Some(track) = &self.track else { return };
        let fed = if self.mode == SubMode::SimplifiedAss {
            simplify_ass_line(&line)
        } else {
            line
        };
        track.process_line(fed);
    }

    /// Размер кадра для рендера (разрешение видео). libass масштабирует
    /// стиль из PlayRes.
    pub fn set_frame_size(&mut self, w: i32, h: i32) {
        if (self.frame_w, self.frame_h) == (w, h) {
            return;
        }
        self.frame_w = w;
        self.frame_h = h;
        let Some(renderer) = &self.renderer else {
            return;
        };
        // SAFETY: renderer валиден.
        unsafe { ffi::ass_set_frame_size(renderer.ptr(), w, h) };
    }

    /// Demux repopulates embedded cues for the new generation.
    pub fn reset_after_seek(&mut self) {
        if let Some(SubSource::Container { lines, bytes, .. }) = &mut self.source {
            *bytes = 0;
            lines.clear();
            self.rebuild_track();
        }
    }

    /// Пересборка трека из источника (смена режима, новый источник).
    fn rebuild_track(&mut self) {
        self.track = None;
        let Some(source) = &self.source else { return };
        let track = match source {
            SubSource::Container {
                extradata, lines, ..
            } => {
                let track = AssTrack::new(&self.library);
                if let Some(ed) = extradata
                    && let Ok(len) = c_int::try_from(ed.len())
                    && let Ok(c) = CString::new(ed.as_slice())
                {
                    let mut data = c.into_bytes_with_nul();
                    // SAFETY: track/library валидны; extradata копируется libass.
                    unsafe {
                        ffi::ass_process_codec_private(
                            track.ptr(),
                            data.as_mut_ptr().cast::<c_char>(),
                            len,
                        )
                    };
                }
                for line in lines {
                    let fed = if self.mode == SubMode::SimplifiedAss {
                        simplify_ass_line(line)
                    } else {
                        line.clone()
                    };
                    track.process_line(fed);
                }
                track
            }
            SubSource::External { bytes } => {
                // Упрощение внешнего файла: перекодировать Dialogue-строки.
                let data: Vec<u8> = if self.mode == SubMode::SimplifiedAss {
                    simplify_ass_file(bytes)
                } else {
                    bytes.clone()
                };
                let mut data = data;
                // SAFETY: library валиден; buf не изменяется libass
                // (ass_read_memory только читает) и живёт до конца вызова.
                let parsed = unsafe {
                    ffi::ass_read_memory(
                        self.library.ptr(),
                        data.as_mut_ptr().cast::<c_char>(),
                        data.len(),
                        core::ptr::null_mut(),
                    )
                };
                if parsed.is_null() {
                    tracing::warn!(target: "video", "libass: внешний файл субтитров не разобран");
                    AssTrack::new(&self.library)
                } else {
                    // Владение C-треком переходит нашему RAII-стражу.
                    AssTrack(parsed)
                }
            }
        };
        self.track = Some(track);
    }

    /// Рендер кадра (FullAss / SimplifiedAss): список битмапов или None
    /// (неактивен / нет изображений).
    pub fn render(&mut self, now_us: u64) -> Option<Vec<SubBitmap>> {
        if !matches!(self.mode, SubMode::FullAss | SubMode::SimplifiedAss) {
            return None;
        }
        let (Some(track), Some(renderer)) = (&self.track, &self.renderer) else {
            return None;
        };
        let now_ms = (now_us / 1_000) as i64;
        // SAFETY: track/renderer валидны; detect_change не нужен (перерисовка
        // по кадру видео).
        let image = unsafe {
            ffi::ass_render_frame(renderer.ptr(), track.ptr(), now_ms, core::ptr::null_mut())
        };
        if image.is_null() {
            return Some(Vec::new());
        }
        let mut out = Vec::new();
        // SAFETY: обход связного списка, возвращённого libass (валиден до
        // следующего ass_render_frame).
        unsafe {
            let mut img = image.cast::<ffi::ass_image>();
            let mut budget = 4096 * 4096;
            for _ in 0..4096 {
                if img.is_null() {
                    break;
                }
                let im = &*img;
                if !im.bitmap.is_null() && bitmap_fits(im.w, im.h, im.stride, budget) {
                    budget -= im.w * im.h;
                    out.push(copy_bitmap(im));
                }
                img = im.next;
            }
        }
        Some(out)
    }

    /// Чистый текст (PlainText): события, видимые в момент `now_us`, без
    /// ASS-тегов. Возвращает None, если активных событий нет.
    pub fn plain_text(&mut self, now_us: u64) -> Option<String> {
        if self.mode != SubMode::PlainText {
            return None;
        }
        let track = self.track.as_ref()?;
        let now_ms = (now_us / 1_000) as i64;
        // SAFETY: чтение полей трека libass (n_events/events валидны).
        let (n, events) = unsafe { ((*track.ptr()).n_events, (*track.ptr()).events) };
        let mut parts: Vec<String> = Vec::new();
        if !events.is_null() {
            for i in 0..n {
                // SAFETY: индекс < n_events (гарантия libass).
                let ev = unsafe { &*events.add(i as usize) };
                // ВАЖНО: Start и Duration в ASS_Event уже в миллисекундах
                // (/usr/include/ass/ass_types.h: `long long Start; // ms`),
                // НЕ в центисекундах формата «H:MM:SS.CC» — множитель *10
                // сдвигал окна PlainText-субтитров в 10 раз (тест
                // plain_text_mode_strips_tags_and_respects_windows).
                let start_ms = ev.Start;
                let end_ms = start_ms + ev.Duration;
                if now_ms >= start_ms && now_ms < end_ms {
                    // SAFETY: Text — валидная C-строка активного события.
                    let text = unsafe {
                        if ev.Text.is_null() {
                            String::new()
                        } else {
                            CStr::from_ptr(ev.Text).to_string_lossy().into_owned()
                        }
                    };
                    let plain = strip_ass_tags(&text);
                    if !plain.trim().is_empty() {
                        parts.push(plain);
                    }
                }
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n"))
        }
    }
}

fn bitmap_fits(w: i32, h: i32, stride: i32, budget: i32) -> bool {
    (1..4096).contains(&w)
        && (1..4096).contains(&h)
        && stride >= w
        && w * h <= budget
        && (stride as usize)
            .checked_mul(h as usize)
            .is_some_and(|size| size <= isize::MAX as usize)
}

#[test]
fn ass_bitmap_limits_before_copy() {
    assert!(bitmap_fits(3, 2, 8, 6));
    assert!(!bitmap_fits(3, 2, 2, 100));
    assert!(!bitmap_fits(3, 2, 8, 5));
    assert!(!bitmap_fits(4096, 1, 4096, i32::MAX));
    assert!(!bitmap_fits(1, i32::MAX, 1, i32::MAX));
}

/// Копия битмапа libass в владеющий буфер (последняя строка не дополнена
/// до страйда — гарантировано только `stride * (h-1) + w` байт).
unsafe fn copy_bitmap(im: &ffi::ass_image) -> SubBitmap {
    unsafe {
        let (w, h, stride) = (im.w as usize, im.h as usize, im.stride as usize);
        let mut data = vec![0u8; w * h];
        for row in 0..h {
            let src = im.bitmap.add(row * stride);
            core::ptr::copy_nonoverlapping(src, data.as_mut_ptr().add(row * w), w);
        }
        SubBitmap {
            w: w as u32,
            h: h as u32,
            stride: w as u32,
            data,
            color: im.color,
            x: im.dst_x,
            y: im.dst_y,
        }
    }
}

/// Раскладка цвета libass `0xRRGGBBAA` -> RGBA-компоненты [0..1].
///
/// Эмпирически подтверждено на libass 0.17: непрозрачный белый = `0xFFFFFF00`
/// (alpha в МЛАДШЕМ байте), тень с альфой 100 = `0x00000064`. Прозрачность
/// инвертирована относительно привычной: 0 = непрозрачно.
pub fn ass_color_to_rgba(color: u32) -> [f32; 4] {
    let a = (color & 0xff) as f32 / 255.0;
    let b = ((color >> 8) & 0xff) as f32 / 255.0;
    let g = ((color >> 16) & 0xff) as f32 / 255.0;
    let r = ((color >> 24) & 0xff) as f32 / 255.0;
    [r, g, b, 1.0 - a]
}

/// Тяжёлые теги: блюр, билинейное сглаживание, анимации, движение,
/// векторные рисунки.
const HEAVY_TAGS: [&str; 5] = ["\\blur", "\\be", "\\t(", "\\move", "\\p"];

fn block_is_heavy(block: &str) -> bool {
    let lower = block.to_ascii_lowercase();
    HEAVY_TAGS.iter().any(|tag| lower.contains(tag))
}

fn block_starts_drawing(block: &str) -> bool {
    // \p<N> с N > 0 — начало векторного рисунка.
    let lower = block.to_ascii_lowercase();
    match lower.find("\\p") {
        Some(i) => {
            let rest = &lower[i + 2..];
            rest.chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() && c != '0')
        }
        None => false,
    }
}

fn block_ends_drawing(block: &str) -> bool {
    let lower = block.to_ascii_lowercase();
    lower.contains("\\p0")
}

/// Упростить строку события ASS: вырезать блоки с тяжёлыми тегами и
/// содержимое векторных рисунков.
pub fn simplify_ass_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut drawing = false;
    let mut rest = line;
    while let Some(open) = rest.find('{') {
        // Текст внутри векторного рисунка не печатается.
        if !drawing {
            out.push_str(&rest[..open]);
        }
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                let block = &after[..close];
                if drawing {
                    // Ждём \p0; блок-границу рисунка не печатаем.
                    if block_ends_drawing(block) {
                        drawing = false;
                    }
                } else if block_starts_drawing(block) {
                    drawing = true;
                } else if !block_is_heavy(block) {
                    out.push('{');
                    out.push_str(block);
                    out.push('}');
                }
                rest = &after[close + 1..];
            }
            None => {
                // Незакрытый блок — печатаем как есть, конец строки.
                if !drawing {
                    out.push('{');
                    out.push_str(after);
                }
                rest = "";
                break;
            }
        }
    }
    // Текст внутри рисунка не печатается.
    if !drawing {
        out.push_str(rest);
    }
    out
}

/// Упростить целый файл ASS/SSA (только строки Dialogue).
pub fn simplify_ass_file(bytes: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::with_capacity(bytes.len());
    for line in text.split_inclusive('\n') {
        let trimmed = line.strip_suffix('\n').unwrap_or(line);
        let simplified = if trimmed.trim_start().starts_with("Dialogue:") {
            simplify_ass_line(trimmed)
        } else {
            trimmed.to_string()
        };
        out.extend_from_slice(simplified.as_bytes());
        if line.ends_with('\n') {
            out.push(b'\n');
        }
    }
    out
}

/// Убрать все ASS-блоки `{...}` и служебные эскейпы (для PlainText).
pub fn strip_ass_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => rest = &after[close + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", " ")
}

/// Конвертация SRT-блока в строку события ASS (`Dialogue:`).
pub fn srt_to_ass_dialogue(start_us: u64, end_us: u64, text: &str) -> String {
    let start_cs = ass_timestamp(start_us);
    let end_cs = ass_timestamp(end_us.max(start_us + 1));
    // Переносы строк SRT -> \N; фигурные скобки текста экранируем (иначе
    // libass съест их как теги).
    let body = strip_ass_tags(text)
        .replace(['{', '}'], "")
        .replace('\r', "")
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\\N");
    format!("Dialogue: 0,{start_cs},{end_cs},Default,,0,0,0,,{body}")
}

/// Время ASS «H:MM:SS.CC» из микросекунд.
pub fn ass_timestamp(us: u64) -> String {
    let cs = us / 10_000;
    format!(
        "{}:{:02}:{:02}.{:02}",
        cs / 360_000,
        (cs / 6_000) % 60,
        (cs / 100) % 60,
        cs % 100
    )
}

/// Событие разобранного SRT (микросекунды).
pub struct SrtEvent {
    pub start_us: u64,
    pub end_us: u64,
    pub text: String,
}

/// Разбор SRT (UTF-8/Latin-1): блоки «index, таймкоды, текст».
pub fn parse_srt(text: &str) -> Vec<SrtEvent> {
    let mut events = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() || line.trim().chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        // Ждём строку таймкодов «00:00:01,000 --> 00:00:04,000».
        if !line.contains("-->") {
            continue;
        }
        let mut split = line.split("-->");
        let (Some(start_raw), Some(end_raw)) = (split.next(), split.next()) else {
            continue;
        };
        let (Some(start_us), Some(end_us)) = (
            parse_srt_timestamp(start_raw.trim()),
            parse_srt_timestamp(end_raw.trim()),
        ) else {
            continue;
        };
        // Текст — все строки до пустой.
        let mut body = Vec::new();
        for l in lines.by_ref() {
            if l.trim().is_empty() {
                break;
            }
            body.push(l);
        }
        if !body.is_empty() {
            events.push(SrtEvent {
                start_us,
                end_us,
                text: body.join("\n"),
            });
        }
    }
    events
}

/// Таймкод SRT «H:MM:SS,mmm» -> микросекунды.
fn parse_srt_timestamp(s: &str) -> Option<u64> {
    let (hms, ms) = s.split_once(',')?;
    let mut it = hms.split(':');
    let h: u64 = it.next()?.trim().parse().ok()?;
    let m: u64 = it.next()?.trim().parse().ok()?;
    let s: u64 = it.next()?.trim().parse().ok()?;
    let ms = ms.trim().parse::<u64>().ok()?;
    if m >= 60 || s >= 60 || ms >= 1000 || it.next().is_some() {
        return None;
    }
    h.checked_mul(3_600_000_000)?
        .checked_add(m * 60_000_000 + s * 1_000_000 + ms * 1_000)
}

/// Собрать ASS-файл из событий (для внешних SRT — единый путь подачи в
/// libass через `ass_read_memory`).
pub fn build_ass_from_events(events: &[SrtEvent]) -> String {
    let mut out = String::with_capacity(512 + events.len() * 80);
    out.push_str(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nWrapStyle: 0\n\n",
    );
    out.push_str("[V4+ Styles]\n");
    out.push_str(
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
    );
    out.push_str("Style: Default,sans-serif,48,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,2,0,2,20,20,26,1\n\n");
    out.push_str("[Events]\n");
    out.push_str(
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for ev in events {
        out.push_str(&srt_to_ass_dialogue(ev.start_us, ev.end_us, &ev.text));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simplify_removes_heavy_tags_and_drawings() {
        // Тяжёлые блоки вырезаются, лёгкие остаются.
        assert_eq!(
            simplify_ass_line(
                "Dialogue: 0,0:00:01.00,0:00:02.00,Def,,0,0,0,,{\\blur2\\c&HFF&}прив{\\b1}ет"
            ),
            "Dialogue: 0,0:00:01.00,0:00:02.00,Def,,0,0,0,,прив{\\b1}ет"
        );
        // Анимация \t вырезается.
        assert_eq!(simplify_ass_line("A{\\t(0,500,\\fscx150)}B"), "AB");
        // Векторный рисунок: тег и содержимое удаляются.
        assert_eq!(simplify_ass_line("X{\\p1}m 0 0 l 10 10{\\p0}Y"), "XY");
        // Незакрытый блок печатается как есть.
        assert_eq!(simplify_ass_line("A{\\blur1"), "A{\\blur1");
    }

    #[test]
    fn strip_tags_yields_plain_text() {
        assert_eq!(strip_ass_tags("{\\an8}Привет,\\Nмир!"), "Привет,\nмир!");
        assert_eq!(strip_ass_tags("без тегов"), "без тегов");
        assert_eq!(strip_ass_tags("{\\pos(1,2)}"), "");
    }

    #[test]
    fn color_layout_is_rrggbbaa() {
        // libass: непрозрачный белый — alpha в младшем байте.
        let [r, g, b, a] = ass_color_to_rgba(0xFFFF_FF00);
        assert!((r - 1.0).abs() < 1e-3, "r={r}");
        assert!((g - 1.0).abs() < 1e-3, "g={g}");
        assert!((b - 1.0).abs() < 1e-3, "b={b}");
        assert!((a - 1.0).abs() < 1e-3, "a={a}");
        // Тень BackColour &H64000000 -> чёрный с alpha 0.61.
        let [r, .., a] = ass_color_to_rgba(0x0000_0064);
        assert!((r - 0.0).abs() < 1e-3);
        assert!((a - (1.0 - 100.0 / 255.0)).abs() < 1e-3, "a={a}");
    }

    #[test]
    fn srt_roundtrip() {
        assert!(parse_srt_timestamp("18446744073709551615:00:00,000").is_none());
        assert!(parse_srt_timestamp("00:61:01,000").is_none());
        let srt = "1\n00:00:01,000 --> 00:00:03,500\nПривет,\nмир!\n\n2\n00:00:05,000 --> 00:00:06,000\nВторая строка\n";
        let events = parse_srt(srt);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].start_us, 1_000_000);
        assert_eq!(events[0].end_us, 3_500_000);
        assert_eq!(events[0].text, "Привет,\nмир!");

        let ass = build_ass_from_events(&events);
        assert!(ass.contains("Dialogue: 0,0:00:01.00,0:00:03.50,Default,,0,0,0,,Привет,\\Nмир!"));
        assert!(ass.contains("Dialogue: 0,0:00:05.00,0:00:06.00"));
    }

    #[test]
    fn ass_timestamp_format() {
        assert_eq!(ass_timestamp(1_000_000), "0:00:01.00");
        assert_eq!(ass_timestamp(3_500_000), "0:00:03.50");
        assert_eq!(ass_timestamp(3_723_450_000), "1:02:03.45");
    }
}

#[cfg(test)]
mod render_tests {
    use super::*;

    #[test]
    fn embedded_text_without_ass_extradata() {
        let mut engine = SubtitleEngine::new().expect("init");
        engine.set_container_track(None);
        engine.set_frame_size(640, 360);
        engine.feed_event(srt_to_ass_dialogue(0, 2_000_000, "Test"));
        assert!(!engine.render(1_000_000).unwrap().is_empty());
        assert!(engine.render(3_000_000).unwrap().is_empty());
    }

    #[test]
    fn rebuilding_ass_track_preserves_original_header_and_cues() {
        let mut engine = SubtitleEngine::new().expect("init");
        let header = build_ass_from_events(&[]).into_bytes();
        let cue = srt_to_ass_dialogue(0, 2_000_000, "Тест");
        engine.set_container_track(Some(header.clone()));
        engine.set_frame_size(640, 360);
        engine.feed_event(cue.clone());
        for mode in [SubMode::SimplifiedAss, SubMode::FullAss] {
            engine.set_mode(mode);
            assert!(!engine.render(1_000_000).unwrap().is_empty());
        }
        let Some(SubSource::Container {
            extradata, lines, ..
        }) = engine.source
        else {
            panic!("container source lost");
        };
        assert_eq!(extradata, Some(header));
        assert_eq!(lines, [cue]);
    }

    /// Изолированный прогон libass: заголовок + Dialogue -> render -> битмапы.
    #[test]
    fn libass_renders_dialogue() {
        let mut engine = SubtitleEngine::new().expect("init");
        let header = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,DejaVu Sans,64,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,3,1,2,40,40,50,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
        engine.set_container_track(Some(header.as_bytes().to_vec()));
        engine.set_frame_size(1920, 1080);
        engine
            .feed_event("Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Тест субтитров".into());
        let bitmaps = engine.render(1_000_000).expect("renderable mode");
        assert!(!bitmaps.is_empty(), "libass не отрисовал ни одного битмапа");
        assert!(bitmaps.iter().all(|b| b.w > 0 && b.h > 0));
    }

    /// Точное воспроизведение контейнерного потока: 5 событий fancy.ass,
    /// рендер в окнах 0-10 с.
    #[test]
    fn libass_container_events_all_windows() {
        let mut engine = SubtitleEngine::new().expect("init");
        let header = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nWrapStyle: 0\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,DejaVu Sans,64,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,3,1,2,2,40,40,50,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
        engine.set_container_track(Some(header.as_bytes().to_vec()));
        engine.set_frame_size(1280, 720);
        engine.feed_event("Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\blur2\\t(0,500,\\fscx150\\fscy150)}БЛЮР+АНИМАЦИЯ".into());
        engine.feed_event("Dialogue: 0,0:00:02.00,0:00:04.00,Default,,0,0,0,,{\\an8\\c&HFF00FF&}Магента{\\b1} жирный{\\b0} обычный".into());
        engine.feed_event("Dialogue: 0,0:00:04.00,0:00:06.00,Default,,0,0,0,,{\\p1}m 100 0 l 200 100 100 200 0 100{\\p0}Рисунок и текст после".into());
        engine.feed_event("Dialogue: 0,0:00:06.00,0:00:08.00,Default,,0,0,0,,{\\move(200,900,800,900,0,1000)}Движение по экрану".into());
        engine.feed_event(
            "Dialogue: 0,0:00:08.00,0:00:10.00,Default,,0,0,0,,\\Nдве{\\h}строки{\\N}тест".into(),
        );
        for (ms, label) in [
            (1000, "ev1"),
            (3000, "ev2"),
            (5000, "ev3"),
            (7000, "ev4"),
            (9000, "ev5"),
        ] {
            let bitmaps = engine.render(ms * 1000).expect("renderable");
            assert!(!bitmaps.is_empty(), "{label}: нет битмапов в окне {ms} мс");
        }
    }

    /// PlainText: чистый текст без тегов в окнах событий; render() в этом
    /// режиме всегда None; вне окон событий — None.
    #[test]
    fn plain_text_mode_strips_tags_and_respects_windows() {
        let mut engine = SubtitleEngine::new().expect("init");
        engine.set_mode(SubMode::PlainText);
        let header = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,DejaVu Sans,64,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,3,1,2,2,40,40,50,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n";
        engine.set_container_track(Some(header.as_bytes().to_vec()));
        engine.feed_event(
            "Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\an8}Привет,\\N{\\b1}мир{\\b0}!"
                .into(),
        );
        // \\h (хард-спейс) живёт в тексте вне теговых блоков — блок {\\h}
        // вырезался бы целиком как тег.
        engine.feed_event(
            "Dialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,{\\i1}Курсив\\hстрока{\\i0}".into(),
        );

        // Вне окна — None.
        assert_eq!(engine.plain_text(0), None, "до начала первого события");
        assert_eq!(engine.plain_text(6_000_000), None, "после конца последнего");

        // Окно первого события: теги вырезаны, \\N — перенос строки.
        let text = engine.plain_text(2_000_000).expect("текст в окне ev1");
        assert_eq!(text, "Привет,\nмир!");

        // Окно второго события: \\h — пробел.
        let text = engine.plain_text(4_000_000).expect("текст в окне ev2");
        assert_eq!(text, "Курсив строка");

        // Режим PlainText: растровый рендер не вызывается.
        assert!(
            engine.render(2_000_000).is_none(),
            "render() в PlainText запрещён"
        );
        assert_eq!(engine.mode(), SubMode::PlainText);
    }

    /// strip_ass_tags: граничные случаи — незакрытый блок, вложенные скобки
    /// текста, эскейпы.
    #[test]
    fn strip_ass_tags_edge_cases() {
        // Незакрытый блок: всё после '{' выбрасывается (libass сделал бы то же).
        assert_eq!(strip_ass_tags("текст {незакрыт"), "текст ");
        // Текст с фигурными скобками вне блоков не искажается.
        assert_eq!(strip_ass_tags("a{b}c"), "ac");
        assert_eq!(strip_ass_tags("{\\pos(1,2)}начало"), "начало");
        // Множественные эскейпы подряд.
        assert_eq!(strip_ass_tags("A\\N\\hB"), "A\n B");
        // Пустая строка и только теги.
        assert_eq!(strip_ass_tags(""), "");
        assert_eq!(strip_ass_tags("{\\an2}{\\an8}"), "");
    }
}
