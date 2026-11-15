//! Точка входа media-player (Этап 2: аудио, роутер медиа, HUD).
//!
//! Поднимает окно Slint (`background: transparent` — инвариант AGENT.md №1),
//! подключает underlay-рендер libplacebo через `set_rendering_notifier`
//! (RenderingState::BeforeRendering). Роутер классифицирует открытые файлы
//! (Image/Audio/Video) и строит смешанный плейлист по родительской папке;
//! аудио декодируется symphonia в выделенном потоке и выводится через cpal
//! (изображения и symphonia-аудио FFmpeg НЕ инициализируют — инвариант №2).
//!
//! Энергосбережение: постоянных таймеров нет — таймеры живут только пока
//! есть работа (декодирование, играющий трек); HUD скрывается одним
//! SingleShot-таймером через 2.5 с неактивности мыши, а таймлайн обновляется
//! только при видимом HUD и играющем треке.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

mod audio;
mod clipboard;
mod dialog;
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
/// audio_poll, а тот — до заполнения слота).
type LateFnSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Открыть файл через диалог (кнопка HUD / клавиша O).
///
/// Первый фильтр — объединённый «Все медиафайлы»: он выбирается в проводнике
/// по умолчанию (первый в списке у всех бэкендов — zenity/kdialog/GTK/rfd),
/// чтобы сразу были видны и видео, и аудио, и картинки. Расширения — те же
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
    /// Выбранная аудиодорожка (индекс потока; None — лучшая).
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

/// Текущий медиафайл (путь + вид) — источник характеристик для панели «ⓘ».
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

/// Битрейт в человекочитаемом виде (None — «неизвестно»).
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

/// Описание каналов аудио (1 — моно, 2 — стерео, N — «N кан.»).
fn fmt_channels(ch: u16) -> String {
    match ch {
        0 => "неизвестно".to_string(),
        1 => "моно".to_string(),
        2 => "стерео".to_string(),
        n => format!("{n} кан."),
    }
}

/// Строка строки панели «ⓘ» (пара «подпись — значение»).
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

