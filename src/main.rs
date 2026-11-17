//! Точка входа media-player (Этап 2: аудио, роутер медиа, HUD).
//!
//! Поднимает окно Slint (`background: transparent` - инвариант AGENT.md №1),
//! подключает underlay-рендер libplacebo через `set_rendering_notifier`
//! (RenderingState::BeforeRendering). Роутер классифицирует открытые файлы
//! (Image/Audio/Video) и строит смешанный плейлист по родительской папке;
//! аудио декодируется symphonia в выделенном потоке и выводится через cpal
//! (изображения и symphonia-аудио FFmpeg НЕ инициализируют - инвариант №2).
//!
//! Энергосбережение: постоянных таймеров нет - таймеры живут только пока
//! есть работа (декодирование, играющий трек); HUD скрывается одним
//! SingleShot-таймером через 2.5 с неактивности мыши, а таймлайн обновляется
//! только при видимом HUD и играющем треке.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod audio;
mod batch;
mod clipboard;
mod dialog;
mod files;
mod gallery;
mod image_editor;
mod media;
mod paths;
mod player;
mod prof;
mod render;
mod router;
mod settings;

use slint::SharedString;
slint::include_modules!();

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use winit::window::{Cursor, CursorIcon};

/// Канал декодирования: рабочий поток -> UI-поток (изображения и обложки).
type DecodeResult = anyhow::Result<render::image_pass::DecodedImage>;

/// Позднее связывание замыканий запуска (open_path нужен до определения
/// audio_poll, а тот - до заполнения слота).
type LateFnSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Слот с аргументом: позднее связывание open_image(PathBuf) для слайдшоу.
type LatePathFnSlot = Rc<RefCell<Option<Rc<dyn Fn(PathBuf)>>>>;

/// Открыть файл через диалог (кнопка HUD / клавиша O).
///
/// Первый фильтр - объединённый «Все медиафайлы»: он выбирается в проводнике
/// по умолчанию (первый в списке у всех бэкендов - zenity/kdialog/GTK/rfd),
/// чтобы сразу были видны и видео, и аудио, и картинки. Расширения - те же
/// константы, что и в `router::classify` (единый источник истины).
fn pick_file() -> Option<PathBuf> {
    let all_exts: Vec<&str> = router::VIDEO_EXTS
        .iter()
        .chain(router::AUDIO_EXTS)
        .chain(router::IMAGE_EXTS)
        .copied()
        .collect();
    let path = dialog::pick_file(
        "Открыть медиафайл",
        &[
            ("Все медиафайлы", all_exts.as_slice()),
            ("Изображения", router::IMAGE_EXTS),
            ("Аудио", router::AUDIO_EXTS),
            ("Видео", router::VIDEO_EXTS),
        ],
    );
    if path.is_none() {
        tracing::info!(target: "app", "диалог открытия файла отменён");
    }
    path
}

/// Формат времени «M:SS» / «H:MM:SS» из микросекунд.
fn fmt_time(us: u64) -> String {
    let total = us / 1_000_000;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Выбор субтитровой дорожки (панель настроек).
#[derive(Debug, Clone, PartialEq, Default)]
enum SubSelection {
    /// Авто: лучшая дорожка контейнера.
    #[default]
    Auto,
    /// Без субтитров.
    Off,
    /// Конкретная дорожка контейнера (индекс потока).
    Container(usize),
    /// Внешний файл рядом с видео.
    External,
}

/// Предпочтения воспроизведения видео (дорожки + состояние контейнера).
#[derive(Debug, Clone, Default)]
struct VideoPrefs {
    /// Выбранная аудиодорожка (индекс потока; None - лучшая).
    audio: Option<usize>,
    /// Выбранные субтитры.
    sub: SubSelection,
    /// Аудио- и субтитровые дорожки текущего контейнера.
    audio_streams: Vec<media::video_dec::StreamInfo>,
    sub_streams: Vec<media::video_dec::StreamInfo>,
    /// Внешний субтитровый файл найден.
    has_external: bool,
    /// Текущий путь видео (для переоткрытия при смене дорожки).
    path: Option<PathBuf>,
}

impl VideoPrefs {
    /// Опции открытия из текущих предпочтений.
    fn to_options(&self) -> media::video_dec::VideoOpenOptions {
        media::video_dec::VideoOpenOptions {
            hwaccel: settings::global().hwaccel(),
            audio_pref: self.audio,
            sub_pref: match self.sub {
                SubSelection::Auto => None,
                SubSelection::Off | SubSelection::External => Some(None),
                SubSelection::Container(i) => Some(Some(i)),
            },
        }
    }

    /// Описание аудиодорожки для ComboBox.
    fn audio_label(&self, info: &media::video_dec::StreamInfo) -> String {
        let mut parts = Vec::new();
        if !info.title.is_empty() {
            parts.push(info.title.clone());
        }
        if !info.language.is_empty() {
            parts.push(format!("[{}]", info.language));
        }
        if !info.codec.is_empty() {
            parts.push(format!("({})", info.codec));
        }
        if parts.is_empty() {
            format!("Дорожка {}", info.index)
        } else {
            parts.join(" ")
        }
    }
}

/// Текущий медиафайл (путь + вид) - источник характеристик для панели «ⓘ».
type CurrentMedia = Rc<RefCell<Option<(PathBuf, router::MediaKind)>>>;

/// Характеристики аудиодорожки из события `Started` (аудио-файлы и аудио
/// из видео-контейнера).
type AudioInfoSlot = Rc<RefCell<Option<media::audio_dec::TrackInfo>>>;

/// Размер файла в человекочитаемом виде (Б / КБ / МБ / ГБ).
fn fmt_size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} ГБ", bytes as f64 / (1 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.2} МБ", bytes as f64 / (1 << 20) as f64)
    } else if bytes >= 1024 {
        format!("{:.1} КБ", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} Б")
    }
}

/// Битрейт в человекочитаемом виде (None - «неизвестно»).
fn fmt_bitrate(bps: Option<u64>) -> String {
    match bps {
        Some(b) if b > 0 => {
            if b >= 1_000_000 {
                format!("{:.2} Мбит/с", b as f64 / 1.0e6)
            } else if b >= 1000 {
                format!("{:.0} кбит/с", b as f64 / 1.0e3)
            } else {
                format!("{b} бит/с")
            }
        }
        _ => "неизвестно".to_string(),
    }
}

/// Описание каналов аудио (1 - моно, 2 - стерео, N - «N кан.»).
fn fmt_channels(ch: u16) -> String {
    match ch {
        0 => "неизвестно".to_string(),
        1 => "моно".to_string(),
        2 => "стерео".to_string(),
        n => format!("{n} кан."),
    }
}

/// Строка строки панели «ⓘ» (пара «подпись - значение»).
fn info_row(label: impl Into<SharedString>, value: impl Into<SharedString>) -> InfoRow {
    InfoRow {
        label: label.into(),
        value: value.into(),
        header: false,
    }
}

/// Заголовок секции панели «ⓘ».
fn info_header(label: &str) -> InfoRow {
    InfoRow {
        label: label.into(),
        value: "".into(),
        header: true,
    }
}

/// Статус аппаратного декодирования - ФАКТ активного режима: флаг сессии
/// сбрасывается при бесшовном откате HW->SW, поэтому панель всегда честна.
fn hw_status(hw_flag: bool) -> String {
    if hw_flag {
        let backend = match media::hwaccel::backend_name() {
            "vaapi" => "VA-API",
            "d3d11va" => "D3D11VA",
            other => other,
        };
        format!("активен ({backend})")
    } else {
        "Software (программный)".to_string()
    }
}

/// Соотношение сторон: «16:9» при «красивых» числах (НОД, знаменатель ≤ 20),
/// иначе десятичное «1.74:1».
fn aspect_ratio_str(w: u32, h: u32) -> String {
    if w == 0 || h == 0 {
        return "-".to_string();
    }
    let (a, b) = (w as u64, h as u64);
    let gcd = |mut x: u64, mut y: u64| {
        while y != 0 {
            (x, y) = (y, x % y);
        }
        x
    };
    let g = gcd(a, b).max(1);
    let (ra, rb) = (a / g, b / g);
    if rb <= 20 && ra <= 64 {
        format!("{ra}:{rb}")
    } else {
        format!("{:.2}:1", a as f64 / b as f64)
    }
}

/// Собрать строки панели «Характеристики медиа» по типу открытого файла.
/// Все данные уже прочитаны рабочими потоками (инвариант №3): UI-поток
/// диска не касается.
#[allow(clippy::too_many_arguments)]
fn build_info_rows(
    path: &Path,
    kind: router::MediaKind,
    image: Option<render::image_pass::ImageInfoSnapshot>,
    video: Option<media::video_dec::VideoInfo>,
    video_streams: Option<media::video_dec::StreamLists>,
    video_hw: Option<bool>,
    shown_pix_fmt: Option<String>,
    audio: Option<&media::audio_dec::TrackInfo>,
) -> Vec<InfoRow> {
    let mut rows = Vec::new();
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| path.to_str().unwrap_or("-"));

    match kind {
        router::MediaKind::Image => {
            rows.push(info_header("Изображение"));
            rows.push(info_row("Файл", file_name));
            rows.push(info_row("Путь", path.display().to_string()));
            if let Some(img) = image {
                rows.push(info_row(
                    "Разрешение",
                    format!("{} × {} px", img.width, img.height),
                ));
                let mp = img.width as f64 * img.height as f64 / 1.0e6;
                rows.push(info_row("Мегапиксели", format!("{mp:.1} Мп")));
                if !img.format.is_empty() {
                    rows.push(info_row("Формат", img.format.clone()));
                }
                let depth = if img.hdr {
                    format!("{} бит (HDR, линейный свет)", img.bit_depth)
                } else {
                    format!("{} бит", img.bit_depth)
                };
                rows.push(info_row("Глубина цвета", depth));
                rows.push(info_row("Тайлов на GPU", img.tiles.to_string()));
                if img.file_size > 0 {
                    rows.push(info_row("Размер на диске", fmt_size(img.file_size)));
                }
                // Всегда доступные характеристики (даже без EXIF).
                rows.push(info_row(
                    "Соотношение сторон",
                    aspect_ratio_str(img.width, img.height),
                ));
                let model = if img.channels.is_empty() { "неизвестна" } else { &img.channels };
                rows.push(info_row(
                    "Цветовая модель",
                    format!("{model}, альфа-канал: {}", if img.alpha { "есть" } else { "нет" }),
                ));
                rows.push(info_row(
                    "Встроенный ICC-профиль",
                    img.icc_name
                        .clone()
                        .unwrap_or_else(|| "Не встроен (sRGB)".to_string()),
                ));
                if let Some(parent) = path.parent() {
                    rows.push(info_row("Папка", parent.display().to_string()));
                }
                if !img.mtime.is_empty() {
                    rows.push(info_row("Дата изменения файла", img.mtime.clone()));
                }
                // Расширение/имя против реальной сигнатуры - только если
                // расходятся (файл с «неправильным» расширением).
                if !img.signature.is_empty()
                    && !img.signature.contains("неизвестн")
                    && img.signature != img.format
                {
                    rows.push(info_row(
                        "Расширение / сигнатура",
                        format!("{} ≠ {} (не совпадают)", img.format, img.signature),
                    ));
                }
                // EXIF: секции «Съёмка» / «Файл и цвет» / «Геометка».
                const SHOOTING: &[&str] = &[
                    "Камера",
                    "Модель камеры",
                    "Производитель объектива",
                    "Объектив",
                    "Фокусное расстояние",
                    "Диафрагма",
                    "Выдержка",
                    "Чувствительность",
                    "Экспокоррекция",
                    "Вспышка",
                    "Баланс белого",
                    "Дата съёмки",
                ];
                const FILE_COLOR: &[&str] = &["Цветовое пространство", "Дата изменения"];
                let mut shooting = false;
                let mut file_color = false;
                for (label, value) in &img.exif {
                    if label == "Координаты" {
                        continue; // Геометка - отдельной секцией ниже
                    }
                    let section = if SHOOTING.contains(&label.as_str()) {
                        "Съёмка"
                    } else if FILE_COLOR.contains(&label.as_str()) {
                        "Файл и цвет"
                    } else {
                        "Прочее"
                    };
                    match section {
                        "Съёмка" if !shooting => {
                            rows.push(info_header("Съёмка"));
                            shooting = true;
                        }
                        "Файл и цвет" if !file_color => {
                            rows.push(info_header("Файл и цвет"));
                            file_color = true;
                        }
                        _ => {}
                    }
                    rows.push(info_row(label, value.clone()));
                }
                // Явная строка при пустом EXIF (заголовок секции - как при
                // наличии данных).
                if !img.exif.iter().any(|(l, _)| l == "Камера" || l == "Модель камеры") {
                    rows.push(info_header("Съёмка"));
                    rows.push(info_row("EXIF-данные камеры", "отсутствуют"));
                }
                if let Some(gps) = media::exif::gps_coords(&img.exif) {
                    rows.push(info_header("Геометка"));
                    rows.push(info_row(
                        "Координаты",
                        format!("{:.6}, {:.6}", gps.lat, gps.lon),
                    ));
                    if let Some(alt) = gps.altitude {
                        rows.push(info_row("Высота", format!("{alt:.0} м")));
                    }
                }
            }
        }
        router::MediaKind::Audio => {
            rows.push(info_header("Аудио"));
            rows.push(info_row("Файл", file_name));
            rows.push(info_row("Путь", path.display().to_string()));
            if let Some(a) = audio {
                rows.push(info_row("Формат / кодек", a.codec.clone()));
                if let Some(dur) = a.duration_us {
                    rows.push(info_row("Длительность", fmt_time(dur)));
                }
                rows.push(info_row("Частота дискретизации", format!("{} Гц", a.sample_rate)));
                rows.push(info_row("Каналы", fmt_channels(a.channels)));
                rows.push(info_row("Битрейт (примерно)", fmt_bitrate(a.bitrate())));
                if a.file_size > 0 {
                    rows.push(info_row("Размер файла", fmt_size(a.file_size)));
                }
                for (label, value) in &a.tags {
                    rows.push(info_row(label, value.clone()));
                }
            }
        }
        router::MediaKind::Video => {
            rows.push(info_header("Видео"));
            rows.push(info_row("Файл", file_name));
            rows.push(info_row("Путь", path.display().to_string()));
            if let Some(v) = video {
                if !v.container.is_empty() {
                    rows.push(info_row("Контейнер", v.container.clone()));
                }
                if !v.vcodec.is_empty() {
                    rows.push(info_row("Видеокодек", v.vcodec.clone()));
                }
                rows.push(info_row("Разрешение", format!("{} × {} px", v.width, v.height)));
                if v.fps > 0.0 {
                    rows.push(info_row("Частота кадров", format!("{:.3} FPS", v.fps)));
                }
                let pix = shown_pix_fmt.unwrap_or(v.pix_fmt.clone());
                if !pix.is_empty() {
                    rows.push(info_row("Пиксельный формат", pix.clone()));
                }
                if !v.color.is_empty() {
                    rows.push(info_row("Цвет / HDR", v.color.clone()));
                }
                if let Some(hw) = video_hw {
                    rows.push(info_row("HWAccel", hw_status(hw)));
                }
                if v.rotation_deg.abs() > 0.5 {
                    rows.push(info_row("Поворот", format!("{}°", v.rotation_deg)));
                }
                if let Some(dur) = v.duration_us {
                    rows.push(info_row("Длительность", fmt_time(dur)));
                }
                rows.push(info_row("Битрейт", fmt_bitrate(v.bitrate_bps)));

                if let Some(streams) = video_streams {
                    if !streams.audio.is_empty() {
                        rows.push(info_header("Аудиодорожки"));
                        for s in &streams.audio {
                            rows.push(info_row(
                                format!("Дорожка {}", s.index),
                                audio_track_desc(s),
                            ));
                        }
                    }
                    if !streams.subs.is_empty() {
                        rows.push(info_header("Субтитры"));
                        for s in &streams.subs {
                            rows.push(info_row(
                                format!("Дорожка {}", s.index),
                                sub_track_desc(s),
                            ));
                        }
                    }
                }
            }
        }
    }
    rows
}

/// Описание аудиодорожки контейнера (кодек, язык, каналы, частота).
fn audio_track_desc(s: &media::video_dec::StreamInfo) -> String {
    let mut parts = Vec::new();
    if !s.title.is_empty() {
        parts.push(s.title.clone());
    }
    if !s.language.is_empty() {
        parts.push(format!("[{}]", s.language));
    }
    if !s.codec.is_empty() {
        parts.push(s.codec.clone());
    }
    if s.sample_rate > 0 {
        parts.push(format!("{} Гц", s.sample_rate));
    }
    if s.channels > 0 {
        parts.push(fmt_channels(s.channels));
    }
    if parts.is_empty() {
        format!("поток {}", s.index)
    } else {
        parts.join(" · ")
    }
}

/// Описание субтитровой дорожки (кодек, язык).
fn sub_track_desc(s: &media::video_dec::StreamInfo) -> String {
    let mut parts = Vec::new();
    if !s.language.is_empty() {
        parts.push(format!("[{}]", s.language));
    }
    if !s.codec.is_empty() {
        parts.push(s.codec.clone());
    }
    if !s.title.is_empty() {
        parts.push(s.title.clone());
    }
    if parts.is_empty() {
        format!("поток {}", s.index)
    } else {
        parts.join(" · ")
    }
}

/// Панель «ⓘ» -> плоский текст для буфера обмена («подпись: значение»,
/// секции отдельными строками, перед секцией пустая строка).
fn info_rows_to_text(rows: &[InfoRow]) -> String {
    let mut out = String::new();
    for row in rows {
        if row.header {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&row.label);
            out.push(':');
        } else {
            out.push_str(&row.label);
            out.push_str(": ");
            out.push_str(&row.value);
        }
        out.push('\n');
    }
    out
}