/// Статус аппаратного декодирования — ФАКТ активного режима: флаг сессии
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
        .unwrap_or_else(|| path.to_str().unwrap_or("—"));

    match kind {
        router::MediaKind::Image => {
            rows.push(info_header("Изображение"));
            rows.push(info_row("Файл", file_name));
            rows.push(info_row("Путь", path.display().to_string()));
            if let Some(img) = image {
                if img.file_size > 0 {
                    rows.push(info_row("Размер файла", fmt_size(img.file_size)));
                }
                rows.push(info_row(
                    "Разрешение",
                    format!("{} × {} px", img.width, img.height),
                ));
                if !img.format.is_empty() {
                    rows.push(info_row("Формат", img.format.clone()));
                }
                let depth = if img.hdr {
                    format!("{} бит (HDR, линейный свет)", img.bit_depth)
                } else {
                    format!("{} бит", img.bit_depth)
                };
                rows.push(info_row("Глубина цвета", depth));
                rows.push(info_row(
                    "Тайлов на GPU",
                    img.tiles.to_string(),
                ));
                if !img.exif.is_empty() {
                    rows.push(info_header("EXIF"));
                    for (label, value) in &img.exif {
                        rows.push(info_row(label, value.clone()));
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
/// №3) — UI-поток диска не касается.
fn refresh_info_panel(
    ui: &MainWindow,
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    current_media: &CurrentMedia,
    audio_info: &AudioInfoSlot,
) {
    let Some((path, kind)) = current_media.borrow().clone() else { return };
    let image = renderer.borrow().image_pass().info_snapshot();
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

/// Взвести SingleShot-таймер автоскрытия HUD (2.5 с без движения мыши).
/// Если курсор стоит над панелью управления — скрытие откладывается
/// (перевзводим таймер).
fn arm_hud_hide(timer: &Rc<slint::Timer>, weak: &slint::Weak<MainWindow>) {
    let cb_timer = Rc::clone(timer);
    let cb_weak = weak.clone();
    timer.start(
        slint::TimerMode::SingleShot,
        Duration::from_millis(2500),
        move || {
            let Some(ui) = cb_weak.upgrade() else { return };
            // Открытая панель редактора (кроп/цвет/ресайз/сохранение) удерживает
            // HUD: панель нельзя скрыть из-под взаимодействующего пользователя.
            if ui.get_hud_hover()
                || ui.get_crop_open()
                || ui.get_color_open()
                || ui.get_resize_open()
                || ui.get_save_open()
            {
                // Курсор на панели управления или активная панель — отложить скрытие.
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
/// паузе/конце `redraw_delay` возвращает `None` — redraw не запрашивается.
fn video_tick(
    renderer: &Rc<RefCell<render::Renderer>>,
    player: &Rc<RefCell<player::Player>>,
    weak: &slint::Weak<MainWindow>,
    hud_last: &Rc<Cell<Option<Instant>>>,
) {
    let Some(ui) = weak.upgrade() else { return };
    // Чистый текст субтитров (Plain Text) — опрос в UI.
    let text = renderer
        .borrow()
        .video_pass()
        .subtitle_text()
        .unwrap_or_default();
    if ui.get_subtitle_text() != text {
        ui.set_subtitle_text(text.into());
    }
    // HUD-таймлайн при активном видео: ~30 Гц (аудио-poll даёт лишь ~12 Гц —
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
    // Перерисовка под момент показа следующего кадра: ZERO — кадр «на время»
    // или гейт старта; положительная — ждём (следующий тик проверит снова).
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
    // после первого завершённого кадра — см. Renderer::notify).
    prof::init();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    prof::mark("main: трассировка инициализирована");

    // ---- Ранний декод CLI-изображения (t = 0) ----
    // Канал декодирования создаётся до окна: если в CLI передано изображение,
    // zune-image декодирует его ПАРАЛЛЕЛЬНО созданию окна и OpenGL-контекста
    // (результат уходит в общий канал, UI заберёт его первым poll-тиком).
    let (decode_tx, decode_rx) = crossbeam_channel::bounded::<DecodeResult>(4);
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
            // Отправляем даже при ошибке — UI покажет статус.
            let _ = tx.send(result);
        });
    }

    let ui = MainWindow::new()?;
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
    ui.window().set_rendering_notifier({
        let renderer = Rc::clone(&renderer);
        move |state, api| renderer.borrow_mut().notify(state, api)
    })?;

    // ---- Опрос результатов декодирования ----
    // (сам канал создан выше — до окна, ради раннего декода CLI-изображения).
    // Таймер живёт только пока есть незавершённые декодирования: poll()
    // останавливает его, когда результаты забраны и задач больше нет.
    let decode_pending = Rc::new(Cell::new(0usize));
    let poll_timer = Rc::new(slint::Timer::default());

    // ---- Плеер (объявлен до poll-цикла — там снимок для панели «ⓘ») ----
    let player = Rc::new(RefCell::new(player::Player::new()));
    // Текущий медиафайл + характеристики аудио: источники панели
    // «Характеристики медиа» (клавиша I / ⓘ).
    let current_media: CurrentMedia = Rc::new(RefCell::new(None));
    let audio_info: AudioInfoSlot = Rc::new(RefCell::new(None));
    // Диагностика KOMA_PANEL=info для CLI-изображения (открывается в poll).
    let diag_info_pending = Rc::new(Cell::new(false));

    // ---- Скан плейлиста в фоновом потоке ----
    // Сканирование родительской папки (read_dir + классификация каждого
    // файла, для расширений без соответствия — чтение magic bytes с диска)
    // выполняется ПОСЛЕ показа первого кадра: `open_path` лишь ставит задачу
    // в поток, готовый плейлист приходит каналом и применяется в poll-циклах.
    // До его прихода действует предыдущий плейлист (Next/Prev могут на
    // мгновение переключить по устаревшему списку — для холодного старта это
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
                // переключение треков) последний скан важнее — но ёмкость 2
                // и опрос в каждом кадре переполнение практически исключают.
                let _ = tx.send(pl);
            });
        })
    };

    // Обработчик результата декодирования: общая логика для poll-цикла.
    let poll_ui = ui.as_weak();
    let poll_renderer = Rc::clone(&renderer);
    let poll_playlist = Rc::clone(&playlist);
    let poll_playlist_rx = playlist_rx.clone();
    let poll_cursor = Rc::new(Cell::new(false));
    // Редактор изображений: диагностические env-хуки (KOMA_EDIT/KOMA_EXPORT).
    let poll_editor = Rc::clone(&editor);
    // Диагностика KOMA_EDIT="rot90;crop=...;...": цепочка правок после декода.
    let diag_edit_spec: Option<String> = std::env::var("KOMA_EDIT").ok().filter(|s| !s.is_empty());
    // Источники панели «ⓘ» + флаг диагностики KOMA_PANEL=info: изображение
    // декодируется ПОСЛЕ старта — панель открывается из poll-цикла один раз.
    let poll_player = Rc::clone(&player);
    let poll_current_media = Rc::clone(&current_media);
    let poll_audio_info = Rc::clone(&audio_info);
    let poll_diag = Rc::clone(&diag_info_pending);
    let poll = {
        let pending = Rc::clone(&decode_pending);
        let timer = Rc::clone(&poll_timer);
        let diag = Rc::clone(&poll_diag);
        move || {
            let Some(ui) = poll_ui.upgrade() else { return };

            // Готовые плейлисты из фонового скана (см. spawn_playlist_scan).
            while let Ok(pl) = poll_playlist_rx.try_recv() {
                *poll_playlist.borrow_mut() = pl;
            }

            while let Ok(result) = decode_rx.try_recv() {
                pending.set(pending.get().saturating_sub(1));
                match result {
                    Ok(img) => {
                        let is_cover = img.path == "cover-art";
                        ui.set_has_image(true);
                        // Обложка аудиотрека не перебивает заголовок файла.
                        if !is_cover {
                            ui.set_file_title(img.path.clone().into());
                        }
                        ui.set_status_text(String::new().into());
                        poll_renderer.borrow_mut().image_pass_mut().set_decoded(img);
                        // Геометрия оверлеев редактора под новый кадр.
                        if !is_cover {
                            poll_editor.borrow_mut().on_image_loaded();
                        }
                        // KOMA_EDIT (диагностика): цепочка правок после декода.
                        if !is_cover
                            && let Some(spec) = diag_edit_spec.as_deref()
                        {
                            poll_editor.borrow_mut().apply_diag_edits(spec);
                        }
                        // KOMA_PANEL=info (CLI-изображение): характеристики
                        // готовы — открыть панель один раз.
                        if diag.get() && !is_cover {
                            diag.set(false);
                            refresh_info_panel(&ui, &poll_renderer, &poll_player, &poll_current_media, &poll_audio_info);
                            ui.set_info_open(true);
                        }
                        ui.window().request_redraw();
                    }
                    Err(err) => {
                        ui.set_status_text(format!("Ошибка: {err}").into());
                    }
                }
            }

            // Курсор grab/grabbing — только при загруженном изображении.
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

            // Статика: задач нет и результаты забраны — таймер не нужен.
            if pending.get() == 0 && decode_rx.try_recv().is_err() {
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

    // Запуск декода в рабочем потоке (UI-поток не читает диск).
    let spawn_decode = {
        let tx = decode_tx.clone();
        let start_poll = start_poll.clone();
        Rc::new(move |path: PathBuf| {
            start_poll();
            let tx = tx.clone();
            std::thread::spawn(move || {
                tracing::info!(target: "app", path = %path.display(), "рабочий поток: декодирование изображения");
                let result = render::image_pass::decode_image_file(&path);
                prof::mark_once("decode: изображение декодировано (zune-image)");
                if let Err(err) = &result {
                    tracing::error!(target: "app", path = %path.display(), error = %err, "декодирование не удалось");
                }
                // Отправляем даже при ошибке — UI покажет статус.
                let _ = tx.send(result);
            });
        })
    };

    // Декод обложки аудиотрека из памяти метаданных.
    let spawn_cover_decode = {
        let tx = decode_tx.clone();
        let start_poll = start_poll.clone();
        Rc::new(move |cover: Vec<u8>| {
            start_poll();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let result = render::image_pass::decode_image_bytes(&cover);
                prof::mark_once("decode: обложка декодирована");
                if let Err(err) = &result {
                    tracing::warn!(target: "audio", error = %err, "декодирование обложки не удалось");
                }
                let _ = tx.send(result);
            });
        })
    };

    // ---- Плеер, плейлист, таймеры ----
    let audio_timer = Rc::new(slint::Timer::default());
    let hud_hide_timer = Rc::new(slint::Timer::default());
    // Таймер перерисовки видео: живёт только пока видео играет (энергия —
    // AGENT.md, инвариант про постоянные таймеры). Стабильный Repeating-тик
    // `video_tick` (8 мс): перерисовка запрашивается, когда кадр «на время»
    // (`VideoPass::redraw_delay`), на паузе/конце тик не запрашивает redraw.
    // Раньше была SingleShot-цепочка — при пропуске перевзвода (гонка
    // request_redraw/Wayland, состояние между BeforeRendering/AfterRendering)
    // цепочка обрывалась, и BeforeRendering пропадал на 0.5-0.7 с (дыры в
    // отрисовке); Repeating-тик дыр не даёт по построению.
    let video_timer = Rc::new(slint::Timer::default());
    // Состояние видео: выбранные дорожки, текущий файл (переоткрытие при
    // смене дорожки), полноэкранный режим.
    let video_prefs = Rc::new(RefCell::new(VideoPrefs::default()));
    let fullscreen = Rc::new(Cell::new(false));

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
    // toggle-play/паузой/открытием — см. вызовы video_timer.stop()).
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
            // Редактор: новый файл — сброс undo/режимов.
            editor.borrow_mut().reset_for_new_file();
            // Панель «ⓘ»: источник — изображение, аудио-характеристик нет.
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
                    // Панель «ⓘ»: источник — видео (характеристики из сессии).
                    *current_media.borrow_mut() = Some((path.clone(), router::MediaKind::Video));
                    *audio_info.borrow_mut() = None;
                    // Смешанный плейлист (как для картинок/аудио): Next/Prev
                    // и авто-переключение по концу трека. Скан папки — в
                    // фоновом потоке (первый кадр не ждёт read_dir).
                    spawn_playlist_scan(path.clone());

                    // Единый demux-поток открывает файл; аудиопоток (если
                    // есть) декодируется в общий AudioOutput/AudioClock.
                    // Выбор дорожек и HWAccel — из настроек.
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
                                            // false, VideoPass вёл часы сам поверх аудио-часов —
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
                                    // Дорожки контейнера — в состояние prefs.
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

    // Смена трека плейлиста (Next/Prev/окончание трека).
    let advance_track: Rc<dyn Fn(isize)> = {
        let playlist = Rc::clone(&playlist);
        let open_path = Rc::clone(&open_path);
        Rc::new(move |dir| {
            let next = {
                let mut pl = playlist.borrow_mut();
                if dir >= 0 { pl.next().cloned() } else { pl.prev().cloned() }
            };
            if let Some(file) = next {
                open_path(file.path);
            }
        })
    };

    // Переоткрытие видео на текущей позиции (смена дорожек/HWAccel):
    // конвейер пересоздаётся — дорожка меняется корректно для всех потоков.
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
                // Видео кончилось: последний кадр больше не нужен (экран — фон).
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
            // очереди пакетов, и флаг взводится за секунды до конца показа —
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
            // advance → open_path) сама берёт player.borrow_mut() — RefCell
            // не должен быть занят.
            let events: Vec<player::AudioEvent> =
                player.borrow().events().try_iter().collect();
            for ev in events {
                match ev {
                    player::AudioEvent::Started { sample_rate, channels, duration_us, cover, info } => {
                        let dur = duration_us.unwrap_or(0);
                        ui.set_duration_sec(dur as f32 / 1.0e6);
                        ui.set_duration_text(fmt_time(dur).into());
                        // Характеристики дорожки — панель «ⓘ» (аудио и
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
            // играющем треке) — конвейер не успевает за аудио. Рост во время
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

            // Таймлайн — только когда HUD видим и трек играет.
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

    // ---- Коллбэки UI ----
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
        // drag-and-drop — см. модуль `clipboard`).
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
    // Координаты из Slint — логические пиксели; рендер работает в физических,
    // поэтому умножаем на scale_factor окна. Каждый ввод — один request_redraw.
    {
        let renderer = Rc::clone(&renderer);
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_zoom_at(move |factor, x, y| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = ui.window().scale_factor();
            renderer.borrow_mut().zoom_at(factor, x * scale, y * scale);
            // Ручной зум сбивает подсветку режима вписывания в тулбаре.
            editor.borrow_mut().note_manual_zoom();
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
        ui.on_fit_selected(move |mode| {
            let mode = match mode.clamp(0, 2) {
                0 => render::image_pass::FitMode::Fit,
                1 => render::image_pass::FitMode::Fill,
                _ => render::image_pass::FitMode::Percent,
            };
            editor.borrow_mut().set_fit_mode(mode);
        });
    }
    {
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_crop_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_crop_open() {
                editor.borrow_mut().crop_cancel();
            } else {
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
        ui.on_resize_requested(move || editor.borrow_mut().resize_begin());
    }
    {
        let editor = Rc::clone(&editor);
        ui.on_resize_apply(move |_w, _h, _m| {
            // Поля читаются из UI-свойств (двусторонние) — аргументы игнорируются.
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
        ui.on_save_requested(move || editor.borrow_mut().save_begin());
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
        // Слайдеры коррекции: единая таблица полей 0..12 (12 — поворот).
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
        // Пресеты цветокоррекции (0..6), один пресет — один шаг undo.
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
        ui.on_eyedropper_toggle(move || {
            let active = editor.borrow().eyedropper_active();
            editor.borrow_mut().set_eyedropper(!active);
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
        // Redo (Ctrl+Y / Ctrl+Shift+Z / кнопка «Повтор»).
        let editor = Rc::clone(&editor);
        ui.on_redo_edit(move || editor.borrow_mut().redo());
    }
    {
        // «До/После»: удержание клавиши `\` или кнопки тулбара.
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_compare_hold(move |on| {
            // Подсветка — по факту переключения (без правок сравнивать нечего).
            let active = editor.borrow_mut().set_compare(on);
            if let Some(ui) = weak.upgrade() {
                ui.set_compare_active(active);
            }
        });
    }
    {
        // Режим фона (панель «Фон»): индекс 0..3 + hex «своего цвета».
        let editor = Rc::clone(&editor);
        ui.on_bg_mode_changed(move |index, hex| {
            editor.borrow_mut().set_bg_mode(index, hex.as_ref());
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
            }
        });
    }
    {
        // Индикатор масштаба: «150» + Enter — точный зум в процентах.
        let editor = Rc::clone(&editor);
        let weak = ui.as_weak();
        ui.on_zoom_percent_entered(move |text| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_zoom_input_open(false);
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
                timer.stop(); // пауза — таймер таймлайна не нужен
                // Видео: перерисовки на паузе не запрашиваются (сон);
                // VideoPass отличает нарочитую паузу от гейта старта
                // (снятие гейта не расталкивает паузу пользователя).
                if player.has_video() {
                    renderer.borrow_mut().video_pass_mut().on_pause_changed(true);
                    video_timer.stop();
                }
            } else {
                // Трек на конце — начать с нуля.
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
            // границы (и Right-arrow до упора) давал pos_us > duration_us —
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
            // `settings::global()` — &'static, живёт весь процесс.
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
        let weak = ui.as_weak();
        ui.on_info_toggle(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_info_open() {
                refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info);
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
        let weak = ui.as_weak();
        ui.on_info_copy(move || {
            let Some(ui) = weak.upgrade() else { return };
            refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info);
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

    ui.show()?;

    // Явный курсор по умолчанию на старте (Wayland может дать произвольный).
    ui.window().with_winit_window(|w| {
        w.set_cursor(Cursor::Icon(CursorIcon::Default));
    });

    // Первый отрисованный кадр: RedrawRequested из winit event loop;
    // там же перехват drag-and-drop (до обработки Slint'ом) и мышь для HUD.
    let first_frame = Rc::new(Cell::new(false));
    let flag = Rc::clone(&first_frame);
    let open_path_drop = Rc::clone(&open_path);
    let wake_hud_mouse = Rc::clone(&wake_hud);
    ui.window().on_winit_window_event(move |slint_window, event| {
        match event {
            winit::event::WindowEvent::RedrawRequested => {
                if !flag.get() {
                    flag.set(true);
                    prof::mark("ui: первый кадр отрисован (RedrawRequested)");
                }
            }
            winit::event::WindowEvent::DroppedFile(path) => {
                // Настоящий drag-and-drop: X11/XWayland/Windows — апстримный
                // winit; нативный Wayland — локальный патч winit
                // (patches/winit: wl_data_device_manager, строгий Copy,
                // асинхронное чтение pipe, отложенный DroppedFile до EOF).
                // Ctrl+V (`paste-file`) остаётся резервом на всех платформах.
                tracing::info!(target: "app", path = %path.display(), "drag-and-drop: файл получен");
                open_path_drop(path.clone());
                slint_window.request_redraw();
                return EventResult::PreventDefault;
            }
            // Любая активность мыши: показать HUD и перевзвести автоскрытие.
            winit::event::WindowEvent::CursorMoved { .. }
            | winit::event::WindowEvent::MouseInput { .. } => {
                wake_hud_mouse();
            }
            _ => {}
        }
        EventResult::Propagate
    });

    // ---- Диагностические env-хуки (Этап 4) ----
    // KOMA_SUB_MODE=0..3 — стартовый режим субтитров (full/simplified/text/off);
    // KOMA_SHADERS="a.hook:b.glsl" — пользовательские шейдеры libplacebo
    // (читаются в рабочем потоке; UI-поток не читает диск).
    if let Ok(mode) = std::env::var("KOMA_SUB_MODE")
        && let Ok(v) = mode.trim().parse::<u8>()
    {
        settings::global().set_sub_mode(settings::SubMode::from_u8(v.clamp(0, 3)));
        tracing::info!(target: "app", mode = v, "KOMA_SUB_MODE");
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
    if let Some(path) = cli_arg {
        if early_decode {
            // Изображение уже декодируется с t=0 (параллельно окну/GL):
            // повторный spawn_decode не нужен — только UI-состояние и взвод
            // таймера опроса результата.
            start_poll();
            show_image_ui(&path);
        } else {
            open_path(path);
        }
    }

    // ---- Диагностический env-хук: KOMA_PANEL=settings|info ----
    // (как KOMA_SUB_MODE/KOMA_SHADERS выше). Открывает указанную панель на
    // старте (проверка вёрстки поверх живого кадра; закрытие — Esc или клик
    // по занавесу). Для CLI-изображения панель «ⓘ» откроется в poll-цикле,
    // когда декод завершится (`diag_info_pending`).
    match std::env::var("KOMA_PANEL").as_deref() {
        // Панели редактора изображений (проверка вёрстки поверх живого кадра).
        Ok("crop") => {
            editor.borrow_mut().crop_begin();
            tracing::info!(target: "app", "KOMA_PANEL=crop: режим кропа на старте");
        }
        Ok("color") => {
            ui.set_color_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=color: панель цвета на старте");
        }
        Ok("resize") => {
            editor.borrow_mut().resize_begin();
            tracing::info!(target: "app", "KOMA_PANEL=resize: панель ресайза на старте");
        }
        Ok("save") => {
            editor.borrow_mut().save_begin();
            tracing::info!(target: "app", "KOMA_PANEL=save: панель сохранения на старте");
        }
        Ok("settings") => {
            refresh_settings_panel(&ui, &video_prefs.borrow());
            ui.set_settings_open(true);
            tracing::info!(target: "app", "KOMA_PANEL=settings: панель открыта на старте");
        }
        Ok("info") => {
            if early_decode {
                diag_info_pending.set(true);
            } else {
                // Аудио/видео: характеристики приходят асинхронно (событие
                // Started / первый кадр) — открыть с задержкой, имитируя
                // реальное нажатие I после старта воспроизведения.
                let weak = ui.as_weak();
                let renderer = Rc::clone(&renderer);
                let player = Rc::clone(&player);
                let current_media = Rc::clone(&current_media);
                let audio_info = Rc::clone(&audio_info);
                // Таймер намеренно «утекает» (diagnostic-хук живёт весь
                // процесс): сброшенный Timer остановился бы до срабатывания.
                Box::leak(Box::new(slint::Timer::default())).start(
                    slint::TimerMode::SingleShot,
                    Duration::from_millis(1200),
                    move || {
                        let Some(ui) = weak.upgrade() else { return };
                        refresh_info_panel(&ui, &renderer, &player, &current_media, &audio_info);
                        ui.set_info_open(true);
                    },
                );
            }
            tracing::info!(target: "app", "KOMA_PANEL=info: панель характеристик на старте");
        }
        _ => {}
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
        // задержки — декод/выпекание крупных изображений непредсказуемы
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

    ui.run()?;
    Ok(())
}