/// Обновить строки панели «Характеристики медиа» из текущего состояния
/// рендера/плеера. Все данные уже прочитаны рабочими потоками (инвариант
/// №3) - UI-поток диска не касается. GPS-геометка - в отдельный слот для
/// кнопок «Открыть на карте» / «Копировать координаты».
fn refresh_info_panel(
    ui: &MainWindow,
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    current_media: &CurrentMedia,
    audio_info: &AudioInfoSlot,
    gps_slot: &Rc<RefCell<Option<media::exif::GpsCoords>>>,
) {
    let Some((path, kind)) = current_media.borrow().clone() else { return };
    let image = renderer.borrow().image_pass().info_snapshot();
    // GPS: только для изображений (координаты разбираются из EXIF-тегов).
    *gps_slot.borrow_mut() = match &image {
        Some(img) if kind == router::MediaKind::Image => media::exif::gps_coords(&img.exif),
        _ => None,
    };
    ui.set_has_gps(gps_slot.borrow().is_some());
    let (video, streams, hw) = player
        .borrow()
        .video_session()
        .map_or((None, None, None), |s| {
            (
                Some(s.info.clone()),
                Some(media::video_dec::StreamLists {
                    audio: s.streams.audio.clone(),
                    subs: s.streams.subs.clone(),
                }),
                Some(s.hw_flag.load(std::sync::atomic::Ordering::Relaxed)),
            )
        });
    let shown_pix = renderer
        .borrow()
        .video_pass()
        .shown_pix_fmt()
        .map(str::to_string);
    let rows = build_info_rows(
        &path,
        kind,
        image,
        video,
        streams,
        hw,
        shown_pix,
        audio_info.borrow().as_ref(),
    );
    ui.set_info_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
}

/// Заполнить модели дорожек панели настроек и синхронизировать значения
/// пресетов из глобальных настроек.
fn refresh_settings_panel(ui: &MainWindow, prefs: &VideoPrefs) {
    let g = settings::global();
    // Аудио: «По умолчанию» + список дорожек.
    let mut audio: Vec<SharedString> = vec!["По умолчанию".into()];
    audio.extend(prefs.audio_streams.iter().map(|s| prefs.audio_label(s).into()));
    ui.set_audio_tracks(slint::ModelRc::new(slint::VecModel::from(audio)));
    ui.set_audio_track_index(prefs.audio.map_or(
        0,
        |idx| {
            prefs
                .audio_streams
                .iter()
                .position(|s| s.index == idx)
                .map_or(0, |p| p + 1) as i32
        },
    ));

    // Субтитры: «Авто», «Отключены», дорожки контейнера, внешний файл.
    let mut subs: Vec<SharedString> = vec!["Авто".into(), "Отключены".into()];
    subs.extend(prefs.sub_streams.iter().map(|s| {
        let mut label = prefs.audio_label(s);
        if label.is_empty() {
            label = format!("Дорожка {}", s.index);
        }
        label.into()
    }));
    if prefs.has_external {
        subs.push("Внешний файл".into());
    }
    ui.set_sub_tracks(slint::ModelRc::new(slint::VecModel::from(subs)));
    let sub_index: i32 = match prefs.sub {
        SubSelection::Auto => 0,
        SubSelection::Off => 1,
        SubSelection::Container(idx) => prefs
            .sub_streams
            .iter()
            .position(|s| s.index == idx)
            .map_or(0, |p| p as i32 + 2),
        SubSelection::External => (2 + prefs.sub_streams.len()) as i32,
    };
    ui.set_sub_track_index(sub_index);
    ui.set_sub_mode_index(g.sub_mode() as u8 as i32);
    ui.set_quality_index(g.quality() as u8 as i32);
    ui.set_deband(g.deband());
    ui.set_dither(g.dither());
    ui.set_hwaccel(g.hwaccel());
    ui.set_shader_count(g.shader_paths().len() as i32);
    ui.set_icc_path(
        g.icc_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
            .into(),
    );
}

/// Готовый кэш миниатюр ленты: путь → (slint-изображение, raw RGBA thumbnail для быстрого предпросмотра при удержании стрелки).
pub struct CachedThumb {
    pub image: slint::Image,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<render::image_edit::Pixels>,
}
type ThumbCache = Rc<RefCell<HashMap<PathBuf, CachedThumb>>>;

#[derive(Default, Clone)]
struct NavProfile {
    start: Option<Instant>,
    path: PathBuf,
    cached: bool,
    miss_reason: Option<&'static str>,
    cache_lookup_us: u64,
    ui_sync_us: u64,
    decode_ms: Option<f64>,
    bg_thumb_ms: Option<f64>,
}

/// Пересобрать модель ленты миниатюр из плейлиста (дёшево: пути + готовые
/// изображения; декодирования в UI-потоке нет).
fn sync_filmstrip(
    ui: &MainWindow,
    playlist: &Rc<RefCell<router::Playlist>>,
    thumbs: &ThumbCache,
) {
    let pl = playlist.borrow();
    let thumbs = thumbs.borrow();
    let items: Vec<FilmstripItem> = pl
        .items()
        .iter()
        .enumerate()
        .map(|(i, m)| FilmstripItem {
            path: m.path.display().to_string().into(),
            name: m
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?")
                .to_string()
                .into(),
            kind: match m.kind {
                router::MediaKind::Image => 0,
                router::MediaKind::Audio => 1,
                router::MediaKind::Video => 2,
            },
            thumb: thumbs.get(&m.path).map(|t| t.image.clone()).unwrap_or_default(),
            current: i == pl.position(),
        })
        .collect();
    ui.set_filmstrip_items(slint::ModelRc::new(slint::VecModel::from(items)));
    ui.set_filmstrip_current(pl.position() as i32);
}

/// Запросить декод миниатюр видимого окна ленты (±40 вокруг текущего
/// индекса, только изображения). Возвращает число НОВЫХ запросов -
/// вызывающий взводит aux-таймер. Декод - в фоне ПОСЛЕ первого кадра
/// (инвариант холодного старта); UI-поток диска не касается.
fn request_thumbs(
    playlist: &Rc<RefCell<router::Playlist>>,
    thumbs: &ThumbCache,
    in_flight: &Rc<RefCell<HashSet<PathBuf>>>,
    pending: &Rc<Cell<usize>>,
    first_frame: &Rc<Cell<bool>>,
    jobs_tx: &crossbeam_channel::Sender<PathBuf>,
) -> usize {
    if !first_frame.get() {
        return 0;
    }
    let pl = playlist.borrow();
    let thumbs = thumbs.borrow();
    let pos = pl.position();
    let lo = pos.saturating_sub(40);
    let hi = (pos + 40).min(pl.len());
    let mut requested = 0usize;
    for i in lo..hi {
        let m = &pl.items()[i];
        if m.kind != router::MediaKind::Image || thumbs.contains_key(&m.path) {
            continue;
        }
        if !in_flight.borrow_mut().insert(m.path.clone()) {
            continue; // декод уже идёт
        }
        if jobs_tx.send(m.path.clone()).is_ok() {
            requested += 1;
        }
    }
    pending.set(pending.get() + requested);
    if requested > 0 {
        tracing::debug!(target: "app", requested, window = pos, "лента: заявки на миниатюры видимого окна");
    }
    requested
}

/// Фоновая предзагрузка соседних фото (±2, LRU на 5): генерация отменяет
/// неактуальные задачи при быстром листании. Вызывается из poll-цикла
/// ПОСЛЕ применения декода (первый кадр уже показан - инвариант старта).
fn spawn_prefetch(
    cache: &Arc<gallery::PrefetchCache>,
    playlist: &Rc<RefCell<router::Playlist>>,
    current_media: &CurrentMedia,
    first_frame: &Rc<Cell<bool>>,
) {
    if !first_frame.get() {
        return;
    }
    let Some(cur) = current_media
        .borrow()
        .as_ref()
        .filter(|(_, k)| *k == router::MediaKind::Image)
        .map(|(p, _)| p.clone())
    else {
        return;
    };
    let paths: Vec<PathBuf> = {
        let pl = playlist.borrow();
        pl.items()
            .iter()
            .filter(|m| m.kind == router::MediaKind::Image)
            .map(|m| m.path.clone())
            .collect()
    };
    // Новое поколение: задачи прошлых переключений перестают быть нужными при смене фото.
    cache.prepare_for_target(&cur);
    let neighbors = cache.missing_neighbors(&paths, &cur, 2);
    if !neighbors.is_empty() {
        tracing::debug!(target: "app", count = neighbors.len(), current = %cur.display(), "предзагрузка: задачи соседей (+1, +2, -1, -2)");
    }
    for p in neighbors {
        if !cache.mark_in_flight(&p) {
            continue;
        }
        let cache = Arc::clone(cache);
        let stamp = cache.generation().load(std::sync::atomic::Ordering::Relaxed);
        std::thread::spawn(move || {
            match crate::render::image_pass::decode_image_proxy(&p) {
                Ok(img) => {
                    // put отбрасывает результат устаревшей генерации.
                    cache.put(img, stamp);
                }
                Err(err) => {
                    tracing::warn!(target: "app", path = %p.display(), error = %err, "предзагрузка не удалась");
                }
            }
        });
    }
}

/// Замер VmRSS текущего процесса из /proc/self/status.
fn log_vm_rss(tag: &str) {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("VmRSS:") {
                tracing::info!(target: "app", "[RAM] {tag}: {line}");
                eprintln!("[RAM] {tag}: {line}");
                break;
            }
        }
    }
}

/// 1-слотовый mailbox для фонового декодирования изображений.
struct ImageMailbox {
    request: std::sync::Mutex<Option<(PathBuf, u64)>>,
    cond: std::sync::Condvar,
    generation: Arc<AtomicU64>,
    last_shown_gen: Arc<AtomicU64>,
}


/// URL карты OpenStreetMap по GPS-координатам.
fn osm_url(gps: &media::exif::GpsCoords) -> String {
    format!(
        "https://www.openstreetmap.org/?mlat={:.6}&mlon={:.6}#map=16/{:.6}/{:.6}",
        gps.lat, gps.lon, gps.lat, gps.lon
    )
}

/// Синхронизация пикера «Свой цвет» (панель «Фон»): каналы, hex-поле и
/// предпросмотр из RGB.
fn sync_bg_picker(ui: &MainWindow, r: u8, g: u8, b: u8) {
    ui.set_bg_r(r as i32);
    ui.set_bg_g(g as i32);
    ui.set_bg_b(b as i32);
    ui.set_bg_custom_color(format!("#{r:02X}{g:02X}{b:02X}").into());
    ui.set_bg_preview(slint::Color::from_rgb_u8(r, g, b));
}

/// Применить «свой цвет» фона из готового hex (пикер): каналы + предпросмотр
/// + немедленное применение к рендеру (режим 3).
fn apply_bg_custom(
    ui: &MainWindow,
    editor: &Rc<RefCell<image_editor::ImageEditor>>,
    hex: &str,
) {
    let Some((r, g, b)) = image_editor::parse_hex_color(hex) else { return };
    let (r, g, b) = (
        (r * 255.0).round().clamp(0.0, 255.0) as u8,
        (g * 255.0).round().clamp(0.0, 255.0) as u8,
        (b * 255.0).round().clamp(0.0, 255.0) as u8,
    );
    sync_bg_picker(ui, r, g, b);
    editor.borrow_mut().set_bg_mode(3, hex);
    ui.set_bg_mode_index(3);
}

/// Диагностика KOMA_DIAG=keep-ui: автоскрытие HUD отключено (дампы UI
/// поверх живого кадра без имитации движения мыши).
static DIAG_KEEP_UI: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("KOMA_DIAG").as_deref() == Ok("keep-ui")
});

/// Взвести SingleShot-таймер автоскрытия HUD (2.5 с без движения мыши).
/// Если курсор стоит над панелью управления - скрытие откладывается
/// (перевзводим таймер).
fn arm_hud_hide(timer: &Rc<slint::Timer>, weak: &slint::Weak<MainWindow>) {    let cb_timer = Rc::clone(timer);
    let cb_weak = weak.clone();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(2500),
        move || {
            let Some(ui) = cb_weak.upgrade() else { return };
            // Открытая панель редактора/тулбара/поповер/контекстное меню/окно
            // форматов удерживают HUD: нельзя скрыть из-под взаимодействующего
            // пользователя (лента и тулбар скрываются ВМЕСТЕ через hud-visible).
            if *DIAG_KEEP_UI
                || ui.get_hud_hover()
                || ui.get_crop_open()
                || ui.get_color_open()
                || ui.get_bg_open()
                || ui.get_resize_open()
                || ui.get_save_open()
                || ui.get_ctx_open()
                || ui.get_eyedropper_picked()
                || ui.get_trans_popover_open()
                || ui.get_view_popover_open()
                || ui.get_file_popover_open()
            {
                // Курсор на панели управления или активная панель - отложить скрытие.
                arm_hud_hide(&cb_timer, &cb_weak);
            } else {
                ui.set_hud_visible(false);
                ui.window().request_redraw();
            }
        },
    );
}

/// Один тик таймера видео (Repeating, 8 мс): субтитры, HUD-таймлайн (~30 Гц)
/// и запрос перерисовки, когда кадр «на время» ([`render::video_pass::VideoPass::redraw_delay`]).
///
/// Тик не владеет планированием (без перевзвода цепочки): нестабильность
/// SingleShot-цепочки давала дыры в BeforeRendering до 0.5-0.7 с. На
/// паузе/конце `redraw_delay` возвращает `None` - redraw не запрашивается.
fn video_tick(
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    weak: &slint::Weak<MainWindow>,
    hud_last: &Rc<Cell<Option<Instant>>>,
) {
    let Some(ui) = weak.upgrade() else { return };
    // Чистый текст субтитров (Plain Text) - опрос в UI.
    let text = renderer
        .borrow()
        .video_pass()
        .subtitle_text()
        .unwrap_or_default();
    if ui.get_subtitle_text() != text {
        ui.set_subtitle_text(text.into());
    }
    // HUD-таймлайн при активном видео: ~30 Гц (аудио-poll даёт лишь ~12 Гц -
    // бегунок прогресса прыгал рывками).
    if ui.get_hud_visible() && ui.get_playing() {
        let now = Instant::now();
        let due = hud_last
            .get()
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(33));
        if due
            && let Some(us) = player.borrow().position_us()
        {
            ui.set_position_sec(us as f32 / 1.0e6);
            ui.set_position_text(fmt_time(us).into());
            hud_last.set(Some(now));
        }
    }
    // Перерисовка под момент показа следующего кадра: ZERO - кадр «на время»
    // или гейт старта; положительная - ждём (следующий тик проверит снова).
    let delay = renderer.borrow_mut().video_pass_mut().redraw_delay();
    if let Some(delay) = delay
        && delay.is_zero()
    {
        ui.window().request_redraw();
    }
}

fn main() -> anyhow::Result<()> {
    // Условный ноль времени старта: первая строка main(). Далее все фазы
    // старта фиксируются лёгкими метками prof::mark (breakdown печатается
    // после первого завершённого кадра - см. Renderer::notify).
    prof::init();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    prof::mark("main: трассировка инициализирована");

    // ---- Ранний декод CLI-изображения (t = 0) и 1-слотовый mailbox декодера ----
    // Канал декодирования создаётся до окна: если в CLI передано изображение,
    // zune-image декодирует его ПАРАЛЛЕЛЬНО созданию окна и OpenGL-контекста
    // (результат уходит в общий канал, UI заберёт его первым poll-тиком).
    let image_generation = Arc::new(AtomicU64::new(0));
    let (decode_tx, decode_rx) = crossbeam_channel::bounded::<(u64, DecodeResult)>(4);
    let cli_arg = std::env::args().nth(1).map(PathBuf::from);
    let early_decode = cli_arg
        .as_ref()
        .is_some_and(|p| router::classify(p) == Some(router::MediaKind::Image));
    if early_decode {
        let path = cli_arg.clone().expect("проверено выше");
        let tx = decode_tx.clone();
        std::thread::spawn(move || {
            tracing::info!(target: "app", path = %path.display(), "ранний декод изображения (до окна)");
            let result = render::image_pass::decode_image_file(&path);
            prof::mark_once("decode: изображение декодировано (zune-image, ранний старт)");
            // Отправляем даже при ошибке - UI покажет статус (поколение 0).
            let _ = tx.send((0, result));
        });
    }

    // Счётчик последнего реально показанного поколения изображения на экране.
    // Позволяет фоновому декодеру не выбрасывать готовый кадр при зажатой стрелке,
    // пока не показан более новый кадр (живое плавное листание).
    let last_shown_gen = Arc::new(AtomicU64::new(0));

    // Выделенный фоновый воркер с 1-слотовым mailbox и atomic generation.
    // При быстром листании новые запросы перезаписывают unstarted,
    // а результат отправляется, пока не показан более новый кадр.
    let image_mailbox = Arc::new(ImageMailbox {
        request: std::sync::Mutex::new(None),
        cond: std::sync::Condvar::new(),
        generation: Arc::clone(&image_generation),
        last_shown_gen: Arc::clone(&last_shown_gen),
    });
    {
        let mailbox = Arc::clone(&image_mailbox);
        let tx = decode_tx.clone();
        std::thread::Builder::new()
            .name("image-decoder".into())
            .spawn(move || {
                loop {
                    let (path, gen_id) = {
                        let mut req = mailbox.request.lock().unwrap();
                        while req.is_none() {
                            req = mailbox.cond.wait(req).unwrap();
                        }
                        req.take().unwrap()
                    };
                    if gen_id <= mailbox.last_shown_gen.load(Ordering::SeqCst) {
                        continue;
                    }
                    tracing::info!(target: "app", path = %path.display(), gen = gen_id, "декодирование изображения (mailbox)");
                    let result = render::image_pass::decode_image_file(&path);
                    prof::mark_once("decode: изображение декодировано (zune-image)");
                    if gen_id <= mailbox.last_shown_gen.load(Ordering::SeqCst) {
                        tracing::info!(target: "app", gen = gen_id, "кадр устарел во время декода, отбрасываем");
                        continue;
                    }
                    let _ = tx.send((gen_id, result));
                }
            })
            .expect("spawn image-decoder");
    }

    let ui = MainWindow::new()?;
    log_vm_rss("пустое окно");
    prof::mark("ui: окно Slint создано (включая компиляцию UI)");

    let audio_device = audio::output::AudioOutput::default_device_name();
    prof::mark("audio: имя устройства по умолчанию (cpal)");
    tracing::info!(
        device = audio_device.as_deref().unwrap_or("<нет>"),
        "аудиовыход по умолчанию"
    );

    // ---- Рендер-пайплайн (libplacebo underlay) ----
    let renderer = Rc::new(RefCell::new(render::Renderer::new()));
    // Слабая ссылка на окно: геометрия стеклянных панелей + индикатор масштаба.
    renderer.borrow_mut().set_ui(ui.as_weak());
    // Редактор изображений: undo/воркеры/оркестрация (см. image_editor.rs).
    let editor = image_editor::ImageEditor::new(Rc::clone(&renderer), ui.as_weak());
    // Плейлист объявлен до poll-цикла: готовые сканы из фонового потока
    // применяются в poll/audio_poll (см. spawn_playlist_scan).
    let playlist: Rc<RefCell<router::Playlist>> = Rc::new(RefCell::new(router::Playlist::default()));
    let nav_profile: Rc<RefCell<Option<NavProfile>>> = Rc::new(RefCell::new(None));
    ui.window().set_rendering_notifier({
        let renderer = Rc::clone(&renderer);
        let nav_prof = Rc::clone(&nav_profile);
        move |state, api| {
            let is_after_rendering = matches!(state, slint::RenderingState::AfterRendering);
            renderer.borrow_mut().notify(state, api);
            if is_after_rendering
                && let Some(prof) = nav_prof.borrow_mut().take()
            {
                    let total_dur = prof.start.map_or(Duration::ZERO, |s| s.elapsed());
                    let upload_dur = renderer.borrow().image_pass().last_upload_duration().unwrap_or(Duration::ZERO);
                    let total_ms = total_dur.as_secs_f64() * 1000.0;
                    let cache_ms = prof.cache_lookup_us as f64 / 1000.0;
                    let ui_ms = prof.ui_sync_us as f64 / 1000.0;
                    let upload_ms = upload_dur.as_secs_f64() * 1000.0;
                    if prof.cached {
                        let render_frame_ms = (total_ms - (cache_ms + ui_ms + upload_ms)).max(0.0);
                        tracing::info!(
                            target: "app",
                            "[NAV_TIMING] target: {}, cached: true, TOTAL: {:.2} ms (cache_get: {:.3} ms, ui_sync: {:.3} ms, pl_tex_upload: {:.2} ms, render_frame: {:.2} ms)",
                            prof.path.display(), total_ms, cache_ms, ui_ms, upload_ms, render_frame_ms
                        );
                        eprintln!(
                            "[NAV_TIMING] target: {}, cached: true, TOTAL: {:.2} ms (cache_get: {:.3} ms, ui_sync: {:.3} ms, pl_tex_upload: {:.2} ms, render_frame: {:.2} ms)",
                            prof.path.display(), total_ms, cache_ms, ui_ms, upload_ms, render_frame_ms
                        );
                    } else {
                        let dec_ms = prof.decode_ms.unwrap_or(0.0);
                        let bg_ms = prof.bg_thumb_ms.unwrap_or(0.0);
                        let render_frame_ms = (total_ms - (cache_ms + ui_ms + dec_ms + bg_ms + upload_ms)).max(0.0);
                        let reason = prof.miss_reason.unwrap_or("not_cached");
                        tracing::info!(
                            target: "app",
                            "[NAV_TIMING] target: {}, cached: false [miss: {}], TOTAL: {:.2} ms (cache_get: {:.3} ms, ui_sync: {:.3} ms, bg_decode_exif: {:.2} ms, bg_blur: {:.2} ms, pl_tex_upload: {:.2} ms, render_frame: {:.2} ms)",
                            prof.path.display(), reason, total_ms, cache_ms, ui_ms, dec_ms, bg_ms, upload_ms, render_frame_ms
                        );
                        eprintln!(
                            "[NAV_TIMING] target: {}, cached: false [miss: {}], TOTAL: {:.2} ms (cache_get: {:.3} ms, ui_sync: {:.3} ms, bg_decode_exif: {:.2} ms, bg_blur: {:.2} ms, pl_tex_upload: {:.2} ms, render_frame: {:.2} ms)",
                            prof.path.display(), reason, total_ms, cache_ms, ui_ms, dec_ms, bg_ms, upload_ms, render_frame_ms
                        );
                    }
                }
            }
    })?;

    // ---- Опрос результатов декодирования ----
    // (сам канал создан выше - до окна, ради раннего декода CLI-изображения).
    // Таймер живёт только пока есть незавершённые декодирования: poll()
    // останавливает его, когда результаты забраны и задач больше нет.
    let decode_pending = Rc::new(Cell::new(0usize));
    let poll_timer = Rc::new(slint::Timer::default());

    // ---- Плеер (объявлен до poll-цикла - там снимок для панели «ⓘ») ----
    let player = Rc::new(RefCell::new(player::Player::new()));
    // Текущий медиафайл + характеристики аудио: источники панели
    // «Характеристики медиа» (клавиша I / ⓘ).
    let current_media: CurrentMedia = Rc::new(RefCell::new(
        cli_arg.as_ref().map(|p| (p.clone(), router::MediaKind::Image)),
    ));
    let audio_info: AudioInfoSlot = Rc::new(RefCell::new(None));
    // GPS-геометка изображения (кнопки «Открыть на карте» / «Копировать
    // координаты» панели «ⓘ»).
    let gps_slot: Rc<RefCell<Option<media::exif::GpsCoords>>> = Rc::new(RefCell::new(None));
    // Диагностика KOMA_PANEL=info для CLI-изображения (открывается в poll).
    let diag_info_pending = Rc::new(Cell::new(false));

    // ---- Скан плейлиста в фоновом потоке ----
    // Сканирование родительской папки (read_dir + классификация каждого
    // файла, для расширений без соответствия - чтение magic bytes с диска)
    // выполняется ПОСЛЕ показа первого кадра: `open_path` лишь ставит задачу
    // в поток, готовый плейлист приходит каналом и применяется в poll-циклах.
    // До его прихода действует предыдущий плейлист (Next/Prev могут на
    // мгновение переключить по устаревшему списку - для холодного старта это
    // десятки мс выигрыша на папках с тысячами файлов).
    let (playlist_tx, playlist_rx) = crossbeam_channel::bounded::<router::Playlist>(2);
    let spawn_playlist_scan = {
        let tx = playlist_tx.clone();
        Rc::new(move |path: PathBuf| {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let pl = router::Playlist::new_around(&path);
                tracing::info!(target: "app", items = pl.len(), path = %path.display(), "фон. поток: плейлист собран");
                // Отправляем всегда; при переполнении канала (быстрое
                // переключение треков) последний скан важнее - но ёмкость 2
                // и опрос в каждом кадре переполнение практически исключают.
                let _ = tx.send(pl);
            });
        })
    };

    // ---- Этап 3: примитивы просмотра (до poll-цикла - он их использует) ----
    // Первый отрисованный кадр: гейт фоновых дисковых задач (предзагрузка и
    // миниатюры стартуют строго ПОСЛЕ показа первого кадра - инвариант
    // холодного старта). Ставится в RedrawRequested ниже.
    let first_frame = Rc::new(Cell::new(false));
    // Лента миниатюр: кэш готовых slint-изображений + запросы декодирования
    // (декод - в единственном воркере, результаты - каналом).
    let thumbs: ThumbCache = Rc::new(RefCell::new(HashMap::new()));
    let thumb_pending = Rc::new(Cell::new(0usize));
    let thumb_in_flight: Rc<RefCell<HashSet<PathBuf>>> = Rc::new(RefCell::new(HashSet::new()));
    let (thumb_jobs_tx, thumb_jobs_rx) = crossbeam_channel::unbounded::<PathBuf>();
    let (thumb_tx, thumb_rx) = crossbeam_channel::bounded::<(PathBuf, Option<gallery::Thumb>)>(64);
    // Предзагрузка соседей (±2) в LRU-кэш на 5 экранных прокси
    // (генерации отменяют неактуальные задачи при быстром листании; лимит 160 МБ).
    let prefetch_cache = Arc::new(gallery::PrefetchCache::new(5));
    // Вспомогательный таймер этапа 3 (миниатюры/файловые операции/пакет):
    // живёт только пока есть работа; тик подключается позднее через слот.
    let aux_timer = Rc::new(slint::Timer::default());
    let aux_poll_slot: LateFnSlot = Rc::new(RefCell::new(None));
    // Слот позднего связывания open_image (слайдшоу-тик открывает через него).
    let open_image_slot: LatePathFnSlot = Rc::new(RefCell::new(None));
    let start_aux: Rc<dyn Fn()> = {
        let timer = Rc::clone(&aux_timer);
        let slot = Rc::clone(&aux_poll_slot);
        Rc::new(move || {
            let poll = slot.borrow().clone();
            let Some(poll) = poll else { return };
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(100),
                move || poll(),
            );
        })
    };

    // Обработчик результата декодирования: общая логика для poll-цикла.
    let poll_ui = ui.as_weak();
    let poll_renderer = Rc::clone(&renderer);
    let poll_playlist = Rc::clone(&playlist);
    let poll_playlist_rx = playlist_rx.clone();
    let poll_cursor = Rc::new(Cell::new(false));
    // Редактор изображений: диагностические env-хуки (KOMA_EDIT/KOMA_EXPORT).
    // Диагностика KOMA_EDIT="rot90;crop=...;...": цепочка правок после декода.
    let diag_edit_spec: Option<String> = std::env::var("KOMA_EDIT").ok().filter(|s| !s.is_empty());
    // Этап 3: предзагрузка соседей и лента миниатюр (см. примитивы выше).
    let poll_thumbs = Rc::clone(&thumbs);
    let poll_thumb_pending = Rc::clone(&thumb_pending);
    let poll_thumb_in_flight = Rc::clone(&thumb_in_flight);
    let poll_thumb_jobs = thumb_jobs_tx.clone();
    let poll_first_frame = Rc::clone(&first_frame);
    let poll_start_aux = Rc::clone(&start_aux);
    let poll_last_shown_gen = Arc::clone(&last_shown_gen);
    let poll_prefetch = Arc::clone(&prefetch_cache);
    let poll_current_media = Rc::clone(&current_media);

    // Таймер и воркер бесшовного апгрейда экранного прокси (≤2560px) до полного разрешения.
    // Если пользователь задержался на фото ≥150 мс (или приблизил зумом / включил инструмент),
    // в фоне декодируется оригинал и подменяет текстуры без сброса зума/пана/кропа.
    let (upgrade_tx, upgrade_rx) = crossbeam_channel::unbounded::<render::image_pass::DecodedImage>();
    let upgrade_timer = Rc::new(slint::Timer::default());
    let start_poll_slot: LateFnSlot = Rc::new(RefCell::new(None));
    let schedule_upgrade: Rc<dyn Fn(u64)> = {
        let upgrade_timer = Rc::clone(&upgrade_timer);
        let renderer = Rc::clone(&renderer);
        let start_poll_slot = Rc::clone(&start_poll_slot);
        let upgrade_tx = upgrade_tx.clone();
        Rc::new(move |delay_ms: u64| {
            let path = match renderer.borrow().image_pass().active_path() {
                Some(p) => PathBuf::from(p),
                None => return,
            };
            let tx = upgrade_tx.clone();
            let start_poll_slot = Rc::clone(&start_poll_slot);
            let do_upgrade = move || {
                if let Some(sp) = start_poll_slot.borrow().as_ref() {
                    sp();
                }
                let p = path.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    if let Ok(full) = render::image_pass::decode_image_file(&p) {
                        let _ = tx.send(full);
                        let _ = slint::invoke_from_event_loop(|| ());
                    }
                });
            };
            if delay_ms == 0 {
                upgrade_timer.stop();
                do_upgrade();
            } else {
                upgrade_timer.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(delay_ms),
                    do_upgrade,
                );
            }
        })
    };

    // Функция синхронного применения декодированного кадра: переиспользуется
    // и при попадании в LRU-кэш предзагрузки, и при приходе результата из воркера.
    let apply_image = {
        let ui = ui.as_weak();
        let renderer = Rc::clone(&renderer);
        let editor = Rc::clone(&editor);
        let prefetch_cache = Arc::clone(&prefetch_cache);
        let playlist = Rc::clone(&playlist);
        let current_media = Rc::clone(&current_media);
        let first_frame = Rc::clone(&first_frame);
        let player = Rc::clone(&player);
        let audio_info = Rc::clone(&audio_info);
        let gps_slot = Rc::clone(&gps_slot);
        let diag = Rc::clone(&diag_info_pending);
        let diag_edit_spec = diag_edit_spec.clone();
        let last_shown_gen = Arc::clone(&last_shown_gen);
        let nav_prof = Rc::clone(&nav_profile);
        let schedule_upgrade = Rc::clone(&schedule_upgrade);
        let upgrade_timer = Rc::clone(&upgrade_timer);
        Rc::new(move |gen_id: u64, img: render::image_pass::DecodedImage| {
            if gen_id > 0 {
                last_shown_gen.store(gen_id, Ordering::SeqCst);
            }
            if let Some(prof) = nav_prof.borrow_mut().as_mut()
                && prof.path.file_name() == Path::new(&img.path).file_name()
            {
                prof.decode_ms = img.decode_duration.map(|d| d.as_secs_f64() * 1000.0);
                prof.bg_thumb_ms = img.bg_thumb_duration.map(|d| d.as_secs_f64() * 1000.0);
            }
            let Some(ui) = ui.upgrade() else { return };
            let is_cover = img.path == "cover-art";
            let is_proxy = img.is_proxy;
            ui.set_has_image(true);
            if !is_cover {
                *current_media.borrow_mut() = Some((PathBuf::from(&img.path), router::MediaKind::Image));
                ui.set_file_title(img.path.clone().into());
            }
            ui.set_status_text(String::new().into());
            renderer.borrow_mut().image_pass_mut().set_decoded(img);
            if !is_cover {
                editor.borrow_mut().on_image_loaded();
                spawn_prefetch(&prefetch_cache, &playlist, &current_media, &first_frame);
                log_vm_rss("кадр загружен");
                if is_proxy {
                    schedule_upgrade(150);
                } else {
                    upgrade_timer.stop();
                }
            }
            if !is_cover && let Some(spec) = diag_edit_spec.as_deref() {
                editor.borrow_mut().apply_diag_edits(spec);
            }
            if diag.get() && !is_cover {
                diag.set(false);
                refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info, &gps_slot);
                ui.set_info_open(true);
            }
            ui.window().request_redraw();
        })
    };

    let poll = {
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        let apply = Rc::clone(&apply_image);
        let upgrade_rx = upgrade_rx.clone();
        move || {
            let Some(ui) = poll_ui.upgrade() else { return };

            // Готовые плейлисты из фонового скана (см. spawn_playlist_scan):
            // пересборка ленты + заявки на миниатюры видимого окна.
            while let Ok(pl) = poll_playlist_rx.try_recv() {
                *poll_playlist.borrow_mut() = pl;
                sync_filmstrip(&ui, &poll_playlist, &poll_thumbs);
                if request_thumbs(
                    &poll_playlist,
                    &poll_thumbs,
                    &poll_thumb_in_flight,
                    &poll_thumb_pending,
                    &poll_first_frame,
                    &poll_thumb_jobs,
                ) > 0
                {
                    poll_start_aux();
                }
                spawn_prefetch(
                    &poll_prefetch,
                    &poll_playlist,
                    &poll_current_media,
                    &poll_first_frame,
                );
            }

            while let Ok((gen_id, result)) = decode_rx.try_recv() {
                pending.set(pending.get().saturating_sub(1));
                if gen_id > 0 && gen_id <= poll_last_shown_gen.load(Ordering::SeqCst) {
                    tracing::info!(target: "app", gen = gen_id, last = poll_last_shown_gen.load(Ordering::SeqCst), "результат декода отброшен (уже показан более новый кадр)");
                    continue;
                }
                match result {
                    Ok(img) => {
                        apply(gen_id, img);
                    }
                    Err(err) => {
                        ui.set_status_text(format!("Ошибка: {err}").into());
                    }
                }
            }

            while let Ok(full_img) = upgrade_rx.try_recv() {
                let pass = poll_renderer.borrow();
                let is_current = pass.image_pass().active_path() == Some(&full_img.path);
                let is_proxy = pass.image_pass().is_proxy();
                drop(pass);
                if is_current && is_proxy {
                    tracing::info!(target: "app", path = %full_img.path, "апгрейд прокси до полного разрешения завершён");
                    poll_renderer.borrow_mut().image_pass_mut().upgrade_to_full(full_img);
                    ui.window().request_redraw();
                }
            }

            // Курсор grab/grabbing - только при загруженном изображении.
            let grab = poll_renderer.borrow().has_image();
            if grab != poll_cursor.get() {
                poll_cursor.set(grab);
                let cursor = if grab {
                    Cursor::Icon(CursorIcon::Grab)
                } else {
                    Cursor::Icon(CursorIcon::Default)
                };
                ui.window().with_winit_window(|w| w.set_cursor(cursor));
            }

            // Статика: задач нет и результаты забраны - таймер не нужен.
            if pending.get() == 0 && decode_rx.try_recv().is_err() && upgrade_rx.is_empty() {
                timer.stop();
            }
        }
    };
    let poll = Rc::new(poll);

    // Включение таймера опроса результатов (общий для изображений и обложек).
    let start_poll = {
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        let poll = Rc::clone(&poll);
        move || {
            pending.set(pending.get() + 1);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(60),
                {
                    let poll = Rc::clone(&poll);
                    move || poll()
                },
            );
        }
    };
    *start_poll_slot.borrow_mut() = Some(Rc::new(start_poll.clone()));

    // Запуск декода через 1-слотовый mailbox (новейший запрос отменяет старые).
    let spawn_decode = {
        let mailbox = Arc::clone(&image_mailbox);
        let start_poll = start_poll.clone();
        Rc::new(move |path: PathBuf| {
            let gen_id = mailbox.generation.fetch_add(1, Ordering::SeqCst) + 1;
            {
                let mut req = mailbox.request.lock().unwrap();
                *req = Some((path, gen_id));
                mailbox.cond.notify_one();
            }
            start_poll();
        })
    };

    // Декод обложки аудиотрека из памяти метаданных.
    let spawn_cover_decode = {
        let tx = decode_tx.clone();
        let start_poll = start_poll.clone();
        let gen_counter = Arc::clone(&image_generation);
        Rc::new(move |cover: Vec<u8>| {
            let gen_id = gen_counter.fetch_add(1, Ordering::SeqCst) + 1;
            start_poll();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let result = render::image_pass::decode_image_bytes(&cover);
                prof::mark_once("decode: обложка декодирована");
                if let Err(err) = &result {
                    tracing::warn!(target: "audio", error = %err, "декодирование обложки не удалось");
                }
                let _ = tx.send((gen_id, result));
            });
        })
    };

    // ---- Этап 3: единый быстрый путь открытия и навигации изображений ----
    // Единый хелпер switch_image используется для стрелок ←/→, клика по ленте миниатюр,
    // слайдшоу и прямого открытия:
    // 1. O(1) обновление UI (заголовок, подсветка ячейки ленты, подгрузка миниатюр).
    // 2. Синхронная проверка PrefetchCache: попадание в кэш предзагрузки дает мгновенный
    //    показ кадра в том же тике (5-7 мс).
    // 3. Кэш-промах: мгновенный показ миниатюры из кэша ленты (<1 мс), устраняя зависание
    //    на старом кадре на время фонового декодирования.
    // 4. Запуск декода (с дебаунсом 80 мс при зажатой стрелке): по завершению декода apply_image
    //    автоматически запускает предзагрузку ±2 соседей и 150 мс таймер апгрейда до полного
    //    разрешения для прокси 4K/7K+.
    let repeat_timer = Rc::new(slint::Timer::default());
    let switch_image: Rc<dyn Fn(PathBuf, bool)> = {
        let playlist = Rc::clone(&playlist);
        let thumbs = Rc::clone(&thumbs);
        let thumb_in_flight = Rc::clone(&thumb_in_flight);
        let thumb_pending = Rc::clone(&thumb_pending);
        let thumb_jobs = thumb_jobs_tx.clone();
        let first_frame = Rc::clone(&first_frame);
        let start_aux = Rc::clone(&start_aux);
        let prefetch_cache = Arc::clone(&prefetch_cache);
        let renderer = Rc::clone(&renderer);
        let nav_prof = Rc::clone(&nav_profile);
        let apply_image = Rc::clone(&apply_image);
        let image_generation = Arc::clone(&image_generation);
        let spawn_decode = Rc::clone(&spawn_decode);
        let repeat_timer = Rc::clone(&repeat_timer);
        let ui = ui.as_weak();
        Rc::new(move |path: PathBuf, is_rapid: bool| {
            let t0 = Instant::now();
            let t_ui0 = Instant::now();
            if let Some(pl_ui) = ui.upgrade() {
                // При каждом переключении сразу обновляем заголовок и подсветку ленты в O(1):
                pl_ui.set_file_title(path.display().to_string().into());
                pl_ui.set_filmstrip_current(playlist.borrow().position() as i32);
                if request_thumbs(
                    &playlist,
                    &thumbs,
                    &thumb_in_flight,
                    &thumb_pending,
                    &first_frame,
                    &thumb_jobs,
                ) > 0
                {
                    start_aux();
                }
            }
            let ui_sync_us = t_ui0.elapsed().as_micros() as u64;

            let t_cache0 = Instant::now();
            let cached_img = prefetch_cache.get(&path);
            let cache_lookup_us = t_cache0.elapsed().as_micros() as u64;
            let is_cached = cached_img.is_some();
            let miss_reason = if !is_cached {
                Some(prefetch_cache.miss_reason(&path))
            } else {
                None
            };

            *nav_prof.borrow_mut() = Some(NavProfile {
                start: Some(t0),
                path: path.clone(),
                cached: is_cached,
                miss_reason,
                cache_lookup_us,
                ui_sync_us,
                decode_ms: None,
                bg_thumb_ms: None,
            });

            // Если изображение уже в кэше предзагрузки: показываем мгновенно!
            if let Some(img) = cached_img {
                repeat_timer.stop();
                let gen_id = image_generation.fetch_add(1, Ordering::SeqCst) + 1;
                apply_image(gen_id, img);
                return;
            }

            // Кэш-промах: немедленно показываем миниатюру ленты (<1 мс), чтобы не висеть на старом кадре!
            if let Some(thumb) = thumbs.borrow().get(&path) {
                let preview = render::image_pass::DecodedImage::preview_from_thumb(
                    &path.display().to_string(),
                    thumb.width,
                    thumb.height,
                    Arc::clone(&thumb.pixels),
                );
                renderer.borrow_mut().image_pass_mut().set_decoded(preview);
                if let Some(pl_ui) = ui.upgrade() {
                    pl_ui.window().request_redraw();
                }
            }

            // Быстрый автоповтор при удержании клавиши:
            if is_rapid {
                let target_path = path.clone();
                let spawn = Rc::clone(&spawn_decode);
                repeat_timer.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(80),
                    move || {
                        spawn(target_path.clone());
                    },
                );
            } else {
                repeat_timer.stop();
                spawn_decode(path);
            }
        })
    };

    let open_image: Rc<dyn Fn(PathBuf)> = {
        let switch_image = Rc::clone(&switch_image);
        Rc::new(move |path: PathBuf| {
            switch_image(path, false);
        })
    };
    // Позднее связывание для слайдшоу-тика (слот объявлен выше).
    *open_image_slot.borrow_mut() = Some(Rc::clone(&open_image));

    // Навигация стрелками ←/→ (режим фото): соседнее изображение папки.
    let nav_image: Rc<dyn Fn(isize)> = {
        let playlist = Rc::clone(&playlist);
        let switch_image = Rc::clone(&switch_image);
        let last_nav_time = Rc::new(Cell::new(Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now)));
        Rc::new(move |dir: isize| {
            let next = {
                let mut pl = playlist.borrow_mut();
                pl.step_kind(dir, router::MediaKind::Image).cloned()
            };
            if let Some(f) = next {
                let now = Instant::now();
                let is_rapid = now.duration_since(last_nav_time.get()) < Duration::from_millis(80);
                last_nav_time.set(now);
                switch_image(f.path, is_rapid);
            }
        })
    };

    // ---- Этап 3: файловые операции (корзина / переименование) ----
    // События файловых операций: воркер → aux-таймер → UI.
    enum FsEvent {
        Trashed { old: PathBuf, result: anyhow::Result<PathBuf> },
        Renamed { old: PathBuf, new: PathBuf, result: anyhow::Result<()> },
    }
    let (fs_tx, fs_rx) = crossbeam_channel::bounded::<FsEvent>(4);
    let fs_busy = Rc::new(Cell::new(false));
    // Файлы, выбранные для пакета («Выбрать файлы…»).
    let batch_files: Rc<RefCell<Vec<PathBuf>>> = Rc::new(RefCell::new(Vec::new()));
    let (batch_tx, batch_rx) = crossbeam_channel::bounded::<batch::BatchEvent>(64);
    let batch_busy = Rc::new(Cell::new(false));
    let batch_progress: Rc<RefCell<Option<Arc<batch::BatchProgress>>>> =
        Rc::new(RefCell::new(None));

    // ---- Плеер, плейлист, таймеры ----
    let audio_timer = Rc::new(slint::Timer::default());
    let hud_hide_timer = Rc::new(slint::Timer::default());
    // Таймер перерисовки видео: живёт только пока видео играет (энергия -
    // AGENT.md, инвариант про постоянные таймеры). Стабильный Repeating-тик
    // `video_tick` (8 мс): перерисовка запрашивается, когда кадр «на время»
    // (`VideoPass::redraw_delay`), на паузе/конце тик не запрашивает redraw.
    // Раньше была SingleShot-цепочка - при пропуске перевзвода (гонка
    // request_redraw/Wayland, состояние между BeforeRendering/AfterRendering)
    // цепочка обрывалась, и BeforeRendering пропадал на 0.5-0.7 с (дыры в
    // отрисовке); Repeating-тик дыр не даёт по построению.
    let video_timer = Rc::new(slint::Timer::default());
    // Состояние видео: выбранные дорожки, текущий файл (переоткрытие при
    // смене дорожки), полноэкранный режим.
    let video_prefs = Rc::new(RefCell::new(VideoPrefs::default()));
    let fullscreen = Rc::new(Cell::new(false));

    // ---- Этап 3: контроллеры просмотра ----
    // Примитивы (кэши, каналы, aux-таймер) объявлены выше - до poll-цикла.
    let slideshow_timer = Rc::new(slint::Timer::default());
    let toast_timer = Rc::new(slint::Timer::default());
    {
        // Один воркер миниатюр: последовательно декодирует запросы
        // (zune-image, только рабочий поток), результаты - в канал.
        let tx = thumb_tx.clone();
        std::thread::spawn(move || {
            while let Ok(path) = thumb_jobs_rx.recv() {
                let thumb = gallery::decode_thumbnail(&path);
                if let Err(err) = &thumb {
                    tracing::warn!(target: "app", path = %path.display(), error = %err, "миниатюра не декодирована");
                }
                if tx.send((path, thumb.ok())).is_err() {
                    break;
                }
            }
        });
    }

    // Тост: короткое уведомление с автоскрытием (таймер живёт 2 с).
    let show_toast: Rc<dyn Fn(&str)> = {
        let weak = ui.as_weak();
        let timer = Rc::clone(&toast_timer);
        Rc::new(move |text: &str| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_toast(text.into());
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_secs(2),
                {
                    let weak = weak.clone();
                    move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_toast(String::new().into());
                        }
                    }
                },
            );
        })
    };

    // Слайдшоу: тик листает следующее изображение; открытые панели
    // редактора/диалоги или уход из режима фото ставят на паузу.
    // `open_image` определяется раньше контроллеров - через слот выше.
    let start_slideshow: Rc<dyn Fn()> = {
        let timer = Rc::clone(&slideshow_timer);
        let weak = ui.as_weak();
        let playlist = Rc::clone(&playlist);
        let thumbs = Rc::clone(&thumbs);
        Rc::new(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_slideshow_running(true);
            let interval_ms = match ui.get_slideshow_interval().clamp(0, 3) {
                0 => 2000,
                2 => 5000,
                3 => 10_000,
                _ => 3000,
            };
            let tick_timer = Rc::clone(&timer);
            let weak2 = weak.clone();
            let playlist2 = Rc::clone(&playlist);
            let thumbs2 = Rc::clone(&thumbs);
            let open_slot = Rc::clone(&open_image_slot);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(interval_ms),
                move || {
                    let Some(ui) = weak2.upgrade() else { tick_timer.stop(); return };
                    // Пауза: открытые панели или уход из режима фото.
                    let panel_open = ui.get_crop_open()
                        || ui.get_color_open()
                        || ui.get_resize_open()
                        || ui.get_save_open()
                        || ui.get_rename_open()
                        || ui.get_overwrite_open()
                        || ui.get_batch_open()
                        || !ui.get_has_image();
                    if panel_open {
                        tick_timer.stop();
                        ui.set_slideshow_running(false);
                        return;
                    }
                    // Листаем к следующему изображению папки.
                    let next = playlist2
                        .borrow_mut()
                        .step_kind(1, router::MediaKind::Image)
                        .cloned();
                    if let Some(f) = next
                        && let Some(open) = open_slot.borrow().as_ref()
                    {
                        sync_filmstrip(&ui, &playlist2, &thumbs2);
                        open(f.path);
                    }
                },
            );
        })
    };
    // Пауза слайдшоу (клик по кадру, Space, открытие панели).
    let pause_slideshow: Rc<dyn Fn()> = {
        let timer = Rc::clone(&slideshow_timer);
        let weak = ui.as_weak();
        Rc::new(move || {
            timer.stop();
            if let Some(ui) = weak.upgrade() {
                ui.set_slideshow_running(false);
            }
        })
    };

    // Показ HUD + взвод таймера автоскрытия (2.5 с неактивности мыши).
    let wake_hud = {
        let weak = ui.as_weak();
        let timer = Rc::clone(&hud_hide_timer);
        Rc::new(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_hud_visible(true);
            arm_hud_hide(&timer, &weak);
        })
    };

    // Позднее связывание: запуск таймера опроса плеера (определяется ниже,
    // но нужен open_path и toggle-play уже сейчас).
    let start_audio_poll_slot: LateFnSlot = Rc::new(RefCell::new(None));
    let run_start_audio_poll = |slot: &LateFnSlot| {
        if let Some(start) = slot.borrow().as_ref() {
            start();
        }
    };

    // Запуск таймера перерисовки видео: стабильный Repeating-тик 8 мс.
    // `video_tick` запрашивает перерисовку под момент показа кадра
    // (`redraw_delay`); HUD-таймлайн обновляется ~30 Гц при видимом HUD.
    // На паузе/конце тик не запрашивает redraw (таймер останавливается
    // toggle-play/паузой/открытием - см. вызовы video_timer.stop()).
    let start_video_timer: Rc<dyn Fn()> = {
        let timer = Rc::clone(&video_timer);
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        let hud_last = Rc::new(Cell::new(None::<Instant>));
        Rc::new(move || {
            let renderer = Rc::clone(&renderer);
            let player = Rc::clone(&player);
            let weak = weak.clone();
            let hud_last = Rc::clone(&hud_last);
            let tick = move || video_tick(&renderer, &player, &weak, &hud_last);
            timer.start(slint::TimerMode::Repeated, Duration::from_millis(8), tick);
        })
    };

    // UI-состояние ветки Image: общее для open_path и раннего CLI-декода
    // (декод в обоих случаях запускается вызывающей стороной).
    let show_image_ui: Rc<dyn Fn(&Path)> = {
        let ui = ui.as_weak();
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let audio_timer = Rc::clone(&audio_timer);
        let video_timer = Rc::clone(&video_timer);
        let spawn_playlist_scan = Rc::clone(&spawn_playlist_scan);
        let wake_hud = Rc::clone(&wake_hud);
        let current_media = Rc::clone(&current_media);
        let audio_info = Rc::clone(&audio_info);
        let editor = Rc::clone(&editor);
        Rc::new(move |path: &Path| {
            let Some(ui) = ui.upgrade() else { return };
            player.borrow_mut().stop();
            audio_timer.stop();
            video_timer.stop();
            ui.set_has_audio(false);
            ui.set_has_video(false);
            ui.set_subtitle_text(String::new().into());
            ui.set_playing(false);
            ui.set_track_title(String::new().into());
            // Явная смена режима: остаточный кадр видео очищается гарантированно
            // (баг «фото не появляется после видео»), image-пасс тоже пуст до
            // прихода декода.
            renderer.borrow_mut().set_media_mode(render::ActiveMediaMode::Image);
            // Редактор: новый файл - сброс undo/режимов.
            editor.borrow_mut().reset_for_new_file();
            // Панель «ⓘ»: источник - изображение, аудио-характеристик нет.
            *current_media.borrow_mut() = Some((path.to_path_buf(), router::MediaKind::Image));
            *audio_info.borrow_mut() = None;
            spawn_playlist_scan(path.to_path_buf());
            wake_hud();
        })
    };

    // Открытие медиафайла: классификация, плейлист, декод/воспроизведение.
    let open_path: Rc<dyn Fn(PathBuf)> = {
        let show_image_ui = Rc::clone(&show_image_ui);
        let ui = ui.as_weak();
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let spawn_decode = Rc::clone(&spawn_decode);
        let audio_timer = Rc::clone(&audio_timer);
        let wake_hud = Rc::clone(&wake_hud);
        let start_audio_poll = Rc::clone(&start_audio_poll_slot);
        let video_timer = Rc::clone(&video_timer);
        let start_video_timer = Rc::clone(&start_video_timer);
        let video_prefs = Rc::clone(&video_prefs);
        let spawn_playlist_scan = Rc::clone(&spawn_playlist_scan);
        let current_media = Rc::clone(&current_media);
        let audio_info = Rc::clone(&audio_info);
        Rc::new(move |path: PathBuf| {
            let Some(ui) = ui.upgrade() else { return };
            tracing::info!(target: "app", path = %path.display(), "открытие медиафайла");
            match router::classify(&path) {
                Some(router::MediaKind::Image) => {
                    show_image_ui(&path);
                    spawn_decode(path);
                }
                Some(router::MediaKind::Audio) => {
                    // Скрыть старое изображение: обложка придёт из метаданных.
                    ui.set_has_image(false);
                    ui.set_has_video(false);
                    ui.set_subtitle_text(String::new().into());
                    video_timer.stop();
                    // Явная смена режима: видео-пасс (остаточный кадр) очищен,
                    // старая картинка/обложка тоже.
                    renderer.borrow_mut().set_media_mode(render::ActiveMediaMode::Image);
                    renderer.borrow_mut().clear_image();
                    // Панель «ⓘ»: характеристики придут с событием Started.
                    *current_media.borrow_mut() = Some((path.clone(), router::MediaKind::Audio));
                    *audio_info.borrow_mut() = None;
                    spawn_playlist_scan(path.clone());

                    let title = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("аудио")
                        .to_string();
                    match player.borrow_mut().play(&path) {
                        Ok(()) => {
                            ui.set_has_audio(true);
                            ui.set_playing(true);
                            ui.set_file_title(title.clone().into());
                            ui.set_track_title(title.into());
                            ui.set_status_text(String::new().into());
                            ui.set_position_sec(0.0);
                            ui.set_position_text("0:00".into());
                            ui.set_duration_sec(0.0);
                            ui.set_duration_text("0:00".into());
                            wake_hud();
                            run_start_audio_poll(&start_audio_poll);
                            ui.window().request_redraw();
                        }
                        Err(err) => {
                            tracing::error!(target: "app", error = %err, "не удалось запустить воспроизведение");
                            ui.set_status_text(format!("Аудио: {err}").into());
                        }
                    }
                }
                Some(router::MediaKind::Video) => {
                    // Остановить предыдущее воспроизведение, скрыть картинку.
                    player.borrow_mut().stop();
                    audio_timer.stop();
                    video_timer.stop();
                    ui.set_has_image(false);
                    ui.set_has_video(false);
                    ui.set_subtitle_text(String::new().into());
                    // Явная смена режима: старая картинка/обложка очищена.
                    renderer.borrow_mut().set_media_mode(render::ActiveMediaMode::Video);
                    renderer.borrow_mut().clear_image();
                    // Панель «ⓘ»: источник - видео (характеристики из сессии).
                    *current_media.borrow_mut() = Some((path.clone(), router::MediaKind::Video));
                    *audio_info.borrow_mut() = None;
                    // Смешанный плейлист (как для картинок/аудио): Next/Prev
                    // и авто-переключение по концу трека. Скан папки - в
                    // фоновом потоке (первый кадр не ждёт read_dir).
                    spawn_playlist_scan(path.clone());

                    // Единый demux-поток открывает файл; аудиопоток (если
                    // есть) декодируется в общий AudioOutput/AudioClock.
                    // Выбор дорожек и HWAccel - из настроек.
                    {
                        let mut prefs = video_prefs.borrow_mut();
                        prefs.path = Some(path.clone());
                    }
                    let opts = video_prefs.borrow().to_options();
                    let opened = player.borrow_mut().play_video(&path, opts);
                    match opened {
                        Ok(info) => {
                            ui.set_has_audio(info.has_audio);
                            ui.set_has_video(true);
                            // Подключить очередь кадров и субтитровый слой.
                            {
                                let p = player.borrow();
                                if let Some(session) = p.video_session() {
                                    let clock = p.clock().expect("аудиовыход создан play_video").clone();
                                    renderer.borrow_mut().video_pass_mut().set_source(
                                        render::video_pass::VideoSource {
                                            frame_rx: session.frame_rx.clone(),
                                            serial: Arc::clone(&session.serial),
                                            clock,
                                            // ВАЖНО: по наличию аудиопотока в контейнере (audio_decoder уже
                                            // забран take() в play_video: проверка по нему давала
                                            // false, VideoPass вёл часы сам поверх аудио-часов -
                                            // видео шло вдвое быстрее).
                                            has_audio_stream: info.has_audio,
                                            info: info.clone(),
                                            ended: Arc::clone(&session.eof),
                                            path: path.clone(),
                                        },
                                    );
                                    let external = match video_prefs.borrow().sub {
                                        SubSelection::External => session.external_sub.as_ref(),
                                        _ => None,
                                    };
                                    renderer.borrow_mut().video_pass_mut().set_sub_context(
                                        &session.fonts,
                                        session.sub_extradata.clone(),
                                        external,
                                        session.sub_rx.clone(),
                                        info.width,
                                        info.height,
                                    );
                                    // Дорожки контейнера - в состояние prefs.
                                    let mut prefs = video_prefs.borrow_mut();
                                    prefs.audio_streams = session.streams.audio.clone();
                                    prefs.sub_streams = session.streams.subs.clone();
                                    prefs.has_external = session.external_sub.is_some();
                                }
                            }
                            refresh_settings_panel(&ui, &video_prefs.borrow());
                            let title = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("видео")
                                .to_string();
                            ui.set_file_title(title.clone().into());
                            ui.set_track_title(title.into());
                            ui.set_status_text(String::new().into());
                            let dur = info.duration_us.unwrap_or(0);
                            ui.set_duration_sec(dur as f32 / 1.0e6);
                            ui.set_duration_text(fmt_time(dur).into());
                            ui.set_position_sec(0.0);
                            ui.set_position_text("0:00".into());
                            ui.set_playing(true);
                            wake_hud();
                            run_start_audio_poll(&start_audio_poll);
                            // Таймер перерисовки видео (кадры по A/V-часам).
                            start_video_timer();
                            ui.window().request_redraw();
                        }
                        Err(err) => {
                            tracing::error!(target: "app", error = %err, "не удалось открыть видео");
                            ui.set_status_text(format!("Видео: {err}").into());
                            ui.set_playing(false);
                        }
                    }
                }
                None => {
                    ui.set_status_text("Неподдерживаемый формат файла".into());
                    renderer.borrow_mut().set_media_mode(render::ActiveMediaMode::Empty);
                    *current_media.borrow_mut() = None;
                    *audio_info.borrow_mut() = None;
                }
            }
        })
    };

    // Смена трека плейлиста (Next/Prev/окончание трека). Изображения -
    // через кэш предзагрузки (мгновенно), аудио/видео - штатное открытие.
    let advance_track: Rc<dyn Fn(isize)> = {
        let playlist = Rc::clone(&playlist);
        let open_path = Rc::clone(&open_path);
        let open_image = Rc::clone(&open_image);
        Rc::new(move |dir| {
            let next = {
                let mut pl = playlist.borrow_mut();
                if dir >= 0 { pl.next().cloned() } else { pl.prev().cloned() }
            };
            if let Some(file) = next {
                match file.kind {
                    router::MediaKind::Image => open_image(file.path),
                    _ => open_path(file.path),
                }
            }
        })
    };

    // Переоткрытие видео на текущей позиции (смена дорожек/HWAccel):
    // конвейер пересоздаётся - дорожка меняется корректно для всех потоков.
    let reopen_video: Rc<dyn Fn()> = {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let video_prefs = Rc::clone(&video_prefs);
        let open_path = Rc::clone(&open_path);
        let weak = ui.as_weak();
        Rc::new(move || {
            let Some(ui) = weak.upgrade() else { return };
            let path = video_prefs.borrow().path.clone();
            let pos = player.borrow().position_us().unwrap_or(0);
            let Some(path) = path else { return };
            tracing::info!(target: "app", pos_us = pos, "переоткрытие видео (смена дорожки/настройки)");
            open_path(path);
            if pos > 0 {
                let _ = player.borrow_mut().seek(pos);
                renderer.borrow_mut().video_pass_mut().on_seek();
                renderer.borrow_mut().video_pass_mut().on_sub_seek();
                ui.set_position_sec(pos as f32 / 1.0e6);
                ui.set_position_text(fmt_time(pos).into());
            }
            ui.window().request_redraw();
        })
    };

    // Окончание трека: авто-переключение (или стоп для одиночного трека).
    let track_ended: Rc<dyn Fn()> = {
        let playlist = Rc::clone(&playlist);
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let ui = ui.as_weak();
        let advance = Rc::clone(&advance_track);
        Rc::new(move || {
            let Some(ui) = ui.upgrade() else { return };
            tracing::debug!(target: "app", items = playlist.borrow().len(), "трек закончился: авто-переключение");
            if playlist.borrow().len() <= 1 {
                player.borrow_mut().stop();
                // Видео кончилось: последний кадр больше не нужен (экран - фон).
                renderer.borrow_mut().clear_video();
                ui.set_playing(false);
                ui.set_has_video(false);
                ui.set_subtitle_text(String::new().into());
                ui.set_position_sec(0.0);
                ui.set_position_text("0:00".into());
            } else {
                advance(1);
            }
        })
    };

    // Опрос плеера: события (Started/Ended/Error) + обновление таймлайна.
    // Таймер работает, пока трек играет; на паузе останавливается. Свойства
    // таймлайна обновляются только при видимом HUD (~12 Гц).
    let audio_underruns_last = Rc::new(Cell::new(0u64));
    let audio_poll = {
        let ui = ui.as_weak();
        let player = Rc::clone(&player);
        let timer = Rc::clone(&audio_timer);
        let track_ended = Rc::clone(&track_ended);
        let spawn_cover = Rc::clone(&spawn_cover_decode);
        let playlist = Rc::clone(&playlist);
        let underruns_last = Rc::clone(&audio_underruns_last);
        let audio_info = Rc::clone(&audio_info);
        move || {
            let Some(ui) = ui.upgrade() else { return };

            // Готовые плейлисты из фонового скана (см. spawn_playlist_scan).
            while let Ok(pl) = playlist_rx.try_recv() {
                *playlist.borrow_mut() = pl;
            }
            // Видео без аудиопотока: конец по EOF + близости позиции к концу
            // (с аудио конец приходит через AudioEvent::Ended). EOF demux
            // означает «файл прочитан»: короткий файл целиком влезает в
            // очереди пакетов, и флаг взводится за секунды до конца показа -
            // авто-переключение только когда часы почти дошли до конца
            // (приостановленный рендер не переключает трек).
            {
                let p = player.borrow();
                if p.has_video() && !p.video_has_audio() && p.video_ended() {
                    let dur_us = (ui.get_duration_sec() * 1.0e6) as u64;
                    let pos_us = p.position_us().unwrap_or(0);
                    let near_end =
                        dur_us == 0 || pos_us.saturating_add(1_000_000) >= dur_us;
                    if near_end {
                        drop(p);
                        timer.stop();
                        ui.set_playing(false);
                        track_ended();
                        return;
                    }
                }
            }

            // События собираем под коротким borrow: обработка (track_ended →
            // advance → open_path) сама берёт player.borrow_mut() - RefCell
            // не должен быть занят.
            let events: Vec<player::AudioEvent> =
                player.borrow().events().try_iter().collect();
            for ev in events {
                match ev {
                    player::AudioEvent::Started { sample_rate, channels, duration_us, cover, info } => {
                        let dur = duration_us.unwrap_or(0);
                        ui.set_duration_sec(dur as f32 / 1.0e6);
                        ui.set_duration_text(fmt_time(dur).into());
                        // Характеристики дорожки - панель «ⓘ» (аудио и
                        // аудиодорожка видео-контейнера).
                        *audio_info.borrow_mut() = Some(info);
                        tracing::debug!(
                            target: "app",
                            sample_rate,
                            channels,
                            duration_us = dur,
                            cover_bytes = cover.as_ref().map_or(0, |c| c.len()),
                            "аудио: трек запущен"
                        );
                        if let Some(cover) = cover {
                            tracing::info!(target: "app", bytes = cover.len(), "обложка: декодирование в рабочем потоке");
                            spawn_cover(cover);
                        }
                    }
                    player::AudioEvent::Error(msg) => {
                        ui.set_status_text(format!("Аудио: {msg}").into());
                        ui.set_playing(false);
                    }
                    player::AudioEvent::Ended => track_ended(),
                }
            }

            // Телеметрия: недогрузы аудиокольца (RT-колбэки с тишиной при
            // играющем треке) - конвейер не успевает за аудио. Рост во время
            // видео = demux/декодер заблокированы (диагностика фризов).
            let underruns = player.borrow().audio_underruns();
            if underruns != underruns_last.get() {
                tracing::debug!(
                    target: "audio",
                    total = underruns,
                    "аудио: кольцо недогружено (пустые RT-колбэки)"
                );
                underruns_last.set(underruns);
            }

            // Таймлайн - только когда HUD видим и трек играет.
            if ui.get_playing() && ui.get_hud_visible()
                && let Some(us) = player.borrow().position_us()
            {
                ui.set_position_sec(us as f32 / 1.0e6);
                ui.set_position_text(fmt_time(us).into());
            } else if !ui.get_playing() {
                // Пауза: таймер опроса не нужен.
                timer.stop();
            }
        }
    };

    // Запуск таймера опроса плеера (открытие аудио / снятие с паузы).
    let start_audio_poll: Rc<dyn Fn()> = {
        let timer = Rc::clone(&audio_timer);
        let poll = Rc::new(audio_poll);
        Rc::new(move || {
            let poll = Rc::clone(&poll);
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(80),
                move || poll(),
            );
        })
    };
    *start_audio_poll_slot.borrow_mut() = Some(Rc::clone(&start_audio_poll));

    // ---- Aux-цикл этапа 3: миниатюры, файловые операции, пакет ----
    // Тик 100 мс; останавливается, когда вся фоновая работа этапа завершена
    // (энергосбережение - постоянных таймеров нет).
    {
        let ui = ui.as_weak();
        let playlist = Rc::clone(&playlist);
        let thumbs = Rc::clone(&thumbs);
        let thumb_pending = Rc::clone(&thumb_pending);
        let thumb_in_flight = Rc::clone(&thumb_in_flight);
        let thumb_rx = thumb_rx.clone();
        let fs_rx = fs_rx.clone();
        let fs_busy = Rc::clone(&fs_busy);
        let batch_rx = batch_rx.clone();
        let batch_busy = Rc::clone(&batch_busy);
        let batch_progress = Rc::clone(&batch_progress);
        let current_media = Rc::clone(&current_media);
        let renderer = Rc::clone(&renderer);
        let editor = Rc::clone(&editor);
        let open_image = Rc::clone(&open_image);
        let open_path = Rc::clone(&open_path);
        let player = Rc::clone(&player);
        let audio_info = Rc::clone(&audio_info);
        let gps_slot = Rc::clone(&gps_slot);
        let prefetch_cache = Arc::clone(&prefetch_cache);
        let show_toast = Rc::clone(&show_toast);
        let aux_poll: Rc<dyn Fn()> = Rc::new(move || {
            let Some(ui) = ui.upgrade() else { return };
            let mut filmstrip_dirty = false;

            // Готовые миниатюры: убрать из «в полёте», положить в кэш.
            while let Ok((path, res)) = thumb_rx.try_recv() {
                thumb_pending.set(thumb_pending.get().saturating_sub(1));
                thumb_in_flight.borrow_mut().remove(&path);
                if let Some(t) = res {
                    let pixels = Arc::new(render::image_edit::Pixels::U8(t.rgba.clone()));
                    let img = slint::Image::from_rgba8(
                        slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                            &t.rgba, t.width, t.height,
                        ),
                    );
                    thumbs.borrow_mut().insert(path, CachedThumb {
                        image: img,
                        width: t.width,
                        height: t.height,
                        pixels,
                    });
                    filmstrip_dirty = true;
                }
            }

            // События файловых операций.
            while let Ok(ev) = fs_rx.try_recv() {
                fs_busy.set(false);
                match ev {
                    FsEvent::Trashed { old, result } => {
                        prefetch_cache.invalidate(&old);
                        thumbs.borrow_mut().remove(&old);
                        match result {
                            Ok(_) => {
                                let next = playlist.borrow_mut().remove(&old).cloned();
                                show_toast("Перемещено в корзину");
                                filmstrip_dirty = true;
                                match next {
                                    // Показать следующее фото (или аудио/видео).
                                    Some(f) => match f.kind {
                                        router::MediaKind::Image => open_image(f.path),
                                        _ => open_path(f.path),
                                    },
                                    None => {
                                        // Файл был последним: пустой экран.
                                        ui.set_has_image(false);
                                        renderer.borrow_mut().clear_image();
                                        renderer
                                            .borrow_mut()
                                            .set_media_mode(render::ActiveMediaMode::Empty);
                                        *current_media.borrow_mut() = None;
                                        ui.set_file_title(String::new().into());
                                        ui.window().request_redraw();
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::error!(target: "app", error = %err, "удаление в корзину не удалось");
                                ui.set_status_text(format!("Корзина: {err}").into());
                            }
                        }
                    }
                    FsEvent::Renamed { old, new, result } => {
                        match result {
                            Ok(()) => {
                                playlist.borrow_mut().replace_path(&old, new.clone());
                                // Миниатюра не менялась - переименовать ключ
                                // (borrow снят до вставки: RefCell не должен
                                // быть занят дважды).
                                let moved = thumbs.borrow_mut().remove(&old);
                                if let Some(img) = moved {
                                    thumbs.borrow_mut().insert(new.clone(), img);
                                }
                                prefetch_cache.invalidate(&old);
                                editor.borrow_mut().rename_current_display(&new);
                                if let Some((p, _)) = current_media.borrow_mut().as_mut()
                                    && *p == old
                                {
                                    *p = new.clone();
                                }
                                let name = new
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("?")
                                    .to_string();
                                ui.set_file_title(name.clone().into());
                                show_toast("Файл переименован");
                                filmstrip_dirty = true;
                                if ui.get_info_open() {
                                    refresh_info_panel(
                                        &ui,
                                        &renderer,
                                        &player,
                                        &current_media,
                                        &audio_info,
                                        &gps_slot,
                                    );
                                }
                            }
                            Err(err) => {
                                tracing::error!(target: "app", error = %err, "переименование не удалось");
                                ui.set_status_text(format!("Переименование: {err}").into());
                            }
                        }
                    }
                }
            }

            // Пакетная обработка: прогресс + финал.
            while let Ok(ev) = batch_rx.try_recv() {
                match ev {
                    batch::BatchEvent::FileDone => {
                        if let Some(p) = batch_progress.borrow().as_ref() {
                            ui.set_batch_done(p.done.load(std::sync::atomic::Ordering::Relaxed) as i32);
                        }
                    }
                    batch::BatchEvent::Finished { ok, failed, cancelled } => {
                        batch_busy.set(false);
                        ui.set_batch_running(false);
                        let text = if cancelled {
                            format!("Отменено: {ok} готово, {failed} с ошибкой")
                        } else if failed > 0 {
                            format!("Готово: {ok}, ошибок: {failed}")
                        } else {
                            format!("Готово: {ok}")
                        };
                        ui.set_batch_result(text.clone().into());
                        show_toast(&format!("Пакет: {text}"));
                        *batch_progress.borrow_mut() = None;
                    }
                }
            }

            if filmstrip_dirty {
                sync_filmstrip(&ui, &playlist, &thumbs);
            }
            // Статика: фоновых задач нет - таймер не нужен.
            if thumb_pending.get() == 0 && !fs_busy.get() && !batch_busy.get() {
                aux_timer.stop();
            }
        });
        *aux_poll_slot.borrow_mut() = Some(aux_poll);
    }

    {
        let open_path = Rc::clone(&open_path);
        ui.on_open_file(move || {
            if let Some(path) = pick_file() {
                tracing::info!(target: "app", path = %path.display(), "выбран файл в диалоге");
                open_path(path);
            }
        });
    }
    {
        // Ctrl+V: путь/файл из буфера обмена (резерв открытия наравне с
        // drag-and-drop - см. модуль `clipboard`).
        let open_path = Rc::clone(&open_path);
        let weak = ui.as_weak();
        ui.on_paste_file(move || {
            let Some(ui) = weak.upgrade() else { return };
            match clipboard::paste_path() {
                Some(path) => {
                    tracing::info!(target: "app", path = %path.display(), "Ctrl+V: файл из буфера обмена");
                    open_path(path);
                }
                None => {
                    tracing::info!(target: "app", "Ctrl+V: в буфере обмена нет пути к файлу");
                    ui.set_status_text("В буфере обмена нет пути к медиафайлу".into());
                }
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_minimize_requested(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_maximize_requested(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window()
                    .with_winit_window(|w| w.set_maximized(!w.is_maximized()));
            }
        });
    }
    ui.on_close_requested(|| {
        let _ = slint::quit_event_loop();
    });
    {
        let weak = ui.as_weak();
        ui.on_no_frame_changed(move |no_frame| {
            if let Some(ui) = weak.upgrade() {
                ui.window()
                    .with_winit_window(|w| w.set_decorations(!no_frame));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_start_drag(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    if let Err(err) = w.drag_window() {
                        tracing::warn!(target: "app", error = %err, "drag_window не удался");
                    }
                });
            }
        });
    }

    // ---- Ввод: зум / панорамирование / сброс вида ----
    // Координаты из Slint - логические пиксели; рендер работает в физических,
    // поэтому умножаем на scale_factor окна. Каждый ввод - один request_redraw.
    {
        let renderer = Rc::clone(&renderer);
        let editor = Rc::clone(&editor);
        let schedule_up = Rc::clone(&schedule_upgrade);
        let weak = ui.as_weak();
        ui.on_zoom_at(move |factor, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = ui.window().scale_factor();
            renderer.borrow_mut().zoom_at(factor, x * scale, y * scale);
            // Ручной зум сбивает подсветку режима вписывания в тулбаре.
            editor.borrow_mut().note_manual_zoom();
            if factor > 1.0 {
                schedule_up(0);
            }
            ui.window().request_redraw();
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_pan_by(move |dx, dy| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = ui.window().scale_factor();
            renderer.borrow_mut().pan_by(dx * scale, dy * scale);
            ui.window().request_redraw();
        });
    }
    {
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_reset_view(move || {
            let Some(ui) = weak.upgrade() else { return };
            renderer.borrow_mut().reset_view();
            ui.window().request_redraw();
        });
    }

    // ---- Редактор изображений: коллбэки тулбара/панелей ----
    {
        let editor = Rc::clone(&editor);
        ui.on_rotate_image(move |cw| {
            let mut ed = editor.borrow_mut();
            if cw {
                ed.transform(render::image_edit::Orientation::rotated_cw);
            } else {
                ed.transform(render::image_edit::Orientation::rotated_ccw);
            }
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_flip_image(move |horizontal| {
            let mut ed = editor.borrow_mut();
            if horizontal {
                ed.transform(render::image_edit::Orientation::flipped_horizontally);
            } else {
                ed.transform(render::image_edit::Orientation::flipped_vertically);
            }
        });
    }
    {
        let editor = Rc::clone(&editor);
        let schedule_up = Rc::clone(&schedule_upgrade);
        ui.on_fit_selected(move |mode| {
            let mode = match mode.clamp(0, 2) {
                0 => render::image_pass::FitMode::Fit,
                1 => render::image_pass::FitMode::Fill,
                _ => render::image_pass::FitMode::Percent,
            };
            if matches!(mode, render::image_pass::FitMode::Percent) {
                schedule_up(0);
            }
            editor.borrow_mut().set_fit_mode(mode);
        });
    }
    {
        let editor = Rc::clone(&editor);
        let schedule_up = Rc::clone(&schedule_upgrade);
        let weak = ui.as_weak();
        ui.on_crop_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_crop_open() {
                editor.borrow_mut().crop_cancel();
            } else {
                schedule_up(0);
                editor.borrow_mut().crop_begin();
            }
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_crop_apply(move || editor.borrow_mut().crop_apply());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_crop_cancel(move || editor.borrow_mut().crop_cancel());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_crop_preset(move |i| editor.borrow_mut().crop_preset(i));
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_crop_drag_start(move |x, y| editor.borrow_mut().crop_drag_start(x, y));
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_crop_drag_move(move |x, y| editor.borrow_mut().crop_drag_move(x, y));
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_crop_drag_end(move || editor.borrow_mut().crop_drag_end());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_undo_edit(move || editor.borrow_mut().undo());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_reset_edits(move || editor.borrow_mut().reset_all());
    }
    {
        let editor = Rc::clone(&editor);
        let schedule_up = Rc::clone(&schedule_upgrade);
        ui.on_resize_requested(move || {
            schedule_up(0);
            editor.borrow_mut().resize_begin();
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_resize_apply(move |_w, _h, _m| {
            // Поля читаются из UI-свойств (двусторонние) - аргументы игнорируются.
            editor.borrow_mut().resize_apply();
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_resize_cancel(move || editor.borrow_mut().resize_cancel());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_resize_field_changed(move |is_width| {
            editor.borrow_mut().resize_field_changed(is_width);
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_resize_percent(move |p| editor.borrow_mut().resize_percent(p));
    }
    {
        let editor = Rc::clone(&editor);
        let schedule_up = Rc::clone(&schedule_upgrade);
        ui.on_save_requested(move || {
            schedule_up(0);
            editor.borrow_mut().save_begin();
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_save_apply(move |fmt, q| editor.borrow_mut().save_apply(fmt, q));
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_save_cancel(move || editor.borrow_mut().save_cancel());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_save_format_changed(move |i| editor.borrow_mut().save_format_changed(i));
    }
    {
        let weak = ui.as_weak();
        let editor = Rc::clone(&editor);
        ui.on_color_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_color_open(!ui.get_color_open());
            if ui.get_color_open() {
                ui.set_resize_open(false);
                ui.set_save_open(false);
            }
            editor.borrow_mut().on_color_panel_toggled(ui.get_color_open());
        });
    }
    {
        // Слайдеры коррекции: единая таблица полей 0..12 (12 - поворот).
        let editor = Rc::clone(&editor);
        ui.on_color_changed(move |field, v| {
            editor.borrow_mut().set_color_field(field, v.clamp(0.0, 1.0));
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_color_reset(move || editor.borrow_mut().reset_color());
    }
    {
        // Ручной ввод значения цветокоррекции (LineEdit в панели, Enter).
        let editor = Rc::clone(&editor);
        ui.on_color_value_entered(move |field, text| {
            editor.borrow_mut().set_color_value_text(field, text.as_ref());
        });
    }
    {
        // Двойной клик по слайдеру: сброс одного параметра.
        let editor = Rc::clone(&editor);
        ui.on_color_param_reset(move |field| editor.borrow_mut().reset_color_field(field));
    }
    {
        // Начало жеста слайдера: undo-шаг = состояние до движения.
        let editor = Rc::clone(&editor);
        ui.on_color_drag_start(move |_| editor.borrow_mut().begin_color_edit());
    }
    {
        // Конец жеста слайдера (undo уже записан на drag-start).
        ui.on_color_drag_end(move |_| {});
    }
    {
        // Пресеты цветокоррекции (0..6), один пресет - один шаг undo.
        let editor = Rc::clone(&editor);
        ui.on_preset_selected(move |i| editor.borrow_mut().apply_preset(i));
    }
    {
        // Чекбокс «Автообрезка углов» (поворот).
        let editor = Rc::clone(&editor);
        ui.on_straighten_auto_changed(move |v| editor.borrow_mut().set_straighten_auto(v));
    }
    {
        // Копирование/вставка коррекций между фото (Ctrl+Shift+C / V).
        let editor = Rc::clone(&editor);
        ui.on_copy_correction(move || editor.borrow_mut().copy_correction());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_paste_correction(move || editor.borrow_mut().paste_correction());
    }
    {
        // Пипетка: тумблер (K), движение мыши, клик = копирование цвета.
        let editor = Rc::clone(&editor);
        let schedule_up = Rc::clone(&schedule_upgrade);
        let weak_ui = ui.as_weak();
        ui.on_eyedropper_toggle(move || {
            let mut ed = editor.borrow_mut();
            let active = ed.eyedropper_active();
            ed.set_eyedropper(!active);
            if !active {
                schedule_up(0);
                if let Some(ui) = weak_ui.upgrade() {
                    let mx = ui.get_last_mouse_x();
                    let my = ui.get_last_mouse_y();
                    if mx > 0.0 || my > 0.0 {
                        ui.set_eyedropper_x(mx);
                        ui.set_eyedropper_y(my);
                        ed.eyedropper_move(mx, my);
                    }
                }
            }
        });
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_eyedropper_move(move |x, y| editor.borrow_mut().eyedropper_move(x, y));
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_eyedropper_pick(move || editor.borrow_mut().eyedropper_pick());
    }
    {
        // Пипетка: копирование зафиксированного цвета выбранным форматом
        // (клик по строке окна форматов) + тост.
        let weak = ui.as_weak();
        let show_toast = Rc::clone(&show_toast);
        ui.on_eyedropper_format_copy(move |fmt| {
            let Some(ui) = weak.upgrade() else { return };
            let text: SharedString = match fmt.as_str() {
                "rgb" => ui.get_picked_rgb(),
                "rgba" => ui.get_picked_rgba(),
                "hsl" => ui.get_picked_hsl(),
                "glsl" => ui.get_picked_glsl(),
                _ => ui.get_picked_hex(),
            };
            if crate::clipboard::copy_text(&text) {
                show_toast(&format!("Скопировано: {text}"));
            } else {
                show_toast("Не удалось скопировать цвет");
            }
            ui.set_eyedropper_picked(false);
        });
    }
    {
        // Пипетка: закрыть окно форматов без копирования (Esc / клик мимо).
        let weak = ui.as_weak();
        ui.on_eyedropper_picker_close(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_eyedropper_picked(false);
            }
        });
    }
    {
        // Автозакрытие поповеров тулбара (Трансформация, Вид, Файл) при уходе курсора (1000мс дебаунс).
        let popover_timer = Rc::new(slint::Timer::default());
        let weak = ui.as_weak();
        ui.on_popover_hover_changed(move |hovered| {
            if hovered {
                popover_timer.stop();
            } else {
                let weak = weak.clone();
                popover_timer.start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(1000),
                    move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_trans_popover_open(false);
                            ui.set_view_popover_open(false);
                            ui.set_file_popover_open(false);
                        }
                    },
                );
            }
        });
    }
    {
        // Пикер «Свой цвет»: готовый hex (быстрые цвета, поле #RRGGBB).
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_bg_color_input(move |hex| {
            let Some(ui) = weak.upgrade() else { return };
            apply_bg_custom(&ui, &editor, hex.as_ref());
        });
    }
    {
        // Пикер «Свой цвет»: слайдер канала R/G/B (0..2), значение 0..1.
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_bg_slider_changed(move |ch, v| {
            let Some(ui) = weak.upgrade() else { return };
            let val = (v.clamp(0.0, 1.0) * 255.0).round() as i32;
            let (mut r, mut g, mut b) = (ui.get_bg_r(), ui.get_bg_g(), ui.get_bg_b());
            match ch {
                0 => r = val,
                1 => g = val,
                _ => b = val,
            }
            let hex = format!("#{r:02X}{g:02X}{b:02X}");
            apply_bg_custom(&ui, &editor, &hex);
        });
    }
    {
        // Режим фона (панель «Фон»): индекс 0..3 + hex «своего цвета»;
        // подсветка чипов + каналы пикера синхронизируются с фактом.
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_bg_mode_changed(move |index, hex| {
            let Some(ui) = weak.upgrade() else { return };
            editor.borrow_mut().set_bg_mode(index, hex.as_ref());
            ui.set_bg_mode_index(editor.borrow().bg_mode_index());
            if let Some((r, g, b)) = editor.borrow().bg_custom_rgb() {
                sync_bg_picker(&ui, r, g, b);
            }
        });
    }
    {
        // Кнопка «Фон» в тулбаре: открыть панель и подсветить текущий режим.
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_bg_toggle_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let open = !ui.get_bg_open();
            ui.set_bg_open(open);
            if open {
                ui.set_bg_mode_index(editor.borrow().bg_mode_index());
                if let Some((r, g, b)) = editor.borrow().bg_custom_rgb() {
                    sync_bg_picker(&ui, r, g, b);
                }
            }
        });
    }
    {
        // Redo (Ctrl+Y / Ctrl+Shift+Z / кнопка «Повтор»).
        let editor = Rc::clone(&editor);
        ui.on_redo_edit(move || editor.borrow_mut().redo());
    }
    {
        // «До/После»: удержание клавиши `\` или кнопки тулбара.
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_compare_hold(move |on| {
            // Подсветка - по факту переключения (без правок сравнивать нечего).
            let active = editor.borrow_mut().set_compare(on);
            if let Some(ui) = weak.upgrade() {
                ui.set_compare_active(active);
            }
        });
    }
    {
        // Индикатор масштаба: «150» + Enter - точный зум в процентах.
        let editor = Rc::clone(&editor);
        ui.on_zoom_percent_entered(move |text| {
            editor.borrow_mut().set_zoom_percent(text.trim().parse().unwrap_or(100.0));
        });
    }

    // ---- Управление плеером ----
    {
        let player = Rc::clone(&player);
        let timer = Rc::clone(&audio_timer);
        let video_timer = Rc::clone(&video_timer);
        let start_audio_poll = Rc::clone(&start_audio_poll);
        let start_video_timer = Rc::clone(&start_video_timer);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_toggle_play(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mut player = player.borrow_mut();
            if ui.get_playing() {
                player.pause();
                ui.set_playing(false);
                timer.stop(); // пауза - таймер таймлайна не нужен
                // Видео: перерисовки на паузе не запрашиваются (сон);
                // VideoPass отличает нарочитую паузу от гейта старта
                // (снятие гейта не расталкивает паузу пользователя).
                if player.has_video() {
                    renderer.borrow_mut().video_pass_mut().on_pause_changed(true);
                    video_timer.stop();
                }
            } else {
                // Трек на конце - начать с нуля.
                let dur_us = (ui.get_duration_sec() * 1.0e6) as u64;
                let pos = player.position_us().unwrap_or(0);
                if dur_us > 0 && pos.saturating_add(500_000) >= dur_us {
                    let _ = player.seek(0);
                    ui.set_position_sec(0.0);
                    ui.set_position_text("0:00".into());
                }
                player.resume();
                ui.set_playing(true);
                start_audio_poll();
                if player.has_video() {
                    renderer.borrow_mut().video_pass_mut().on_pause_changed(false);
                    start_video_timer();
                    ui.window().request_redraw();
                }
            }
        });
    }
    {
        let advance = Rc::clone(&advance_track);
        ui.on_next_track(move || advance(1));
        let advance = Rc::clone(&advance_track);
        ui.on_prev_track(move || advance(-1));
    }
    {
        let player = Rc::clone(&player);
        let renderer = Rc::clone(&renderer);
        let weak = ui.as_weak();
        ui.on_seek_to(move |sec| {
            let Some(ui) = weak.upgrade() else { return };
            // Не перематывать ЗА конец потока: клик по таймлайну у самой
            // границы (и Right-arrow до упора) давал pos_us > duration_us -
            // av_seek_frame/symphonia ругались в консоль и сыпали warn'ы
            // декодера. Точная граница = последняя микросекунда потока.
            let dur_us = (ui.get_duration_sec() * 1.0e6) as u64;
            let mut us = (sec.max(0.0) * 1.0e6) as u64;
            if dur_us > 0 {
                us = us.min(dur_us.saturating_sub(1));
            }
            let _ = player.borrow_mut().seek(us);
            // Видео: сброс локальных Instant-часов (кадры нового поколения),
            // пересборка трека субтитров (дубли перемотанного диапазона).
            renderer.borrow_mut().video_pass_mut().on_seek();
            renderer.borrow_mut().video_pass_mut().on_sub_seek();
            ui.set_position_sec(sec.max(0.0));
            ui.set_position_text(fmt_time(us).into());
            ui.window().request_redraw();
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_set_volume(move |v| {
            let Some(ui) = weak.upgrade() else { return };
            let v = v.clamp(0.0, 1.0);
            player.borrow().set_volume(v);
            ui.set_volume(v);
            if v > 0.0 && ui.get_muted() {
                player.borrow().set_muted(false);
                ui.set_muted(false);
            }
        });
    }
    {
        let player = Rc::clone(&player);
        let weak = ui.as_weak();
        ui.on_toggle_mute(move || {
            let Some(ui) = weak.upgrade() else { return };
            let muted = !ui.get_muted();
            player.borrow().set_muted(muted);
            ui.set_muted(muted);
        });
    }

    // ---- Настройки (панель + горячие клавиши) ----
    {
        let video_prefs = Rc::clone(&video_prefs);
        let weak = ui.as_weak();
        ui.on_settings_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_settings_open() {
                refresh_settings_panel(&ui, &video_prefs.borrow());
            }
            ui.set_settings_open(!ui.get_settings_open());
            ui.window().request_redraw();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_quality_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            settings::global().set_quality(settings::Quality::from_u8(i.clamp(0, 2) as u8));
            ui.window().request_redraw();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_deband_changed(move |v| {
            settings::global().set_deband(v);
            if let Some(ui) = weak.upgrade() {
                ui.window().request_redraw();
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_dither_changed(move |v| {
            settings::global().set_dither(v);
            if let Some(ui) = weak.upgrade() {
                ui.window().request_redraw();
            }
        });
    }
    {
        ui.on_settings_hwaccel_changed(move |v| {
            // Применяется при следующем открытии/переоткрытии видео.
            settings::global().set_hwaccel(v);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_sub_mode_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            settings::global().set_sub_mode(settings::SubMode::from_u8(i.clamp(0, 3) as u8));
            ui.set_sub_mode_index(i.clamp(0, 3));
            ui.window().request_redraw();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cycle_sub_mode(move || {
            let Some(ui) = weak.upgrade() else { return };
            let mode = settings::global().cycle_sub_mode();
            ui.set_sub_mode_index(mode as u8 as i32);
            ui.window().request_redraw();
        });
    }
    {
        let video_prefs = Rc::clone(&video_prefs);
        let reopen = Rc::clone(&reopen_video);
        let weak = ui.as_weak();
        ui.on_settings_audio_track_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let idx = if i <= 0 {
                None
            } else {
                video_prefs
                    .borrow()
                    .audio_streams
                    .get((i - 1) as usize)
                    .map(|s| s.index)
            };
            video_prefs.borrow_mut().audio = idx;
            ui.set_audio_track_index(i.clamp(0, 1000));
            reopen();
        });
    }
    {
        let video_prefs = Rc::clone(&video_prefs);
        let reopen = Rc::clone(&reopen_video);
        let weak = ui.as_weak();
        ui.on_settings_sub_track_changed(move |i| {
            let Some(ui) = weak.upgrade() else { return };
            let sel = {
                let prefs = video_prefs.borrow();
                if i <= 0 {
                    SubSelection::Auto
                } else if i == 1 {
                    SubSelection::Off
                } else {
                    let n = prefs.sub_streams.len() as i32;
                    if i - 2 < n {
                        prefs
                            .sub_streams
                            .get((i - 2) as usize)
                            .map(|s| SubSelection::Container(s.index))
                            .unwrap_or(SubSelection::Auto)
                    } else if prefs.has_external {
                        SubSelection::External
                    } else {
                        SubSelection::Auto
                    }
                }
            };
            video_prefs.borrow_mut().sub = sel;
            ui.set_sub_track_index(i.clamp(0, 10_000));
            ui.set_subtitle_text(String::new().into());
            reopen();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_load_shaders(move || {
            let Some(ui) = weak.upgrade() else { return };
            let paths = dialog::pick_files(
                "Пользовательские шейдеры libplacebo",
                &[("Шейдеры (Anime4K, FSRCNNX и др.)", &["glsl", "hook", "ash"])],
            );
            if paths.is_empty() {
                tracing::info!(target: "app", "выбор шейдеров отменён");
                return;
            }
            let picked = paths.len();
            let g = settings::global();
            let base = g.shader_paths().len();
            ui.set_shader_count((base + picked) as i32);
            // Чтение файлов в рабочем потоке (UI-поток не читает диск).
            // `settings::global()` - &'static, живёт весь процесс.
            std::thread::spawn(move || {
                let mut loaded = 0;
                for p in paths {
                    match std::fs::read(&p) {
                        Ok(data) => {
                            let name = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("shader")
                                .to_string();
                            g.push_shader(p, Some(settings::ShaderSource { name, data }));
                            loaded += 1;
                        }
                        Err(err) => {
                            tracing::warn!(target: "app", error = %err, path = %p.display(), "шейдер не читается");
                        }
                    }
                }
                g.mark_shaders_dirty();
                tracing::info!(target: "app", loaded, "шейдеры прочитаны (будут разобраны на ближайшем кадре)");
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_clear_shaders(move || {
            let Some(ui) = weak.upgrade() else { return };
            settings::global().clear_shaders();
            ui.set_shader_count(0);
            tracing::info!(target: "app", "шейдеры сброшены");
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_load_icc(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some(path) = dialog::pick_file(
                "ICC-профиль монитора",
                &[("ICC-профиль", &["icc", "icm"])],
            ) else {
                tracing::info!(target: "app", "выбор ICC-профиля отменён");
                return;
            };
            ui.set_icc_path(path.display().to_string().into());
            // Чтение профиля в рабочем потоке.
            std::thread::spawn(move || match std::fs::read(&path) {
                Ok(bytes) => {
                    settings::global().set_icc(Some(path), Some(bytes));
                    tracing::info!(target: "app", "ICC-профиль прочитан (применится на ближайшем кадре)");
                }
                Err(err) => {
                    tracing::warn!(target: "app", error = %err, "ICC-профиль не читается");
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_settings_remove_icc(move || {
            let Some(ui) = weak.upgrade() else { return };
            settings::global().set_icc(None, None);
            ui.set_icc_path(String::new().into());
        });
    }

    // ---- Панель «Характеристики медиа» (клавиша I / ⓘ в HUD) ----
    {
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let current_media = Rc::clone(&current_media);
        let audio_info = Rc::clone(&audio_info);
        let gps_slot = Rc::clone(&gps_slot);
        let weak = ui.as_weak();
        ui.on_info_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_info_open() {
                refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info, &gps_slot);
            }
            ui.set_info_open(!ui.get_info_open());
            ui.window().request_redraw();
        });
    }
    {
        // «Копировать характеристики»: собрать актуальные строки и положить
        // их в буфер обмена текстом (wl-copy / xclip).
        let renderer = Rc::clone(&renderer);
        let player = Rc::clone(&player);
        let current_media = Rc::clone(&current_media);
        let audio_info = Rc::clone(&audio_info);
        let gps_slot = Rc::clone(&gps_slot);
        let weak = ui.as_weak();
        ui.on_info_copy(move || {
            let Some(ui) = weak.upgrade() else { return };
            refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info, &gps_slot);
            let model = ui.get_info_rows();
            let rows: Vec<InfoRow> = slint::Model::iter(&model).collect();
            let text = info_rows_to_text(&rows);
            if !clipboard::copy_text(&text) {
                tracing::warn!(target: "app", "копирование не удалось: нет wl-copy/xclip");
                ui.set_status_text("Не удалось скопировать: нет wl-copy/xclip".into());
            }
        });
    }
    {
        let fullscreen = Rc::clone(&fullscreen);
        let weak = ui.as_weak();
        ui.on_toggle_fullscreen(move || {
            let Some(ui) = weak.upgrade() else { return };
            let on = !fullscreen.get();
            fullscreen.set(on);
            // Свойство для Esc (выход, если не открыт кроп/диалог).
            ui.set_fullscreen(on);
            tracing::info!(target: "app", fullscreen = on, "полноэкранный режим");
            ui.window().with_winit_window(|w| {
                w.set_fullscreen(if on {
                    Some(winit::window::Fullscreen::Borderless(None))
                } else {
                    None
                });
            });
        });
    }

    // ---- Этап 3: просмотр и файловые операции (коллбэки UI) ----
    {
        // Клик по кадру: пауза слайдшоу.
        let pause = Rc::clone(&pause_slideshow);
        let weak = ui.as_weak();
        ui.on_pointer_down(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_slideshow_running() {
                pause();
            }
        });
    }
    {
        // Стрелки ←/→: соседнее изображение папки.
        let nav = Rc::clone(&nav_image);
        ui.on_nav_image(move |dir| nav(if dir < 0 { -1 } else { 1 }));
    }
    {
        // Слайдшоу: тумблер (кнопка тулбара / Space) и выбор интервала.
        let start = Rc::clone(&start_slideshow);
        let pause = Rc::clone(&pause_slideshow);
        let weak = ui.as_weak();
        ui.on_slideshow_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_slideshow_running() {
                pause();
            } else {
                start();
            }
        });
        let start = Rc::clone(&start_slideshow);
        let pause = Rc::clone(&pause_slideshow);
        let weak = ui.as_weak();
        ui.on_slideshow_interval_changed(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_slideshow_interval(index.clamp(0, 3));
            // Смена интервала на ходу: перезапуск с новым периодом.
            if ui.get_slideshow_running() {
                pause();
                start();
            }
        });
    }
    {
        // Лента миниатюр: тумблер (T / кнопка) + запрос миниатюр окна.
        let playlist = Rc::clone(&playlist);
        let thumbs = Rc::clone(&thumbs);
        let thumb_in_flight = Rc::clone(&thumb_in_flight);
        let thumb_pending = Rc::clone(&thumb_pending);
        let thumb_jobs = thumb_jobs_tx.clone();
        let first_frame = Rc::clone(&first_frame);
        let start_aux = Rc::clone(&start_aux);
        let weak = ui.as_weak();
        ui.on_filmstrip_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            let open = !ui.get_filmstrip_open();
            ui.set_filmstrip_open(open);
            if open {
                sync_filmstrip(&ui, &playlist, &thumbs);
                if request_thumbs(
                    &playlist,
                    &thumbs,
                    &thumb_in_flight,
                    &thumb_pending,
                    &first_frame,
                    &thumb_jobs,
                ) > 0
                {
                    start_aux();
                }
            }
            ui.window().request_redraw();
        });
    }
    {
        // Клик по миниатюре: прыжок курсора плейлиста + быстрый переход через switch_image.
        let playlist = Rc::clone(&playlist);
        let switch_image = Rc::clone(&switch_image);
        let thumbs = Rc::clone(&thumbs);
        let weak = ui.as_weak();
        ui.on_filmstrip_clicked(move |path| {
            let Some(ui) = weak.upgrade() else { return };
            let path = PathBuf::from(path.as_str());
            if playlist.borrow_mut().jump_to(&path) {
                sync_filmstrip(&ui, &playlist, &thumbs);
                switch_image(path, false);
            }
        });
    }
    {
        // Ctrl+C: копировать изображение с правками (PNG в буфер обмена).
        let editor = Rc::clone(&editor);
        ui.on_copy_image(move || editor.borrow_mut().copy_image_to_clipboard());
    }
    // Delete: удалить текущий файл в корзину (механизм корзины обратим;
    // воркер → событие → aux-цикл → UI). Отдельное замыкание - им же
    // пользуется диагностический хук KOMA_FS=trash.
    let delete_current: Rc<dyn Fn()> = {
        let current_media = Rc::clone(&current_media);
        let fs_tx = fs_tx.clone();
        let fs_busy = Rc::clone(&fs_busy);
        let start_aux = Rc::clone(&start_aux);
        let pause = Rc::clone(&pause_slideshow);
        Rc::new(move || {
            let Some((path, kind)) = current_media.borrow().clone() else { return };
            if kind != router::MediaKind::Image || fs_busy.get() {
                return;
            }
            fs_busy.set(true);
            pause();
            let tx = fs_tx.clone();
            start_aux();
            std::thread::spawn(move || {
                let result = files::trash_file(&path);
                let _ = tx.send(FsEvent::Trashed { old: path, result });
            });
        })
    };
    ui.on_delete_file({
        let delete_current = Rc::clone(&delete_current);
        move || delete_current()
    });
    {
        // F2: открыть диалог переименования (имя до расширения).
        let current_media = Rc::clone(&current_media);
        let weak = ui.as_weak();
        ui.on_rename_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some((path, kind)) = current_media.borrow().clone() else { return };
            if kind != router::MediaKind::Image {
                return;
            }
            let base = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            ui.set_rename_base(base.clone().into());
            ui.set_rename_ext(ext.clone().into());
            ui.set_rename_new_ext(ext.into());
            ui.set_rename_text(base.into());
            ui.set_rename_open(true);
        });
    }
    // Применение переименования: валидация + воркер + событие (замыкание
    // переиспользуется диагностическим хуком KOMA_FS=rename).
    #[allow(clippy::type_complexity)]
    let apply_rename: Rc<dyn Fn(&str, &str)> = {
        let current_media = Rc::clone(&current_media);
        let fs_tx = fs_tx.clone();
        let fs_busy = Rc::clone(&fs_busy);
        let start_aux = Rc::clone(&start_aux);
        let weak = ui.as_weak();
        Rc::new(move |name, new_ext| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_rename_open(false);
            let Some((path, kind)) = current_media.borrow().clone() else { return };
            if kind != router::MediaKind::Image || fs_busy.get() {
                return;
            }
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            let old_ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_lowercase();
            let target_ext = {
                let s = new_ext.trim().trim_start_matches('.').to_lowercase();
                if s.is_empty() { old_ext.clone() } else { s }
            };
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if name == stem && target_ext == old_ext {
                return; // без изменений
            }
            let new_path = path.with_file_name(format!("{name}.{target_ext}"));
            if new_path.exists() && new_path != path {
                ui.set_status_text(format!("Файл уже существует: {}", new_path.display()).into());
                return;
            }
            fs_busy.set(true);
            let tx = fs_tx.clone();
            start_aux();
            let export_fmt = render::image_edit::ExportFormat::from_extension(&target_ext);
            std::thread::spawn(move || {
                let result = if let Some(fmt) = export_fmt && target_ext != old_ext {
                    (|| -> anyhow::Result<()> {
                        let decoded = render::image_pass::decode_image_file(&path)?;
                        let pixels = decoded.pixels;
                        let data = render::image_edit::export_pixels(
                            &pixels,
                            decoded.width,
                            decoded.height,
                            render::image_edit::Orientation::default(),
                            None,
                            render::image_edit::ColorAdjustment::default(),
                            fmt,
                            92,
                            0.0,
                            false,
                        )?;
                        std::fs::write(&new_path, &data)?;
                        let _ = std::fs::remove_file(&path);
                        Ok(())
                    })()
                } else {
                    std::fs::rename(&path, &new_path).map_err(anyhow::Error::from)
                };
                let _ = tx.send(FsEvent::Renamed { old: path, new: new_path, result });
            });
        })
    };
    ui.on_rename_apply({
        let apply_rename = Rc::clone(&apply_rename);
        move |name, ext| apply_rename(&name, &ext)
    });
    {
        let weak = ui.as_weak();
        ui.on_rename_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_rename_open(false);
            }
        });
    }
    {
        // Ctrl+S: «Сохранить» в текущий файл - подтверждение перезаписи,
        // если не выбрано «Больше не спрашивать в сессии».
        let current_media = Rc::clone(&current_media);
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_save_direct_requested(move || {
            let Some(ui) = weak.upgrade() else { return };
            let Some((path, kind)) = current_media.borrow().clone() else { return };
            if kind != router::MediaKind::Image {
                return;
            }
            if ui.get_overwrite_dont_ask() {
                editor.borrow_mut().save_direct();
            } else {
                ui.set_overwrite_name(
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("?")
                        .to_string()
                        .into(),
                );
                ui.set_overwrite_dont_ask(false);
                ui.set_overwrite_open(true);
            }
        });
    }
    {
        // Подтверждение перезаписи: сохраняем; отметка чекбокса - на сессию.
        let editor = Rc::clone(&editor);
        let prefetch_cache = Arc::clone(&prefetch_cache);
        let thumbs = Rc::clone(&thumbs);
        let current_media = Rc::clone(&current_media);
        let weak = ui.as_weak();
        ui.on_overwrite_confirm(move |dont_ask| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_overwrite_open(false);
            if dont_ask {
                ui.set_overwrite_dont_ask(true);
            }
            // Кэш предзагрузки и миниатюра устареют после записи на диск.
            if let Some((path, _)) = current_media.borrow().as_ref() {
                prefetch_cache.invalidate(path);
                thumbs.borrow_mut().remove(path);
            }
            editor.borrow_mut().save_direct();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_overwrite_cancel(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_overwrite_open(false);
            }
        });
    }
    {
        // GPS: OpenStreetMap в системном браузере.
        let gps_slot = Rc::clone(&gps_slot);
        let weak = ui.as_weak();
        ui.on_open_map(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(gps) = gps_slot.borrow().as_ref() {
                files::open_url(&osm_url(gps));
            } else {
                ui.set_status_text("У файла нет GPS-геометки".into());
            }
        });
    }
    {
        // GPS: десятичные координаты в буфер обмена.
        let gps_slot = Rc::clone(&gps_slot);
        let show_toast = Rc::clone(&show_toast);
        let weak = ui.as_weak();
        ui.on_copy_coords(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(gps) = gps_slot.borrow().as_ref() {
                let text = format!("{:.6}, {:.6}", gps.lat, gps.lon);
                if clipboard::copy_text(&text) {
                    show_toast("Координаты скопированы");
                } else {
                    ui.set_status_text("Не удалось скопировать: нет wl-copy/xclip".into());
                }
            }
        });
    }
    {
        // «Показать в папке»: файловый менеджер с выделением файла.
        let current_media = Rc::clone(&current_media);
        let weak = ui.as_weak();
        ui.on_show_in_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some((path, _)) = current_media.borrow().as_ref()
                && !files::show_in_file_manager(path)
            {
                ui.set_status_text("Не удалось открыть файловый менеджер".into());
            }
        });
    }

    // ---- Пакетная обработка ----
    {
        // Пересчёт числа файлов к обработке (источник: папка / выбор).
        let weak = ui.as_weak();
        let weak_upd = weak.clone();
        let bf_for_update = Rc::clone(&batch_files);
        let pl_for_update = Rc::clone(&playlist);
        let update: Rc<dyn Fn(i32)> = Rc::new(move |source_index: i32| {
            let Some(ui) = weak_upd.upgrade() else { return };
            let n = match source_index {
                1 => bf_for_update.borrow().len(),
                _ => pl_for_update
                    .borrow()
                    .items()
                    .iter()
                    .filter(|m| m.kind == router::MediaKind::Image)
                    .count(),
            };
            ui.set_batch_file_count(n as i32);
        });

        ui.on_batch_pick_files({
            let batch_files = Rc::clone(&batch_files);
            let weak = weak.clone();
            let update = Rc::clone(&update);
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let picked = dialog::pick_files(
                    "Выбрать изображения для пакетной обработки",
                    &[("Изображения", router::IMAGE_EXTS)],
                );
                if !picked.is_empty() {
                    *batch_files.borrow_mut() = picked;
                    ui.set_batch_source_index(1);
                    update(1);
                }
            }
        });
        ui.on_batch_start({
            let editor = Rc::clone(&editor);
            let current_media = Rc::clone(&current_media);
            let playlist = Rc::clone(&playlist);
            let batch_files = Rc::clone(&batch_files);
            let batch_progress = Rc::clone(&batch_progress);
            let batch_busy = Rc::clone(&batch_busy);
            let tx2 = batch_tx.clone();
            let start_aux = Rc::clone(&start_aux);
            let weak = weak.clone();
            let update = Rc::clone(&update);
            move || {
                let Some(ui) = weak.upgrade() else { return };
                if batch_busy.get() {
                    return;
                }
                let source = ui.get_batch_source_index();
                let files: Vec<PathBuf> = match source {
                    1 => batch_files.borrow().clone(),
                    _ => playlist
                        .borrow()
                        .items()
                        .iter()
                        .filter(|m| m.kind == router::MediaKind::Image)
                        .map(|m| m.path.clone())
                        .collect(),
                };
                update(source);
                if files.is_empty() {
                    ui.set_status_text("Пакет: нет изображений для обработки".into());
                    return;
                }
                let out_dir = {
                    let dir = ui.get_batch_out_dir().to_string();
                    if dir.trim().is_empty() {
                        // По умолчанию - папка текущего файла (суффикс
                        // _edited не даёт перезаписать исходники).
                        current_media
                            .borrow()
                            .as_ref()
                            .and_then(|(p, _)| p.parent().map(Path::to_path_buf))
                            .unwrap_or_else(|| PathBuf::from("."))
                    } else {
                        PathBuf::from(dir)
                    }
                };
                let correction = if ui.get_batch_apply_edits() {
                    editor.borrow().batch_correction()
                } else {
                    None
                };
                let resize = match ui.get_batch_resize_mode() {
                    1 => batch::BatchResize::LongSide(
                        ui.get_batch_resize_long().parse().unwrap_or(2000).max(16),
                    ),
                    2 => batch::BatchResize::Fixed(
                        ui.get_batch_resize_w().parse().unwrap_or(1920).max(1),
                        ui.get_batch_resize_h().parse().unwrap_or(1080).max(1),
                    ),
                    _ => batch::BatchResize::None,
                };
                let format = match ui.get_batch_format_index().clamp(0, 3) {
                    0 => render::image_edit::ExportFormat::Png,
                    1 => render::image_edit::ExportFormat::Jpeg,
                    2 => render::image_edit::ExportFormat::Webp,
                    _ => render::image_edit::ExportFormat::Bmp,
                };
                let options = batch::BatchOptions {
                    files,
                    correction,
                    resize,
                    format,
                    quality: ui.get_batch_quality().clamp(1, 100) as u8,
                    out_dir,
                    suffix: "_edited".into(),
                };
                let total = options.files.len();
                let progress = Arc::new(batch::BatchProgress::new(total));
                *batch_progress.borrow_mut() = Some(Arc::clone(&progress));
                batch_busy.set(true);
                ui.set_batch_running(true);
                ui.set_batch_done(0);
                ui.set_batch_total(total as i32);
                ui.set_batch_result(String::new().into());
                start_aux();
                let tx3 = tx2.clone();
                std::thread::spawn(move || {
                    batch::run(options, progress, tx3);
                });
            }
        });
        ui.on_batch_cancel({
            let batch_progress = Rc::clone(&batch_progress);
            move || {
                if let Some(p) = batch_progress.borrow().as_ref() {
                    p.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        ui.on_batch_pick_dir({
            let weak = weak.clone();
            move || {
                let Some(ui) = weak.upgrade() else { return };
                if let Some(dir) = dialog::pick_dir("Целевая папка пакетной обработки") {
                    ui.set_batch_out_dir(dir.display().to_string().into());
                }
            }
        });
    }


    ui.show()?;

    // Явный курсор по умолчанию на старте (Wayland может дать произвольный).
    ui.window().with_winit_window(|w| {
        w.set_cursor(Cursor::Icon(CursorIcon::Default));
    });

    // Первый отрисованный кадр: RedrawRequested из winit event loop;
    // там же перехват drag-and-drop (до обработки Slint'ом) и мышь для HUD.
    // (first_frame объявлен в примитивах этапа 3 - гейт фоновых задач.)
    let flag = Rc::clone(&first_frame);
    // После первого кадра: предзагрузка соседей и миниатюры ленты стартуют
    // ровно здесь (гейт пройден; декод первого фото мог примениться раньше).
    let post_thumbs = Rc::clone(&thumbs);
    let post_in_flight = Rc::clone(&thumb_in_flight);
    let post_pending = Rc::clone(&thumb_pending);
    let post_jobs = thumb_jobs_tx.clone();
    let post_playlist = Rc::clone(&playlist);
    let post_prefetch = Arc::clone(&prefetch_cache);
    let post_media = Rc::clone(&current_media);
    let post_aux = Rc::clone(&start_aux);
    let open_path_drop = Rc::clone(&open_path);
    let wake_hud_mouse = Rc::clone(&wake_hud);
    let eyedropper_ui = ui.as_weak();
    let eyedropper_editor = Rc::clone(&editor);
    ui.window().on_winit_window_event(move |slint_window, event| {
        match event {
            winit::event::WindowEvent::RedrawRequested => {
                if !flag.get() {
                    flag.set(true);
                    prof::mark("ui: первый кадр отрисован (RedrawRequested)");
                    // Фоновые задачи этапа 3 (строго после показа первого кадра).
                    if request_thumbs(
                        &post_playlist,
                        &post_thumbs,
                        &post_in_flight,
                        &post_pending,
                        &flag,
                        &post_jobs,
                    ) > 0
                    {
                        post_aux();
                    }
                    spawn_prefetch(&post_prefetch, &post_playlist, &post_media, &flag);
                }
            }
            winit::event::WindowEvent::DroppedFile(path) => {
                // Настоящий drag-and-drop: X11/XWayland/Windows - апстримный
                // winit; нативный Wayland - локальный патч winit
                // (patches/winit: wl_data_device_manager, строгий Copy,
                // асинхронное чтение pipe, отложенный DroppedFile до EOF).
                // Ctrl+V (`paste-file`) остаётся резервом на всех платформах.
                tracing::info!(target: "app", path = %path.display(), "drag-and-drop: файл получен");
                open_path_drop(path.clone());
                slint_window.request_redraw();
                return EventResult::PreventDefault;
            }
            // Любая активность мыши: показать HUD и перевзвести автоскрытие.
            winit::event::WindowEvent::CursorMoved { position, .. } => {
                wake_hud_mouse();
                if let Some(ui) = eyedropper_ui.upgrade()
                    && ui.get_eyedropper_active()
                    && !ui.get_eyedropper_picked()
                {
                    let scale = slint_window.scale_factor();
                    let lx = (position.x / scale as f64) as f32;
                    let ly = (position.y / scale as f64) as f32;
                    ui.set_last_mouse_x(lx);
                    ui.set_last_mouse_y(ly);
                    ui.set_eyedropper_x(lx);
                    ui.set_eyedropper_y(ly);
                    eyedropper_editor.borrow_mut().eyedropper_move(lx, ly);
                }
            }
            winit::event::WindowEvent::MouseInput { .. } => {
                wake_hud_mouse();
            }
            _ => {}
        }
        EventResult::Propagate
    });

    // ---- Диагностические env-хуки (Этап 4) ----
    // KOMA_SUB_MODE=0..3 - стартовый режим субтитров (full/simplified/text/off);
    // KOMA_SHADERS="a.hook:b.glsl" - пользовательские шейдеры libplacebo
    // (читаются в рабочем потоке; UI-поток не читает диск).
    if let Ok(mode) = std::env::var("KOMA_SUB_MODE")
        && let Ok(v) = mode.trim().parse::<u8>()
    {
        settings::global().set_sub_mode(settings::SubMode::from_u8(v.clamp(0, 3)));
        tracing::info!(target: "app", mode = v, "KOMA_SUB_MODE");
    }
    if std::env::var("KOMA_HUD").as_deref() == Ok("fixed") {
        ui.set_overlay_hud(false);
        tracing::info!(target: "app", "KOMA_HUD=fixed: закреплённый титлбар");
    }
    if let Ok(list) = std::env::var("KOMA_SHADERS") {
        let paths: Vec<PathBuf> = list
            .split(':')
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .collect();
        let count = paths.len();
        if count > 0 {
            ui.set_shader_count(count as i32);
            let g = settings::global();
            std::thread::spawn(move || {
                for p in paths {
                    match std::fs::read(&p) {
                        Ok(data) => {
                            let name = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("shader")
                                .to_string();
                            g.push_shader(p, Some(settings::ShaderSource { name, data }));
                        }
                        Err(err) => {
                            tracing::warn!(target: "app", error = %err, "KOMA_SHADERS: файл не читается");
                        }
                    }
                }
                g.mark_shaders_dirty();
            });
            tracing::info!(target: "app", count, "KOMA_SHADERS");
        }
    }

    // ---- CLI-аргумент: путь к медиафайлу ----
    if let Some(path) = cli_arg.clone() {
        if early_decode {
            // Изображение уже декодируется с t=0 (параллельно окну/GL):
            // повторный spawn_decode не нужен - только UI-состояние и взвод
            // таймера опроса результата.
            start_poll();
            show_image_ui(&path);
        } else {
            open_path(path);
        }
    }

    // ---- Диагностический env-хук: KOMA_PANEL=settings|info ----
    // (как KOMA_SUB_MODE/KOMA_SHADERS выше). Открывает указанную панель на
    // старте (проверка вёрстки поверх живого кадра; закрытие - Esc или клик
    // по занавесу). Для CLI-изображения панель «ⓘ» откроется в poll-цикле,
    // когда декод завершится (`diag_info_pending`).
    // Несколько панелей - через запятую: KOMA_PANEL=color,bg.
    for panel in std::env::var("KOMA_PANEL")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
    {
        match panel {
        // Панели редактора изображений (проверка вёрстки поверх живого кадра).
        "crop" => {
            editor.borrow_mut().crop_begin();
            tracing::info!(target: "app", "KOMA_PANEL=crop: режим кропа на старте");
        }
        "color" => {
            ui.set_color_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=color: панель цвета на старте");
        }
        "trans" => {
            ui.set_trans_popover_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=trans: поповер трансформации");
        }
        "view" => {
            ui.set_view_popover_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=view: поповер вида");
        }
        "file" => {
            ui.set_file_popover_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=file: поповер файла");
        }
        "bg" => {
            ui.set_bg_open(true);
            // Сразу режим «Свой цвет» с пикером (проверка вёрстки пикера).
            let hex = std::env::var("KOMA_BG_COLOR").unwrap_or_else(|_| "#12121a".into());
            apply_bg_custom(&ui, &editor, &hex);
            tracing::info!(target: "app", "KOMA_PANEL=bg: панель фона на старте (пикер)");
        }
        "menu" => {
            // Контекстное меню ПКМ по центру-трети окна (проверка вёрстки);
            // координаты - после map (окно до него нулевого размера).
            ui.set_ctx_open(true);
            let weak = ui.as_weak();
            Box::leak(Box::new(slint::Timer::default())).start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(400),
                move || {
                    let Some(ui) = weak.upgrade() else { return };
                    let sf = ui.window().scale_factor();
                    let size = ui.window().size();
                    ui.set_ctx_x(size.width as f32 / sf / 2.0);
                    ui.set_ctx_y(size.height as f32 / sf / 4.0);
                },
            );
            tracing::info!(target: "app", "KOMA_PANEL=menu: контекстное меню на старте");
        }
        "resize" => {
            editor.borrow_mut().resize_begin();
            tracing::info!(target: "app", "KOMA_PANEL=resize: панель ресайза на старте");
        }
        "save" => {
            editor.borrow_mut().save_begin();
            tracing::info!(target: "app", "KOMA_PANEL=save: панель сохранения на старте");
        }
        "filmstrip" => {
            ui.set_filmstrip_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=filmstrip: лента миниатюр на старте");
        }
        "eyedropper" => {
            let ed = Rc::clone(&editor);
            let weak_ui = ui.as_weak();
            let timer = Box::leak(Box::new(slint::Timer::default()));
            let tick_timer = &*timer;
            timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
                let Some(ui) = weak_ui.upgrade() else { return };
                if !ui.get_has_image() {
                    return;
                }
                let mut ed = ed.borrow_mut();
                ed.set_eyedropper(true);
                ui.set_eyedropper_x(400.0);
                ui.set_eyedropper_y(300.0);
                ed.eyedropper_move(400.0, 300.0);
                ui.window().request_redraw();
                let hex = ui.get_eyedropper_hex();
                if !hex.is_empty() {
                    tick_timer.stop();
                    tracing::info!(target: "app", hex = %hex, "KOMA_PANEL=eyedropper: пипетка активирована на кадре");
                }
            });
            tracing::info!(target: "app", "KOMA_PANEL=eyedropper: пипетка на старте");
        }
        "rename" => {
            // Диалог переименования с реальным именем открытого файла
            // (клик по панели не нужен - проверка вёрстки).
            if early_decode
                && let Some(path) = cli_arg.as_ref()
            {
                let base = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                let ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                ui.set_rename_base(base.clone().into());
                ui.set_rename_ext(ext.clone().into());
                ui.set_rename_new_ext(ext.into());
                ui.set_rename_text(base.into());
            }
            ui.set_rename_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=rename: диалог переименования на старте");
        }
        "overwrite" => {
            ui.set_overwrite_name("фото-2026-11-16.png".into());
            ui.set_overwrite_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=overwrite: подтверждение перезаписи на старте");
        }
        "batch" => {
            ui.set_batch_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=batch: панель пакетной обработки на старте");
        }
        "settings" => {
            refresh_settings_panel(&ui, &video_prefs.borrow());
            ui.set_settings_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=settings: панель открыта на старте");
        }
        "info" => {
            if early_decode {
                diag_info_pending.set(true);
            } else {
                // Аудио/видео: характеристики приходят асинхронно (событие
                // Started / первый кадр) - открыть с задержкой, имитируя
                // реальное нажатие I после старта воспроизведения.
                let weak = ui.as_weak();
                let renderer = Rc::clone(&renderer);
                let player = Rc::clone(&player);
                let current_media = Rc::clone(&current_media);
                let audio_info = Rc::clone(&audio_info);
                let gps_slot = Rc::clone(&gps_slot);
                // Таймер намеренно «утекает» (diagnostic-хук живёт весь
                // процесс): сброшенный Timer остановился бы до срабатывания.
                Box::leak(Box::new(slint::Timer::default())).start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(1200),
                    move || {
                        let Some(ui) = weak.upgrade() else { return };
                        refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info, &gps_slot);
                        ui.set_info_open(true);
                    },
                );
            }
            tracing::info!(target: "app", "KOMA_PANEL=info: панель характеристик на старте");
        }
        _ => {}
        }
    }

    // ---- Диагностический env-хук: KOMA_DIAG=narrow - узкая компоновка ----
    if std::env::var("KOMA_DIAG").as_deref() == Ok("narrow") {
        ui.set_diag_narrow(true);
        tracing::info!(target: "app", "KOMA_DIAG=narrow: узкая компоновка цвета");
    }

    // ---- Диагностический env-хук: KOMA_WIN=WxH - размер окна (лог. px) ----
    // Применяется дважды: до показа и после (часть композиторов игнорирует
    // размер до map). Часть композиторов (тайлинг) может не применяет вообще.
    if let Ok(spec) = std::env::var("KOMA_WIN")
        && let Some((w, h)) = spec.split_once('x').and_then(|(a, b)| {
            Some((a.trim().parse::<f32>().ok()?, b.trim().parse::<f32>().ok()?))
        })
    {
        ui.window().set_size(slint::LogicalSize::new(w, h));
        let weak = ui.as_weak();
        Box::leak(Box::new(slint::Timer::default())).start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(400),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                ui.window().set_size(slint::LogicalSize::new(w, h));
                let size = ui.window().size();
                tracing::info!(target: "app", w, h, physical = ?size, "KOMA_WIN: размер окна (после map)");
            },
        );
        tracing::info!(target: "app", w, h, "KOMA_WIN: размер окна");
    }

    // ---- Диагностический env-хук: KOMA_BG=blur|dark|checker|#RRGGBB ----
    // Стартовый режим фона вокруг изображения (проверка рендера фона).
    if let Ok(spec) = std::env::var("KOMA_BG") {
        let spec = spec.trim();
        let index = match spec.to_ascii_lowercase().as_str() {
            "blur" => Some(0),
            "dark" => Some(1),
            "checker" => Some(2),
            s if s.starts_with('#') => Some(3),
            _ => None,
        };
        if let Some(index) = index {
            editor.borrow_mut().set_bg_mode(index, spec);
            ui.set_bg_mode_index(index);
            tracing::info!(target: "app", spec, "KOMA_BG: режим фона");
        }
    }

    // ---- Диагностический env-хук: KOMA_EXPORT="путь:формат:качество" ----
    // Автоматический экспорт открытого изображения (проверка конвейера
    // сохранения без диалога: формат png|jpeg|webp|bmp, качество 1-100).
    if let Some(spec) = std::env::var("KOMA_EXPORT").ok().filter(|s| !s.is_empty()) {
        let parts: Vec<&str> = spec.split(':').collect();
        let path = PathBuf::from(parts[0]);
        let format = parts
            .get(1)
            .and_then(|f| render::image_edit::ExportFormat::from_extension(f))
            .unwrap_or_default();
        let quality = parts.get(2).and_then(|q| q.parse::<u8>().ok()).unwrap_or(90);
        // Экспорт после декода и применения KOMA_EDIT: опрос готовности
        // (снапшот есть, bake-воркеры завершились) вместо фиксированной
        // задержки - декод/выпекание крупных изображений непредсказуемы
        // (под strace первая загрузка заняла >1.2 c и SingleShot сработал
        // на пустом редакторе).
        let editor = Rc::clone(&editor);
        let export_timer = Rc::new(slint::Timer::default());
        let timer_cb = Rc::clone(&export_timer);
        export_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(120),
            move || {
                let mut ed = editor.borrow_mut();
                if ed.ready_for_export() {
                    ed.export_diag(path.clone(), format, quality);
                    drop(ed);
                    timer_cb.stop();
                }
            },
        );
        tracing::info!(target: "app", spec, "KOMA_EXPORT: диагностический экспорт на старте");
    }

    // ---- Диагностический env-хук: KOMA_NAV="±N" ----
    // N нажатий стрелки ←/→ после показа первого кадра (проверка навигации
    // по папке, кэша предзагрузки и синхронизации ленты без ввода).
    if let Some(spec) = std::env::var("KOMA_NAV").ok().filter(|s| !s.is_empty())
        && let Ok(dir) = spec.parse::<isize>()
        && dir != 0
    {
        let nav = Rc::clone(&nav_image);
        let first = Rc::clone(&first_frame);
        let steps = dir.unsigned_abs() as u32;
        let step_dir = if dir > 0 { 1 } else { -1 };
        let timer = Box::leak(Box::new(slint::Timer::default()));
        let tick_timer = &*timer;
        let done = Cell::new(0u32);
        let interval_ms: u64 = std::env::var("KOMA_NAV_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(400);
        let exit_on_done = std::env::var("KOMA_NAV_EXIT").as_deref() == Ok("1");
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(interval_ms),
            move || {
                if !first.get() {
                    return;
                }
                if done.get() >= steps {
                    tick_timer.stop();
                    log_vm_rss("KOMA_NAV серия завершена");
                    if exit_on_done {
                        let quit_timer = Box::leak(Box::new(slint::Timer::default()));
                        quit_timer.start(
                            slint::TimerMode::SingleShot,
                            Duration::from_millis(600),
                            move || {
                                log_vm_rss("KOMA_NAV после стабилизации");
                                let _ = slint::quit_event_loop();
                            },
                        );
                    }
                    return;
                }
                done.set(done.get() + 1);
                nav(step_dir);
            },
        );
        tracing::info!(target: "app", spec, "KOMA_NAV: диагностическая навигация стрелками");
    }

    // ---- Диагностический env-хук: KOMA_FILMSTRIP_CLICK="path" ----
    if let Ok(click_path) = std::env::var("KOMA_FILMSTRIP_CLICK") {
        let first = Rc::clone(&first_frame);
        let switch = Rc::clone(&switch_image);
        let pl = Rc::clone(&playlist);
        let timer = Box::leak(Box::new(slint::Timer::default()));
        let click_p = PathBuf::from(click_path);
        let exit_on_done = std::env::var("KOMA_NAV_EXIT").as_deref() == Ok("1");
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(1500),
            move || {
                if !first.get() {
                    return;
                }
                tracing::info!(target: "app", path = %click_p.display(), "KOMA_FILMSTRIP_CLICK: клик по миниатюре ленты");
                if pl.borrow_mut().jump_to(&click_p) {
                    switch(click_p.clone(), false);
                }
                if exit_on_done {
                    let quit_timer = Box::leak(Box::new(slint::Timer::default()));
                    quit_timer.start(
                        slint::TimerMode::SingleShot,
                        Duration::from_millis(800),
                        move || {
                            let _ = slint::quit_event_loop();
                        },
                    );
                }
            },
        );
    }

    // ---- Диагностический env-хук: KOMA_FS="trash" ----
    // Удалить текущий файл в корзину после показа первого кадра (проверка
    // файловой операции, обновления плейлиста/ленты и показа следующего фото).
    if std::env::var("KOMA_FS").as_deref() == Ok("trash") {
        let delete_current = Rc::clone(&delete_current);
        let first = Rc::clone(&first_frame);
        let timer = Box::leak(Box::new(slint::Timer::default()));
        let tick_timer = &*timer;
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                if !first.get() {
                    return;
                }
                tick_timer.stop();
                delete_current();
            },
        );
        tracing::info!(target: "app", "KOMA_FS=trash: удаление текущего файла в корзину после первого кадра");
    }

    // ---- Диагностический env-хук: KOMA_FS="rename:<новое имя>" ----
    if let Some(spec) = std::env::var("KOMA_FS").ok().filter(|s| s.starts_with("rename:")) {
        let new_name = spec.trim_start_matches("rename:").to_string();
        if !new_name.is_empty() {
            let apply_rename = Rc::clone(&apply_rename);
            let first = Rc::clone(&first_frame);
            let timer = Box::leak(Box::new(slint::Timer::default()));
            let tick_timer = &*timer;
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(500),
                move || {
                    if !first.get() {
                        return;
                    }
                    tick_timer.stop();
                    apply_rename(&new_name, "");
                },
            );
            tracing::info!(target: "app", name = %spec, "KOMA_FS=rename: переименование текущего файла после первого кадра");
        }
    }

    // ---- Диагностический env-хук: KOMA_SLIDESHOW=1 ----
    // Запустить слайдшоу после показа первого кадра (проверка автолистания).
    if std::env::var("KOMA_SLIDESHOW").as_deref() == Ok("1") {
        let start_slideshow = Rc::clone(&start_slideshow);
        let first = Rc::clone(&first_frame);
        let timer = Box::leak(Box::new(slint::Timer::default()));
        let tick_timer = &*timer;
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(700),
            move || {
                if !first.get() {
                    return;
                }
                tick_timer.stop();
                start_slideshow();
            },
        );
        tracing::info!(target: "app", "KOMA_SLIDESHOW=1: слайдшоу после первого кадра");
    }

    ui.run()?;
    Ok(())
}
